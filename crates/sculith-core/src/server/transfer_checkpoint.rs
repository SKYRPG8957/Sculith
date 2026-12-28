//! Batches inventory transfers at the simulation boundary under the shared storage fence.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::Ordering},
    time::{Duration, Instant},
};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_inventory::{
    Inventory, double::DoubleInventory,
    generic_container_screen_handler::GenericContainerScreenHandler, screen_handler::ScreenHandler,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;
use sculith_world::{
    data::checkpoint::{CheckpointFence, EntityChunkImage, SaveCheckpoint},
    level::SyncChunk,
};
use tokio::sync::{OwnedMutexGuard, OwnedRwLockWriteGuard};
use tracing::{debug, error};
use uuid::Uuid;

use crate::{
    block::{blocks::chests::paired_chest_for_inventory, entities::BlockEntity},
    data::player_server::ServerPlayerData,
    entity::{
        item::{
            ItemEntity,
            storage::{ItemPickupRemainder, SavedItemRecord},
        },
        player::Player,
    },
    world::World,
};

use super::{Server, storage_checkpoint::persist};

/// Bound players, terrain chunks and saved item removals captured in a tick.
const MAX_TARGETS: usize = 256;
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

pub enum StorageTransferError {
    Busy,
    StaleContainer,
}

struct TerrainTarget {
    chunk: SyncChunk,
    entity: Arc<dyn BlockEntity>,
}

impl TerrainTarget {
    fn loaded(world: &World, entity: Arc<dyn BlockEntity>) -> Result<Self, StorageTransferError> {
        let chunk = world
            .level
            .loaded_chunks
            .get(&entity.get_position().chunk_position())
            .ok_or(StorageTransferError::StaleContainer)?
            .value()
            .clone();
        Ok(Self { chunk, entity })
    }

    fn position(&self) -> Vector2<i32> {
        Vector2::new(self.chunk.x, self.chunk.z)
    }
}

pub struct StorageTransfer {
    world: Arc<World>,
    primary: TerrainTarget,
    related: [Option<TerrainTarget>; 2],
}

impl StorageTransfer {
    fn targets(&self) -> impl Iterator<Item = &TerrainTarget> + Clone {
        std::iter::once(&self.primary).chain(self.related.iter().flatten())
    }

    pub(crate) fn record(self) {
        for target in self.targets() {
            self.world
                .record_storage_transfer(&target.chunk, target.entity.as_ref());
        }
        if let Some(server) = self.world.server.upgrade() {
            server.storage_checkpoint.transfers.mark_changed();
        }
    }
}

struct BlockInventoryMembers {
    entity: Arc<dyn BlockEntity>,
    paired: Option<Arc<dyn BlockEntity>>,
}

/// Resolve a block inventory back to the live entities that own its slots.
fn live_block_inventory(
    world: &World,
    pos: &BlockPos,
    inventory: &Arc<dyn Inventory>,
) -> Option<BlockInventoryMembers> {
    let primary = world.get_block_entity(pos)?;
    let paired = if let Some(double) = inventory.as_any().downcast_ref::<DoubleInventory>() {
        Some(paired_chest_for_inventory(world, pos, &primary, double)?)
    } else {
        let backing = primary.clone().get_inventory()?;
        if !Arc::ptr_eq(&backing, inventory) {
            return None;
        }
        None
    };
    Some(BlockInventoryMembers {
        entity: primary,
        paired,
    })
}

fn is_checkpoint_container(entity: &dyn BlockEntity) -> bool {
    matches!(
        entity.resource_location(),
        "minecraft:chest" | "minecraft:trapped_chest" | "minecraft:barrel" | "minecraft:hopper"
    )
}

impl Server {
    pub(crate) fn prepare_item_pickup<'a>(
        &'a self,
        player: &'a Arc<Player>,
        item: &ItemEntity,
        count: u8,
        remainder: Option<ItemPickupRemainder>,
    ) -> Result<Option<ItemPickupCheckpoint<'a>>, StorageTransferError> {
        if !self.player_data_storage.is_save_enabled()
            || !player.world().level.save_enabled.load(Ordering::Relaxed)
        {
            return Ok(None);
        }
        let records = item
            .saved_item_records(count)
            .ok_or(StorageTransferError::Busy)?;
        let new_site = remainder
            .as_ref()
            .is_some_and(|remainder| !records.contains(&remainder.site));
        if records.is_empty() || records.len() + usize::from(new_site) >= MAX_TARGETS {
            return Ok(None);
        }
        self.storage_checkpoint
            .transfers
            .prepare_item_pickup(
                &self.player_data_storage.checkpoint,
                !self.storage_checkpoint.manual_capture_requested(),
                player,
                records,
                remainder,
            )
            .map(Some)
            .ok_or(StorageTransferError::Busy)
    }

    pub(crate) fn prepare_storage_transfer(
        &self,
        player: &Arc<Player>,
        handler: &dyn ScreenHandler,
    ) -> Result<Option<StorageTransfer>, StorageTransferError> {
        let world = player.world();
        if !self.player_data_storage.is_save_enabled()
            || !world.level.save_enabled.load(Ordering::Relaxed)
        {
            return Ok(None);
        }
        let Some(storage) = handler
            .as_any()
            .downcast_ref::<GenericContainerScreenHandler>()
        else {
            return Ok(None);
        };
        let Some(pos) = player.open_container_pos.load() else {
            return Ok(None);
        };
        let Some(members) = live_block_inventory(&world, &pos, &storage.inventory) else {
            return if storage.inventory.as_any().is::<DoubleInventory>() {
                Err(StorageTransferError::StaleContainer)
            } else {
                Ok(None)
            };
        };
        if !is_checkpoint_container(members.entity.as_ref()) {
            return Ok(None);
        }
        self.prepare_inventory_checkpoint(
            &world,
            Some(player),
            members.entity,
            [members.paired, None],
        )
        .map(Some)
    }

    /// A previously saved beacon offer must retire in the same durable image
    /// as the selection it paid for. This uses the existing nonblocking fence.
    pub(crate) fn prepare_saved_beacon_payment(
        &self,
        player: &Arc<Player>,
        beacon: Arc<dyn BlockEntity>,
    ) -> Result<Option<StorageTransfer>, StorageTransferError> {
        let world = player.world();
        if !self.player_data_storage.is_save_enabled()
            || !world.level.save_enabled.load(Ordering::Relaxed)
        {
            return Ok(None);
        }
        self.prepare_inventory_checkpoint(&world, Some(player), beacon, [None, None])
            .map(Some)
    }

    pub(crate) fn prepare_hopper_storage_transfer(
        &self,
        world: &Arc<World>,
        hopper: Arc<dyn BlockEntity>,
        other_pos: &BlockPos,
        other_inventory: &Arc<dyn Inventory>,
    ) -> Result<Option<StorageTransfer>, StorageTransferError> {
        if !world.level.save_enabled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let members = live_block_inventory(world, other_pos, other_inventory)
            .ok_or(StorageTransferError::StaleContainer)?;
        if !is_checkpoint_container(members.entity.as_ref()) {
            return Ok(None);
        }
        self.prepare_inventory_checkpoint(
            world,
            None,
            hopper,
            [Some(members.entity), members.paired],
        )
        .map(Some)
    }

    fn prepare_inventory_checkpoint(
        &self,
        world: &Arc<World>,
        player: Option<&Arc<Player>>,
        primary: Arc<dyn BlockEntity>,
        [second, third]: [Option<Arc<dyn BlockEntity>>; 2],
    ) -> Result<StorageTransfer, StorageTransferError> {
        let relative = world
            .level
            .level_folder
            .dim_folder
            .strip_prefix(&self.storage_root)
            .map_err(|_| StorageTransferError::Busy)?
            .to_path_buf();
        let transfer = StorageTransfer {
            primary: TerrainTarget::loaded(world, primary)?,
            related: [
                second
                    .map(|entity| TerrainTarget::loaded(world, entity))
                    .transpose()?,
                third
                    .map(|entity| TerrainTarget::loaded(world, entity))
                    .transpose()?,
            ],
            world: world.clone(),
        };
        if !self.storage_checkpoint.transfers.admit(
            &self.player_data_storage.checkpoint,
            !self.storage_checkpoint.manual_capture_requested(),
            player,
            &relative,
            &transfer,
        ) {
            return Err(StorageTransferError::Busy);
        }
        Ok(transfer)
    }
}

struct Collecting {
    access: OwnedRwLockWriteGuard<()>,
    changed: bool,
    players: FxHashMap<Uuid, Arc<Player>>,
    terrain: FxHashMap<(PathBuf, Vector2<i32>), (Arc<World>, SyncChunk)>,
    item_records: FxHashMap<SavedItemRecord, Option<NbtCompound>>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Idle,
    Collecting(Collecting),
    Writing(u64),
    Retry {
        data: Arc<SaveCheckpoint>,
        next_attempt: Instant,
    },
}

impl Phase {
    fn collecting(
        &mut self,
        fence: &CheckpointFence,
        start_allowed: bool,
    ) -> Option<&mut Collecting> {
        if matches!(self, Self::Idle) && start_allowed && !fence.is_pending() {
            let access = fence.try_write()?;
            fence.set_pending(true);
            *self = Self::Collecting(Collecting {
                access,
                changed: false,
                players: FxHashMap::default(),
                terrain: FxHashMap::default(),
                item_records: FxHashMap::default(),
            });
        }
        match self {
            Self::Collecting(batch) => Some(batch),
            _ => None,
        }
    }
}

#[derive(Default)]
struct State {
    phase: Phase,
    revision: u64,
    writer: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct TransferCheckpoints {
    state: Mutex<State>,
}

/// Prevents the checkpoint boundary from passing a pickup in progress.
pub struct ItemPickupCheckpoint<'a> {
    state: MutexGuard<'a, State>,
    player: &'a Arc<Player>,
    records: Vec<SavedItemRecord>,
    remainder: Option<ItemPickupRemainder>,
}

impl ItemPickupCheckpoint<'_> {
    pub(crate) fn record(mut self, item: &ItemEntity) {
        if let Phase::Collecting(batch) = &mut self.state.phase {
            batch
                .players
                .entry(self.player.gameprofile.id)
                .or_insert_with(|| self.player.clone());
            batch
                .item_records
                .extend(self.records.into_iter().map(|record| (record, None)));
            if let Some(remainder) = self.remainder {
                item.remember_pickup_remainder(remainder.site.clone(), remainder.count);
                batch
                    .item_records
                    .insert(remainder.site, Some(remainder.actor));
            }
            batch.changed = true;
        }
    }
}

impl TransferCheckpoints {
    fn prepare_item_pickup<'a>(
        &'a self,
        fence: &CheckpointFence,
        start_allowed: bool,
        player: &'a Arc<Player>,
        records: Vec<SavedItemRecord>,
        remainder: Option<ItemPickupRemainder>,
    ) -> Option<ItemPickupCheckpoint<'a>> {
        let mut state = self.state.try_lock().ok()?;
        let batch = state.phase.collecting(fence, start_allowed)?;
        let new_player = !batch.players.contains_key(&player.gameprofile.id);
        let new_items = records
            .iter()
            .filter(|record| !batch.item_records.contains_key(*record))
            .count()
            + usize::from(remainder.as_ref().is_some_and(|remainder| {
                !records.contains(&remainder.site)
                    && !batch.item_records.contains_key(&remainder.site)
            }));
        (batch.target_count() + usize::from(new_player) + new_items <= MAX_TARGETS).then_some(
            ItemPickupCheckpoint {
                state,
                player,
                records,
                remainder,
            },
        )
    }

    pub(super) fn admit(
        &self,
        fence: &CheckpointFence,
        start_allowed: bool,
        player: Option<&Arc<Player>>,
        relative: &Path,
        transfer: &StorageTransfer,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(batch) = state.phase.collecting(fence, start_allowed) else {
            return false;
        };
        let targets = transfer.targets();
        let chunks = targets
            .clone()
            .enumerate()
            .filter_map(move |(index, target)| {
                let position = target.position();
                let already_counted = targets
                    .clone()
                    .take(index)
                    .any(|prior| prior.position() == position);
                (!already_counted).then(|| ((relative.to_path_buf(), position), &target.chunk))
            });
        let new_player =
            player.is_some_and(|player| !batch.players.contains_key(&player.gameprofile.id));
        let new_targets = usize::from(new_player)
            + chunks
                .clone()
                .filter(|(key, _)| !batch.terrain.contains_key(key))
                .count();
        if batch.target_count() + new_targets > MAX_TARGETS {
            return false;
        }
        if let Some(player) = player {
            batch
                .players
                .entry(player.gameprofile.id)
                .or_insert_with(|| player.clone());
        }
        for (key, chunk) in chunks {
            batch
                .terrain
                .entry(key)
                .or_insert_with(|| (transfer.world.clone(), chunk.clone()));
        }
        true
    }

    fn mark_changed(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Phase::Collecting(batch) = &mut state.phase {
            batch.changed = true;
        }
    }

    /// A sprint can reach the next hopper transfer before the previous one is
    /// durable. Wait only for a dispatched writer, never for a collection or a
    /// retry that needs another tick. Normal ticks keep asynchronous saves.
    pub(super) fn join_writer(&self, server: &Server) {
        let writer = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.writer.take()
        };
        if let Some(writer) = writer {
            server.runtime.block_on(async {
                tokio::select! {
                    result = writer => {
                        if let Err(err) = result {
                            error!("Inventory checkpoint task stopped: {err}");
                        }
                    }
                    () = server.stop_token.cancelled() => {}
                }
            });
        }
    }

    pub(super) fn finish_tick(&self, server: &Arc<Server>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let fence = &server.player_data_storage.checkpoint;
        let (data, access) = match &mut state.phase {
            Phase::Collecting(batch) => {
                let Some(_worlds) = batch.try_reserve_worlds() else {
                    return;
                };
                if !batch.changed {
                    fence.set_pending(false);
                    state.phase = Phase::Idle;
                    return;
                }
                state.revision += 1;
                let revision = state.revision;
                let previous = std::mem::replace(&mut state.phase, Phase::Writing(revision));
                let Phase::Collecting(batch) = previous else {
                    state.phase = previous;
                    return;
                };
                drop(state);
                batch.capture(revision)
            }
            Phase::Retry { data, next_attempt } if Instant::now() >= *next_attempt => {
                let Some(access) = fence.try_write() else {
                    return;
                };
                let data = data.clone();
                state.phase = Phase::Writing(data.revision);
                drop(state);
                (data, access)
            }
            _ => return,
        };

        let task = server.clone();
        let writer = server.spawn_task(async move {
            let _access = access;
            let _ = task.storage_checkpoint.transfers.write(&task, data).await;
        });
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.writer = Some(writer);
    }

    /// A manual save can retry the same image immediately after acquiring the storage fence.
    pub(super) fn take_retry(&self) -> Option<Arc<SaveCheckpoint>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Phase::Retry { data, .. } = &state.phase else {
            return None;
        };
        let data = data.clone();
        state.phase = Phase::Writing(data.revision);
        Some(data)
    }

    pub(super) async fn write(
        &self,
        server: &Server,
        data: Arc<SaveCheckpoint>,
    ) -> Result<(), String> {
        let result = persist(server, data.clone()).await;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        debug_assert!(matches!(state.phase, Phase::Writing(revision) if revision == data.revision));
        match &result {
            Ok(()) => {
                debug!("Inventory checkpoint {} is durable", data.revision);
                state.phase = Phase::Idle;
                server.player_data_storage.checkpoint.set_pending(false);
            }
            Err(err) => {
                error!("Inventory checkpoint {} failed: {err}", data.revision);
                state.phase = Phase::Retry {
                    data,
                    next_attempt: Instant::now() + RETRY_INTERVAL,
                };
            }
        }
        result
    }
}

impl Collecting {
    fn target_count(&self) -> usize {
        self.players.len() + self.terrain.len() + self.item_records.len()
    }

    fn try_reserve_worlds(&self) -> Option<Vec<OwnedMutexGuard<()>>> {
        let mut reserved = FxHashSet::default();
        self.terrain
            .values()
            .map(|(world, _)| world.clone())
            .chain(self.players.values().map(|player| player.world()))
            .filter(|world| reserved.insert(world.uuid))
            .map(|world| world.try_simulation())
            .collect()
    }

    fn capture(self, revision: u64) -> (Arc<SaveCheckpoint>, OwnedRwLockWriteGuard<()>) {
        let mut data = SaveCheckpoint {
            revision,
            players: self
                .players
                .values()
                .map(|player| ServerPlayerData::capture(player))
                .collect(),
            ..SaveCheckpoint::default()
        };
        for ((path, pos), (world, chunk)) in self.terrain {
            data.worlds
                .entry(path)
                .or_default()
                .push((pos, world.capture_storage_chunk(&chunk)));
        }
        let mut updates = FxHashMap::<_, EntityChunkImage>::default();
        for (item, actor) in self.item_records {
            let image = updates.entry((item.world, item.chunk)).or_default();
            image.removed_items.push(item.uuid);
            image.records.extend(actor);
        }
        for ((path, pos), image) in updates {
            data.entities.entry(path).or_default().push((pos, image));
        }
        (Arc::new(data), self.access)
    }
}

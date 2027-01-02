//! Applies asynchronous entity chunk results under their simulation owners.

use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex, PoisonError, TryLockError, Weak, atomic::Ordering::Relaxed},
};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::entity::EntityType;
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_util::shard_map::TryResult;
use sculith_world::{
    chunk::{ChunkEntityData, io::Dirtiable},
    level::SyncEntityChunk,
};
use uuid::Uuid;

use crate::{
    entity::{
        Entity, EntityBase,
        boss::ender_dragon::phase::SitBreathingPhase,
        item::ItemEntity,
        r#type::{from_type, load_entity_from_nbt, self_and_passengers},
    },
    plugin::server::packet::PacketSentEvent,
    server::{Server, TickDeadline},
};

use super::{
    RegionId, RegionLayout, World,
    entity_index::{contains_live_uuid, extend_registry},
    entity_save_records,
    entity_tracker::{EntityTracker, RestoredMobSpawn},
    regional_campfires::RegionalEntityUpdate,
    saved_chunk_pos,
};

const REGIONAL_CHUNKS_PER_STEP: usize = 4;
const REGIONAL_ACTORS_PER_CHUNK: usize = 16;
const PREPARED_CHUNK_LIMIT: usize = 16;

#[derive(Default)]
pub(super) struct EntityChunkChanges {
    pending: Mutex<PendingEntityChunks>,
    ended_breaths: Mutex<VecDeque<(Uuid, Uuid)>>,
    // Manual entity snapshots and residency transitions share the saved cache.
    pub(super) snapshot: tokio::sync::RwLock<()>,
}

type PendingEntityChunks = FxHashMap<Vector2<i32>, Option<Box<PreparedChunkMobs>>>;

/// Ready positions for one active extent. The pending table owns the work.
#[derive(Default)]
pub(super) struct RegionalEntityChunks(Mutex<ReadyEntityChunks>);

#[derive(Default)]
struct ReadyEntityChunks {
    order: VecDeque<Vector2<i32>>,
    queued: FxHashSet<Vector2<i32>>,
}

impl RegionalEntityChunks {
    fn offer(&self, pos: Vector2<i32>) {
        let mut ready = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if ready.queued.insert(pos) {
            ready.order.push_back(pos);
        }
    }

    fn has_work(&self) -> bool {
        self.0.try_lock().is_ok_and(|ready| !ready.order.is_empty())
    }

    fn take_ready(&self, pending: &PendingEntityChunks) -> Vec<Vector2<i32>> {
        let mut ready = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut batch = Vec::new();
        for _ in 0..REGIONAL_CHUNKS_PER_STEP {
            let Some(pos) = ready.order.pop_front() else {
                break;
            };
            ready.queued.remove(&pos);
            if pending.get(&pos).is_some_and(Option::is_none) {
                batch.push(pos);
            }
        }
        batch
    }

    pub(super) fn clear(&self) {
        let mut ready = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ready.order.clear();
        ready.queued.clear();
    }
}

struct PreparedChunkMobs {
    chunk: Weak<ChunkEntityData>,
    actors: FxHashMap<Uuid, Arc<dyn EntityBase>>,
}

impl PreparedChunkMobs {
    fn take(&mut self, record: &NbtCompound, pos: Vector2<i32>) -> Option<Arc<dyn EntityBase>> {
        let (kind, uuid, position) = preparable_mob(record, pos)?;
        let base = self.actors.get(&uuid)?.get_entity();
        if base.entity_type != kind || base.pos.load() != position {
            return None;
        }
        self.actors.remove(&uuid)
    }
}

pub(super) type ChunkActor = (Vector2<i32>, Arc<dyn EntityBase>);

pub(super) struct EntityRegistration<'a, Ids: AsRef<[Uuid]> = [Uuid; 1]> {
    active: &'a Mutex<FxHashSet<Uuid>>,
    ids: Ids,
}

impl<Ids: AsRef<[Uuid]>> Drop for EntityRegistration<'_, Ids> {
    fn drop(&mut self) {
        let mut pending = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        for uuid in self.ids.as_ref() {
            pending.remove(uuid);
        }
    }
}

fn regional_actor_position(
    record: &NbtCompound,
    chunk: Vector2<i32>,
) -> Option<(Vector3<f64>, bool)> {
    let id = record.get_string("id")?;
    if matches!(
        id.strip_prefix("minecraft:").unwrap_or(id),
        "armor_stand" | "item" | "experience_orb" | "marker"
    ) {
        return unlinked_saved_identity(record, chunk).map(|(_, position)| (position, false));
    }
    // Persistent livestock do not enter the world's natural spawn counts.
    if record.get_bool("PersistenceRequired") != Some(true) {
        return None;
    }
    preparable_mob(record, chunk).map(|(_, _, position)| (position, true))
}

fn unlinked_saved_identity(
    record: &NbtCompound,
    chunk: Vector2<i32>,
) -> Option<(Uuid, Vector3<f64>)> {
    if record.get("Team").is_some()
        || record
            .get_list("Passengers")
            .is_some_and(|riders| !riders.is_empty())
    {
        return None;
    }
    let uuid = record.get_uuid("UUID")?;
    let position = Entity::saved_position(record)?;
    (BlockPos::floored_v(position).chunk_position() == chunk).then_some((uuid, position))
}

fn preparable_mob(
    record: &NbtCompound,
    chunk: Vector2<i32>,
) -> Option<(&'static EntityType, Uuid, Vector3<f64>)> {
    let id = record.get_string("id")?;
    let kind = EntityType::from_name(id.strip_prefix("minecraft:").unwrap_or(id))?;
    // Only these built-in mobs have had their constructors and restoration
    // paths checked for regional use.
    if ![
        &EntityType::CHICKEN,
        &EntityType::COW,
        &EntityType::PIG,
        &EntityType::SHEEP,
    ]
    .contains(&kind)
        || record.get("leash").is_some()
    {
        return None;
    }
    let (uuid, position) = unlinked_saved_identity(record, chunk)?;
    Some((kind, uuid, position))
}

fn init_loaded_actor(entity: &dyn EntityBase) {
    match entity.get_mob() {
        Some(mob) => mob.mob_init_data_tracker(),
        None => entity.init_data_tracker(),
    }
    // Drops must not repeat their launch animation, but projectiles need
    // their saved direction. Motion components are bounded during NBT load.
    let base = entity.get_entity();
    let projectile = entity.get_projectile_owner().is_some();
    if !projectile || !base.velocity.load().length_squared().is_finite() {
        base.velocity.store(Vector3::default());
    }
}

/// A moving actor's old column may be empty. Read every destination before
/// clearing any source, including on shutdown, so a failed read is retryable.
pub(super) struct EntityWrites {
    ready: Vec<(SyncEntityChunk, Vec<NbtCompound>)>,
    _storage: tokio::sync::OwnedRwLockReadGuard<()>,
}

#[derive(Clone, Copy)]
pub(super) enum SnapshotMode {
    Save,
    Unload,
}

impl EntityWrites {
    pub(super) async fn prepare(
        world: &World,
        entities: &[Arc<dyn EntityBase>],
        snapshot_chunks: impl IntoIterator<Item = Vector2<i32>>,
    ) -> io::Result<Self> {
        // A failed checkpoint can fence off terrain reads until replay. Waiting
        // for one here would block shutdown before it can cancel those readers.
        let storage = world
            .level
            .try_entity_storage_access()
            .ok_or_else(|| io::Error::other("Entity storage is reserved by a checkpoint"))?;
        let mut groups = entity_save_records(world, entities);
        // A live column that became empty must drop its former actors.
        for pos in snapshot_chunks {
            groups.entry(pos).or_default();
        }

        let mut writes = Vec::with_capacity(groups.len());
        for (pos, records) in groups {
            let chunk = if records.is_empty() {
                let Some(chunk) = world.level.get_entity_chunk_sync(&pos) else {
                    continue;
                };
                chunk
            } else {
                world.level.get_entity_chunk(pos).await?
            };
            writes.push((chunk, records));
        }
        Ok(Self {
            ready: writes,
            _storage: storage,
        })
    }

    pub(super) fn commit(self, world: &World, mode: SnapshotMode) {
        for (chunk, records) in self.ready {
            let mut data = chunk.data.lock().unwrap_or_else(PoisonError::into_inner);
            store_entity_records(world, &chunk, &mut data, records);
            if matches!(mode, SnapshotMode::Unload) {
                // The next checkpoint must not rewrite this column from an empty roster.
                chunk.live.store(false, Relaxed);
            }
        }
    }
}

fn store_entity_records(
    world: &World,
    chunk: &ChunkEntityData,
    data: &mut Vec<NbtCompound>,
    records: Vec<NbtCompound>,
) {
    let live = chunk.live.load(Relaxed);
    if live || !records.is_empty() {
        if live {
            world.retain_parked(data);
        }
        if data.is_empty() {
            *data = records;
        } else {
            ChunkEntityData::merge_records(data, false, records);
        }
        chunk.mark_dirty(true);
    }
}

impl World {
    pub(super) fn can_restore_actor(&self, server: &Server, record: &NbtCompound) -> bool {
        server.content.can_restore(record) && !self.raid_storage.parks(record)
    }

    /// A live chunk owns only the records the current pack could instantiate.
    /// Keep unavailable trees verbatim on unload, explicit save and checkpoint.
    pub(super) fn retain_parked(&self, records: &mut Vec<NbtCompound>) {
        let Some(server) = self.server.upgrade() else {
            records.clear();
            return;
        };
        records.retain(|record| !self.can_restore_actor(&server, record));
    }

    pub(super) fn reserve_entity_registration(&self, uuid: Uuid) -> Option<EntityRegistration<'_>> {
        self.reserve_entity_registrations([uuid])
    }

    // Hold the same lock as chunk restoration for the entire admission. A
    // failed insert can refer to a previous group or an earlier ID in this one.
    pub(super) fn reserve_entity_registrations<Ids: AsRef<[Uuid]>>(
        &self,
        ids: Ids,
    ) -> Option<EntityRegistration<'_, Ids>> {
        let active = &self.entity_index.registering;
        let mut pending = active.lock().unwrap_or_else(PoisonError::into_inner);
        let live = self.entities.load();
        let group = ids.as_ref();
        for (offset, &uuid) in group.iter().enumerate() {
            if contains_live_uuid(&live, uuid) || !pending.insert(uuid) {
                for previous in &group[..offset] {
                    pending.remove(previous);
                }
                return None;
            }
        }
        Some(EntityRegistration { active, ids })
    }

    pub(crate) fn queue_entity_chunk_changes(
        &self,
        positions: impl IntoIterator<Item = Vector2<i32>>,
    ) {
        let mut pending = self
            .entity_chunk_changes
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let layout = self.region_layout.load();
        for pos in positions {
            if pending.entry(pos).or_insert(None).is_none()
                && let Some(ready) = layout.entity_chunk_work_at(pos)
            {
                ready.offer(pos);
            }
        }
    }

    pub(super) fn publish_entity_chunk_layout(
        &self,
        layout: &Arc<RegionLayout>,
    ) -> Arc<RegionLayout> {
        // Arrivals and regional commits check their layout under this lock.
        // Seed the new extents before publishing them, including positions
        // which had no active owner or were claimed by an old regional job.
        let pending = self
            .entity_chunk_changes
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = self.region_layout.load();
        if layout.is_empty() {
            previous.clear_entity_chunk_work();
        } else {
            for (&pos, prepared) in pending.iter() {
                if prepared.is_none()
                    && let Some(ready) = layout.entity_chunk_work_at(pos)
                    && !previous
                        .entity_chunk_work_at(pos)
                        .is_some_and(|old| std::ptr::eq(old, ready))
                {
                    ready.offer(pos);
                }
            }
        }
        self.region_layout.swap(layout.clone())
    }

    pub(super) fn clear_prepared_chunk_mobs(&self) {
        for bundle in self
            .entity_chunk_changes
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values_mut()
        {
            *bundle = None;
        }
    }

    pub(super) fn request_entity_chunks(self: &Arc<Self>, positions: Vec<Vector2<i32>>) {
        let mut received = self.level.receive_entity_chunks(positions.clone());
        let stop = self.level.cancel_token.clone();
        let world = Arc::downgrade(self);
        self.level.spawn_task(async move {
            let mut delivered = 0;
            let mut batch = Vec::with_capacity(64);
            while received.recv_many(&mut batch, 64).await > 0 {
                delivered += batch.len();
                let Some(world) = world.upgrade() else {
                    break;
                };
                world.queue_entity_chunk_changes(batch.iter().filter_map(|(weak, _)| {
                    let chunk = weak.upgrade()?;
                    Some(Vector2::new(chunk.x, chunk.z))
                }));
                batch.clear();
            }
            if delivered < positions.len() {
                // An unreadable column has no cache entry. Retry only for
                // active watchers, without keeping the world alive.
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                }
                if let Some(world) = world.upgrade() {
                    let retry: Vec<_> = positions
                        .into_iter()
                        .filter(|pos| {
                            world.level.is_chunk_watched(pos)
                                && world.level.get_entity_chunk_sync(pos).is_none()
                        })
                        .collect();
                    if !retry.is_empty() {
                        world.request_entity_chunks(retry);
                    }
                }
            }
        });
    }

    /// Drains work after movement, using the current cache and watchers for each position.
    pub(crate) fn apply_entity_chunk_changes(self: &Arc<Self>) {
        let Ok(snapshot) = self.entity_chunk_changes.snapshot.try_write() else {
            return;
        };
        let (added, removed) = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_force_watches(|pos| self.level.is_chunk_loaded(pos));
        if !added.is_empty() || !removed.is_empty() {
            super::chunker::EntityChunkWatchChanges::register(self, &added, &removed)
                .dispatch(self);
        }
        let (pending, access) = {
            let mut changes = self
                .entity_chunk_changes
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if changes.is_empty() {
                return;
            }
            let Some(access) = self.level.try_entity_storage_access() else {
                return;
            };
            self.region_layout.load().clear_entity_chunk_work();
            (std::mem::take(&mut *changes), access)
        };
        let active = self
            .active_chunks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut retire = FxHashMap::default();
        let mut activate = Vec::new();
        for (pos, prepared) in pending {
            let Some(chunk) = self.level.get_entity_chunk_sync(&pos) else {
                continue;
            };
            if self.level.is_chunk_watched(&pos) {
                self.load_chunk_actors(pos, &chunk, prepared.map(|bundle| *bundle), &mut activate);
            } else if !active.contains(&pos) {
                retire.insert(pos, chunk);
            }
        }
        let (retired, cleaned) = self.retire_chunk_entities(retire);
        let actors = self.register_chunk_actors(&activate);
        self.level
            .clean_entity_chunks_with_retirement(cleaned, access);
        drop(snapshot);

        // Packet observers may request a save. The registry and saved cache
        // are already consistent before tracking can invoke their callbacks.
        self.finish_chunk_entity_removal(retired);
        self.publish_chunk_actors(actors);
    }

    pub(super) fn publish_chunk_actors(&self, actors: Vec<ChunkActor>) {
        if actors.is_empty() {
            return;
        }
        let players = self.players.load();
        for (pos, entity) in actors {
            if entity.get_entity().is_removed() {
                continue;
            }
            self.track_new_entity(&entity, false);
            self.finish_entity_registration(&entity);
            for player in players.iter().filter(|player| {
                player
                    .watched_section
                    .load()
                    .is_within_distance(pos.x, pos.y)
            }) {
                player.try_restore_vehicle(&entity);
            }
        }
    }

    pub(super) fn activate_regional_entity_chunks(
        self: &Arc<Self>,
        server: &Server,
        owner: RegionId,
        deadline: TickDeadline,
        ready: &RegionalEntityChunks,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) {
        if server.tick_rate_manager.is_frozen() || !ready.has_work() {
            return;
        }
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            return;
        };
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return;
        };
        let Some(_access) = self.level.try_entity_storage_access() else {
            return;
        };
        let Ok(_snapshot) = self.entity_chunk_changes.snapshot.try_read() else {
            return;
        };
        let Ok(pending) = self.entity_chunk_changes.pending.try_lock() else {
            return;
        };
        let candidates = ready.take_ready(&pending);
        drop(pending);
        let item_timers = ItemEntity::timers_unobserved(server);
        for pos in candidates {
            if owns(pos)
                && !self.try_process_regional_chunk(pos, owner, deadline, item_timers, owns)
                && owns(pos)
            {
                // Retry after the other ready positions. A new extent will
                // find this position in the pending table during publication.
                ready.offer(pos);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "saved records and live registrations commit together under the same guards"
    )]
    fn try_process_regional_chunk(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        owner: RegionId,
        deadline: TickDeadline,
        item_timers: bool,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> bool {
        let Some(chunk) = self.level.try_with_watched_entity_chunk(pos, Arc::clone) else {
            return false;
        };
        let Ok(mut records) = chunk.data.try_lock() else {
            return false;
        };
        if chunk.live.load(Relaxed) || records.len() > REGIONAL_ACTORS_PER_CHUNK {
            return false;
        }
        // Mixed chunks are partitioned by the normal activation path below.
        if let Some(server) = self.server.upgrade()
            && records
                .iter()
                .any(|record| !self.can_restore_actor(&server, record))
        {
            return false;
        }
        let Some(positions) = records
            .iter()
            .map(|record| regional_actor_position(record, pos))
            .collect::<Option<Vec<_>>>()
        else {
            return self.try_prepare_chunk_mobs(pos, &chunk, &records, owns);
        };
        let terrain = if positions.iter().any(|&(_, needs_terrain)| needs_terrain) {
            let TryResult::Present(loaded) = self.level.loaded_chunks.try_get(&pos) else {
                return false;
            };
            Some(Arc::clone(loaded.value()))
        } else {
            None
        };
        let schedules_actor = |entity: &dyn EntityBase| {
            let base = entity.get_entity();
            super::regional_actors::has_mob_work(base)
                || base.entity_type == &EntityType::EXPERIENCE_ORB
                || item_timers && base.entity_type == &EntityType::ITEM
        };
        let can_pair = self
            .server
            .upgrade()
            .is_some_and(|server| !server.plugin_manager.has_handlers::<PacketSentEvent>());
        let mut actors = Vec::with_capacity(records.len());
        let mut mob_spawns = FxHashMap::default();
        for (record, (position, restored_mob)) in records.iter().zip(positions) {
            let Some(entity) = load_entity_from_nbt(record, position, self) else {
                return false;
            };
            if entity.get_entity().chunk_pos.load() != pos {
                return false;
            }
            init_loaded_actor(entity.as_ref());
            if let (Some(item), Some(storage)) =
                (entity.get_item_entity(), self.entity_storage_path())
            {
                item.restore_saved_item_records(storage, pos, record);
            }
            if can_pair
                && restored_mob
                && let Some(spawn) = RestoredMobSpawn::prepare(&entity)
            {
                mob_spawns.insert(entity.get_entity().entity_id, spawn);
            }
            if item_timers
                && let Some(item) =
                    (entity.as_ref() as &dyn std::any::Any).downcast_ref::<ItemEntity>()
            {
                item.start_regional_timer(owner, deadline);
            } else if entity.get_entity().entity_type == &EntityType::EXPERIENCE_ORB {
                entity
                    .get_entity()
                    .start_regional_drop_motion(owner, deadline);
            } else if entity.get_entity().regional_effects.load(Relaxed)
                && let Some(living) = entity.get_living_entity()
            {
                living.start_restored_regional_effects(deadline);
            }
            if super::regional_actors::has_mob_growth(entity.get_entity())
                && let Some(ageable) = entity.get_mob().and_then(|mob| mob.as_ageable())
            {
                ageable.get_ageable_data().start_restored_growth(deadline);
            }
            actors.push((pos, entity));
        }

        // Publish restored actors and their work together. Moves take the same assignment lock.
        let mut actor_plan = if actors
            .iter()
            .any(|(_, entity)| schedules_actor(entity.as_ref()))
        {
            let Ok(plan) = self.regional_actors.try_write() else {
                return false;
            };
            Some(plan)
        } else {
            None
        };
        let Ok(registering) = self.entity_index.registering.try_lock() else {
            return false;
        };
        if actors
            .iter()
            .any(|(_, entity)| registering.contains(&entity.get_entity().entity_uuid))
        {
            return false;
        }
        let Ok(mut updates) = self.regional_entity_updates.0.try_lock() else {
            return false;
        };
        let Ok(mut pending) = self.entity_chunk_changes.pending.try_lock() else {
            return false;
        };
        let Some(added) = self
            .level
            .try_with_watched_entity_chunk(pos, |current| {
                // A replacement terrain chunk can change a restored mob's biome.
                let _terrain = if let Some(terrain) = &terrain {
                    let TryResult::Present(loaded) = self.level.loaded_chunks.try_get(&pos) else {
                        return None;
                    };
                    if !Arc::ptr_eq(loaded.value(), terrain) {
                        return None;
                    }
                    Some(loaded)
                } else {
                    None
                };
                if !Arc::ptr_eq(current, &chunk) || !owns(pos) || pending.remove(&pos).is_none() {
                    return None;
                }
                let added = self.register_chunk_actors(&actors);
                if let Some(plan) = actor_plan.as_mut() {
                    for (_, actor) in &added {
                        if schedules_actor(actor.as_ref()) {
                            Arc::make_mut(plan).assign(owner, actor.clone());
                        }
                    }
                }
                records.clear();
                chunk.live.store(true, Relaxed);
                Some(added)
            })
            .flatten()
        else {
            return false;
        };
        if added.is_empty() {
            return true;
        }
        tracing::trace!(world = %self.uuid, ?pos, count = added.len(), "Restored saved entities on their region");
        let pairable: Vec<_> = added
            .iter()
            .filter(|(_, actor)| {
                let base = actor.get_entity();
                base.entity_type == &EntityType::ITEM
                    || base.entity_type == &EntityType::EXPERIENCE_ORB
                    || mob_spawns.contains_key(&base.entity_id)
            })
            .map(|(_, actor)| actor.clone())
            .collect();
        updates.push(RegionalEntityUpdate::Loaded(added));
        drop(pending);
        drop(updates);
        drop(registering);
        drop(actor_plan);
        drop(records);

        if can_pair
            && !pairable.is_empty()
            && let Some(server) = self.server.upgrade()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
        {
            self.try_publish_restored_actors(pos, owns, &pairable, &mob_spawns);
        }
        true
    }

    fn try_publish_restored_actors(
        &self,
        pos: Vector2<i32>,
        owns: &impl Fn(Vector2<i32>) -> bool,
        actors: &[Arc<dyn EntityBase>],
        mob_spawns: &FxHashMap<i32, RestoredMobSpawn>,
    ) {
        let mut java_recipients = FxHashMap::default();
        for actor in actors {
            // A layout change takes the writer. Do not pair under a revoked owner.
            let Ok(_layout) = self.regional_actors.try_read() else {
                break;
            };
            if !owns(pos) {
                break;
            }
            if let Some(spawn) = mob_spawns.get(&actor.get_entity().entity_id) {
                self.entity_tracker.try_publish_restored_mob(
                    self,
                    actor,
                    pos,
                    spawn,
                    &mut java_recipients,
                );
            } else {
                self.entity_tracker.try_publish_restored_drop(
                    self,
                    actor,
                    pos,
                    &mut java_recipients,
                );
            }
        }
        EntityTracker::flush_regional_java_packets(java_recipients);
    }

    fn try_prepare_chunk_mobs(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        chunk: &SyncEntityChunk,
        records: &[NbtCompound],
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> bool {
        let Ok(pending) = self.entity_chunk_changes.pending.try_lock() else {
            return false;
        };
        let can_prepare = |pending: &PendingEntityChunks| {
            pending.get(&pos).is_some_and(Option::is_none)
                && pending
                    .values()
                    .filter(|bundle| bundle.is_some())
                    .take(PREPARED_CHUNK_LIMIT)
                    .count()
                    < PREPARED_CHUNK_LIMIT
        };
        if !can_prepare(&pending) {
            return false;
        }
        drop(pending);

        let actors: FxHashMap<_, _> = records
            .iter()
            .filter_map(|record| preparable_mob(record, pos))
            .map(|(kind, uuid, position)| (uuid, from_type(kind, position, self, uuid)))
            .collect();
        if actors.is_empty() {
            return false;
        }

        let Ok(mut pending) = self.entity_chunk_changes.pending.try_lock() else {
            return false;
        };
        self.level.try_with_watched_entity_chunk(pos, |current| {
            if !Arc::ptr_eq(current, chunk) || !owns(pos) || !can_prepare(&pending) {
                return false;
            }
            let count = actors.len();
            pending.insert(
                pos,
                Some(Box::new(PreparedChunkMobs {
                    chunk: Arc::downgrade(chunk),
                    actors,
                })),
            );
            tracing::trace!(world = %self.uuid, ?pos, count, "Prepared saved mobs on their region");
            true
        }) == Some(true)
    }

    // The fight can restore a dragon before the adjacent cloud column. Do
    // not load a column just to clean it up, or poll for it each tick.
    pub(crate) fn defer_breath_cleanup(&self, dragon: Uuid, cloud: Uuid) {
        // Broken links (including a bottled cloud) may never arrive.
        const MAX_LINKS: usize = 16;
        let mut links = self
            .entity_chunk_changes
            .ended_breaths
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if links.len() == MAX_LINKS {
            links.pop_front();
        }
        links.push_back((dragon, cloud));
    }

    fn take_ended_breath(&self, actor: &dyn EntityBase) -> bool {
        let mut links = self
            .entity_chunk_changes
            .ended_breaths
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let id = actor.get_entity().entity_uuid;
        let Some(index) = links
            .iter()
            .position(|&(owner, cloud)| cloud == id && SitBreathingPhase::owns_cloud(owner, actor))
        else {
            return false;
        };
        links.remove(index);
        true
    }

    fn load_chunk_actors(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        chunk: &SyncEntityChunk,
        prepared: Option<PreparedChunkMobs>,
        actors: &mut Vec<ChunkActor>,
    ) {
        if chunk.live.load(Relaxed) {
            return;
        }
        let records = {
            let mut data = chunk.data.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(records) = self
                .level
                .try_with_watched_entity_chunk(pos, |current| {
                    Arc::ptr_eq(current, chunk).then(|| {
                        chunk.live.store(true, Relaxed);
                        let Some(server) = self.server.upgrade() else {
                            return std::mem::take(&mut *data);
                        };
                        data.extract_if(.., |record| self.can_restore_actor(&server, record))
                            .collect()
                    })
                })
                .flatten()
            else {
                self.queue_entity_chunk_changes([pos]);
                return;
            };
            records
        };
        let mut prepared = prepared.filter(|bundle| bundle.chunk.as_ptr() == Arc::as_ptr(chunk));
        for record in &records {
            let root = if let Some(entity) = prepared
                .as_mut()
                .and_then(|bundle| bundle.take(record, pos))
            {
                let base = entity.get_entity();
                let biome = self.level.get_rough_biome(&base.block_pos.load());
                base.current_biome.store(Arc::new(biome));
                entity.read_nbt_non_mut(record);
                entity
            } else {
                let Some(entity) = load_entity_from_nbt(record, Vector3::default(), self) else {
                    continue;
                };
                entity
            };
            // Filter before registration or tracking. Never discard a
            // passenger tree through a saved breath link.
            if root.get_entity().entity_type == &EntityType::AREA_EFFECT_CLOUD
                && !root.get_entity().has_passengers()
                && self.take_ended_breath(root.as_ref())
            {
                chunk.mark_dirty(true);
                continue;
            }
            for entity in self_and_passengers(&root) {
                init_loaded_actor(entity.as_ref());
                if let (Some(item), Some(storage)) =
                    (entity.get_item_entity(), self.entity_storage_path())
                {
                    item.restore_saved_item_records(storage, pos, record);
                }
                actors.push((pos, entity));
            }
        }
    }

    fn register_chunk_actors(&self, actors: &[ChunkActor]) -> Vec<ChunkActor> {
        let mut added = Vec::new();
        if !actors.is_empty() {
            self.entities.rcu(|current| {
                extend_registry(current, |known| {
                    added.clear();
                    added.extend(
                        actors
                            .iter()
                            .filter(|(_, entity)| known.insert(entity.get_entity().entity_uuid))
                            .cloned(),
                    );
                    if added.is_empty() {
                        return current.clone();
                    }
                    let mut next = Vec::with_capacity(current.len() + added.len());
                    next.extend_from_slice(current);
                    next.extend(added.iter().map(|(_, actor)| actor.clone()));
                    Arc::new(next)
                })
            });
        }
        added
    }

    fn retire_chunk_entities(
        &self,
        chunks: FxHashMap<Vector2<i32>, SyncEntityChunk>,
    ) -> (Vec<Arc<dyn EntityBase>>, Vec<Vector2<i32>>) {
        if chunks.is_empty() {
            return (Vec::new(), Vec::new());
        }
        // NBT preparation can touch actor locks. Do it before pinning the view
        // so an arriving watcher does not have to wait for serialization.
        let mut by_chunk = FxHashMap::<_, Vec<_>>::default();
        for entity in self.entities.load().iter() {
            let pos = saved_chunk_pos(entity.as_ref());
            if chunks.contains_key(&pos) {
                by_chunk.entry(pos).or_default().push(entity.clone());
            }
        }

        let mut retired = Vec::new();
        let mut cleaned = Vec::new();
        let mut retry = Vec::new();
        for (pos, chunk) in chunks {
            let entities = by_chunk.remove(&pos).unwrap_or_default();
            let mut grouped = entity_save_records(self, &entities);
            let records = grouped.remove(&pos).unwrap_or_default();
            if !grouped.is_empty() {
                retry.push(pos);
                continue;
            }
            let mut data = match chunk.data.try_lock() {
                Ok(data) => data,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    retry.push(pos);
                    continue;
                }
            };
            let active = self
                .active_chunks
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            // Only pin movement during validation and commit. NBT hooks above
            // may move an actor themselves and must be able to take the permit.
            let _placement = if entities.is_empty() {
                None
            } else {
                Some(match self.regional_actors.try_write() {
                    Ok(placement) => placement,
                    Err(TryLockError::Poisoned(error)) => error.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        retry.push(pos);
                        continue;
                    }
                })
            };
            if !active.contains(&pos)
                && entities.iter().all(|entity| {
                    let base = entity.get_entity();
                    !base.is_removed()
                        && std::ptr::eq(base.world.load().as_ref(), self)
                        && saved_chunk_pos(entity.as_ref()) == pos
                })
                && self.level.try_with_unwatched_entity_chunk(pos, &chunk, || {
                    store_entity_records(self, &chunk, &mut data, records);
                    for entity in &entities {
                        entity.get_entity().mark_unloaded_to_chunk();
                    }
                    chunk.live.store(false, Relaxed);
                })
            {
                retired.extend(entities);
                cleaned.push(pos);
            } else {
                retry.push(pos);
            }
        }

        if !retired.is_empty() {
            let ids: FxHashSet<_> = retired
                .iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect();
            self.entities.rcu(|current| {
                current
                    .iter()
                    .filter(|entity| !ids.contains(&entity.get_entity().entity_id))
                    .cloned()
                    .collect::<Vec<_>>()
            });
        }
        self.queue_entity_chunk_changes(retry);
        (retired, cleaned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_config::{
        AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
    };
    use sculith_data::{effect::StatusEffect, item::Item, item_stack::ItemStack, potion::Effect};
    use std::{
        any::Any,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    use crate::{
        data::VanillaData,
        entity::{
            ai::test_support::world,
            decoration::armor_stand::ArmorStandEntity,
            item::RegionalItemStep,
            living::{LivingEntity, RegionalActorDelivery},
            passive::cow::CowEntity,
        },
        world::tick_regions::TickRegions,
    };

    #[tokio::test]
    async fn chunk_registration_reuses_only_the_published_roster()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::AtomicUsize;

        struct Counted {
            base: Entity,
            reads: AtomicUsize,
            replacement: Option<Arc<dyn EntityBase>>,
        }

        impl EntityBase for Counted {
            fn get_entity(&self) -> &Entity {
                if self.reads.fetch_add(1, Relaxed) == 0
                    && let Some(winner) = &self.replacement
                {
                    self.base
                        .world
                        .load()
                        .entities
                        .store(Arc::new(vec![winner.clone()]));
                }
                &self.base
            }
            fn get_living_entity(&self) -> Option<&LivingEntity> {
                None
            }
            fn cast_any(&self) -> &dyn Any {
                self
            }
        }

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = Vector2::new(0, 0);
        let make = |id, replacement| {
            Arc::new(Counted {
                base: Entity::from_uuid(
                    id,
                    world.clone(),
                    Vector3::new(1.0, 64.0, 1.0),
                    &EntityType::INTERACTION,
                ),
                reads: AtomicUsize::new(0),
                replacement,
            })
        };
        let resident = make(Uuid::new_v4(), None);
        let first = make(Uuid::new_v4(), None);
        let second = make(Uuid::new_v4(), None);
        let third = make(Uuid::new_v4(), None);
        let duplicate = make(second.base.entity_uuid, None);
        let entries = |actor: &Arc<Counted>| -> ChunkActor { (pos, actor.clone()) };

        let _ = world.register_chunk_actors(&[entries(&resident)]);
        let before = world.entities.load_full();
        let added = world.register_chunk_actors(&[
            entries(&first),
            entries(&second),
            entries(&duplicate),
            entries(&first),
        ]);
        assert_eq!(before.len(), 1);
        assert_eq!(added.len(), 2);
        assert!(Arc::ptr_eq(&added[0].1, &entries(&first).1));
        assert!(Arc::ptr_eq(&added[1].1, &entries(&second).1));
        assert!(
            world
                .reserve_entity_registration(second.base.entity_uuid)
                .is_none()
        );
        assert!(world.register_chunk_actors(&[entries(&first)]).is_empty());

        resident.reads.store(0, Relaxed);
        let added = world.register_chunk_actors(&[entries(&third)]);
        assert_eq!(added.len(), 1);
        assert_eq!(resident.reads.load(Relaxed), 0);
        let published = world.entities.load_full();
        assert_eq!(published.len(), 4);

        // A different publication drops the second actor. Its UUID is free again.
        world
            .entities
            .store(Arc::new(vec![resident.clone(), first.clone()]));
        let added = world.register_chunk_actors(&[entries(&duplicate), entries(&first)]);
        assert_eq!(added.len(), 1);
        assert!(Arc::ptr_eq(&added[0].1, &entries(&duplicate).1));
        assert!(resident.reads.load(Relaxed) > 0);
        assert_eq!(published.len(), 4);
        assert_eq!(world.entities.load().len(), 3);

        // Force a lost RCU race. Another writer installed the duplicate's UUID
        // and dropped the resident. Only the winning attempt may be reported.
        world.entities.store(Arc::new(vec![resident.clone()]));
        let trigger = make(Uuid::new_v4(), Some(second.clone()));
        let added = world.register_chunk_actors(&[
            entries(&duplicate),
            entries(&trigger),
            entries(&resident),
        ]);
        assert_eq!(added.len(), 2);
        assert!(Arc::ptr_eq(&added[0].1, &entries(&trigger).1));
        assert!(Arc::ptr_eq(&added[1].1, &entries(&resident).1));
        assert_eq!(world.entities.load().len(), 3);
        assert!(Arc::ptr_eq(&world.entities.load()[0], &entries(&second).1));
        assert!(
            world
                .reserve_entity_registration(first.base.entity_uuid)
                .is_some()
        );
        world.entities.store(Arc::new(Vec::new()));
        world.level.shutdown().await;
        Ok(())
    }

    struct RewatchedActor {
        base: Entity,
        rewatch: AtomicBool,
    }

    impl EntityBase for RewatchedActor {
        fn get_entity(&self) -> &Entity {
            &self.base
        }

        fn get_living_entity(&self) -> Option<&LivingEntity> {
            None
        }

        fn cast_any(&self) -> &dyn Any {
            self
        }

        fn write_custom_nbt(&self, _nbt: &mut NbtCompound) {
            if self.rewatch.swap(false, Relaxed) {
                self.base
                    .world
                    .load()
                    .level
                    .mark_chunks_as_newly_watched(&[self.base.chunk_pos.load()]);
            }
        }
    }

    struct RelocatingActor {
        base: Entity,
        destination: Vector3<f64>,
    }

    impl EntityBase for RelocatingActor {
        fn get_entity(&self) -> &Entity {
            &self.base
        }

        fn get_living_entity(&self) -> Option<&LivingEntity> {
            None
        }

        fn cast_any(&self) -> &dyn Any {
            self
        }

        fn write_custom_nbt(&self, _nbt: &mut NbtCompound) {
            self.base.set_pos(self.destination);
        }
    }

    #[tokio::test]
    async fn a_save_groups_an_actor_by_its_captured_position() {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let position = Vector3::new(-0.5, 64.0, 8.5);
        let destination = Vector3::new(160.5, 64.0, 8.5);
        let actor: Arc<dyn EntityBase> = Arc::new(RelocatingActor {
            base: Entity::new(world.clone(), position, &EntityType::ARMOR_STAND),
            destination,
        });
        world.add_entity_silent(actor.clone());

        let records = entity_save_records(&world, std::slice::from_ref(&actor));
        assert_eq!(actor.get_entity().pos.load(), destination);
        assert_eq!(records.len(), 1);
        let records = &records[&Vector2::new(-1, 0)];
        assert_eq!(records.len(), 1);
        assert_eq!(Entity::saved_position(&records[0]), Some(position));
        world.level.shutdown().await;
    }

    async fn assert_saved_cow(world: &World, pos: Vector2<i32>, uuid: Uuid) -> io::Result<()> {
        let saved = world.level.get_entity_chunk(pos).await?;
        let data = saved.data.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].get_uuid("UUID"), Some(uuid));
        assert_eq!(
            Entity::saved_position(&data[0]),
            Some(Vector3::new(8.5, 64.0, 8.5))
        );
        Ok(())
    }

    #[tokio::test]
    async fn unloading_a_live_column_preserves_its_actor_after_save_and_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let origin = world(&folder);
        let pos = Vector2::new(0, 0);
        let chunk = origin.level.get_entity_chunk(pos).await?;
        origin.level.mark_chunks_as_newly_watched(&[pos]);
        origin.queue_entity_chunk_changes([pos]);
        origin.apply_entity_chunk_changes();
        assert!(chunk.live.load(Relaxed));
        let cow = CowEntity::new(Entity::new(
            origin.clone(),
            Vector3::new(8.5, 64.0, 8.5),
            &EntityType::COW,
        ));
        let uuid = cow.get_entity().entity_uuid;
        origin.add_entity_silent(cow.clone());
        origin.remove_entities_in_chunks([pos]).await?;
        assert!(!chunk.live.load(Relaxed));
        assert!(origin.get_entity_by_uuid(uuid).is_none());
        assert!(!cow.get_entity().mark_discarded());
        origin.save().await?;
        origin.shutdown().await;
        drop(cow);
        drop(origin);

        let reopened = world(&folder);
        assert_saved_cow(&reopened, pos, uuid).await?;
        reopened.level.mark_chunks_as_newly_watched(&[pos]);
        reopened.queue_entity_chunk_changes([pos]);
        reopened.apply_entity_chunk_changes();
        assert!(reopened.get_entity_by_uuid(uuid).is_some());
        assert_eq!(reopened.entities.load().len(), 1);
        reopened.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_force_ticket_loads_saved_actors_and_shares_the_last_watch_with_players()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = Vector2::new(0, 0);
        let uuid = Uuid::new_v4();
        let chunk = world.level.get_entity_chunk(pos).await?;
        let mut record = NbtCompound::new();
        from_type(&EntityType::COW, Vector3::new(8.5, 64.0, 8.5), &world, uuid)
            .write_nbt(&mut record);
        chunk
            .data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        world
            .level
            .loaded_chunks
            .insert(pos, sculith_world::chunk::ChunkData::empty_sync(0, 0));
        world.set_force_loaded_chunks([pos], true);
        world.apply_entity_chunk_changes();
        assert!(world.level.is_chunk_watched(&pos));
        tokio::time::timeout(Duration::from_secs(10), async {
            while world.get_entity_by_uuid(uuid).is_none() {
                tokio::task::yield_now().await;
                world.apply_entity_chunk_changes();
            }
        })
        .await?;

        assert!(world.level.mark_chunks_as_newly_watched(&[pos]).is_empty());
        world.set_force_loaded_chunks([pos], false);
        world.apply_entity_chunk_changes();
        assert!(world.level.is_chunk_watched(&pos));
        assert_eq!(world.entities.load().len(), 1);
        world.set_force_loaded_chunks([pos], true);
        world.apply_entity_chunk_changes();
        assert!(world.level.mark_chunks_as_not_watched([pos]).is_empty());
        assert_eq!(world.entities.load().len(), 1);
        world.clear_force_loaded_chunks();
        world.apply_entity_chunk_changes();
        assert!(!world.level.is_chunk_watched(&pos));
        assert!(world.get_entity_by_uuid(uuid).is_none());
        assert_saved_cow(&world, pos, uuid).await?;
        world.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_move_save_preserves_the_last_source_image_on_shutdown()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let origin = world(&folder);
        let pos = Vector2::new(0, 0);
        let source = origin.level.get_entity_chunk(pos).await?;
        origin.level.mark_chunks_as_newly_watched(&[pos]);
        origin.queue_entity_chunk_changes([pos]);
        origin.apply_entity_chunk_changes();
        assert!(source.live.load(Relaxed));
        let cow = CowEntity::new(Entity::new(
            origin.clone(),
            Vector3::new(8.5, 64.0, 8.5),
            &EntityType::COW,
        ));
        let uuid = cow.get_entity().entity_uuid;
        origin.add_entity_silent(cow.clone());
        origin.save().await?;
        let dir = &origin.level.level_folder.entities_folder;
        let original = std::fs::read(dir.join("r.0.0.pump"))?;
        let damaged = dir.join("r.2.0.pump");
        std::fs::write(&damaged, b"truncated")?;
        cow.get_entity().set_pos(Vector3::new(1024.5, 64.0, 8.5));
        let result = origin.save().await;
        assert!(result.is_err_and(|error| error.contains("Failed to save entities")));
        assert!(origin.get_entity_by_uuid(uuid).is_some());
        origin.shutdown().await;
        assert_eq!(std::fs::read(&damaged)?, b"truncated");
        assert_eq!(std::fs::read(dir.join("r.0.0.pump"))?, original);
        drop(cow);
        drop(origin);

        let reopened = world(&folder);
        assert_saved_cow(&reopened, pos, uuid).await?;
        reopened.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn pending_checkpoint_does_not_park_shutdown_on_a_cold_column()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_config::world::LevelConfig;
        use sculith_data::dimension::Dimension;
        use sculith_util::{arc_cell::ArcCell, world_seed::Seed};
        use sculith_world::{
            data::checkpoint::CheckpointFence, level::Level, world_info::LevelData,
        };

        let folder = tempfile::tempdir()?;
        let fence = Arc::new(CheckpointFence::default());
        let level = Level::with_checkpoint_fence(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
            fence.clone(),
        );
        let world = Arc::new(World::load(
            level,
            Arc::new(ArcCell::from_pointee(LevelData::default(Seed(0)))),
            Dimension::OVERWORLD,
            crate::block::registry::default_registry(),
            Weak::new(),
        ));
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(8.5, 64.0, 8.5),
            &EntityType::COW,
        ));
        world.add_entity_silent(cow);
        fence.set_pending(true);
        drop(fence.materialize_terrain().await);
        tokio::time::timeout(Duration::from_secs(10), world.shutdown()).await?;
        assert!(fence.is_pending());
        let path = world.level.level_folder.entities_folder.join("r.0.0.pump");
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_watcher_during_capture_keeps_the_live_actor() -> std::io::Result<()> {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let pos = Vector2::new(10, 0);
        world.level.spawn_entity_generation(pos);
        let cached = world.level.get_entity_chunk_sync(&pos).unwrap();
        world.level.mark_chunks_as_newly_watched(&[pos]);
        world.queue_entity_chunk_changes([pos]);
        world.apply_entity_chunk_changes();

        let actor = Arc::new(RewatchedActor {
            base: Entity::new(
                world.clone(),
                Vector3::new(160.5, 64.0, 8.5),
                &EntityType::ARMOR_STAND,
            ),
            rewatch: AtomicBool::new(true),
        });
        let id = actor.base.entity_id;
        let uuid = actor.base.entity_uuid;
        world.add_entity_silent(actor.clone());

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([pos]));
        world.apply_entity_chunk_changes();
        assert!(world.level.is_chunk_watched(&pos));
        assert!(cached.live.load(Relaxed));
        assert!(cached.data.lock().unwrap().is_empty());
        assert!(!actor.base.is_removed());
        assert!(world.entity_tracker.has_entity_with_id(id));
        assert_eq!(
            world
                .get_entity_by_uuid(uuid)
                .unwrap()
                .get_entity()
                .entity_id,
            id
        );

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([pos]));
        world.apply_entity_chunk_changes();
        assert!(actor.base.is_removed());
        assert!(world.get_entity_by_uuid(uuid).is_none());
        let reloaded = world.level.get_entity_chunk(pos).await?;
        let saved = reloaded.data.lock().unwrap().clone();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].get_uuid("UUID"), Some(uuid));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn registration_conflicts_release_only_the_new_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let [a, b, c] = [1, 2, 3].map(Uuid::from_u128);
        let first = world.reserve_entity_registration(b).ok_or("first claim")?;
        assert!(world.reserve_entity_registrations([a, c, b]).is_none());
        assert!(world.reserve_entity_registration(b).is_none());
        assert!(world.reserve_entity_registrations([a, c, a]).is_none());
        let next = world.reserve_entity_registrations([a, c]).ok_or("retry")?;
        assert!(world.reserve_entity_registration(c).is_none());
        drop(first);
        assert!(world.reserve_entity_registrations([b, c]).is_none());
        drop(next);
        assert!(world.reserve_entity_registrations([a, b, c]).is_some());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn regional_restore_rechecks_watcher_owner_and_registration() {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let pos = Vector2::new(10, 0);
        let position = Vector3::new(160.5, 64.0, 8.5);
        world.level.spawn_entity_generation(pos);
        let saved = world.level.get_entity_chunk_sync(&pos).unwrap();
        let stand = ArmorStandEntity::new(Entity::new(
            world.clone(),
            position,
            &EntityType::ARMOR_STAND,
        ));
        let uuid = stand.get_entity().entity_uuid;
        let mut record = NbtCompound::new();
        stand.write_nbt(&mut record);
        saved.data.lock().unwrap().push(record);
        world.queue_entity_chunk_changes([pos]);

        let snapshot = world.entity_chunk_changes.snapshot.try_write().unwrap();
        let owns = |chunk| chunk == pos;
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        world.level.mark_chunks_as_newly_watched(&[pos]);
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &|_| false));
        let reservation = world.reserve_entity_registration(uuid).unwrap();
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        assert_eq!(saved.data.lock().unwrap().len(), 1);
        assert!(world.get_entity_by_uuid(uuid).is_none());
        drop(reservation);
        assert!(world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        drop(snapshot);

        let actor = world.get_entity_by_uuid(uuid).unwrap();
        let id = actor.get_entity().entity_id;
        assert_eq!(actor.get_entity().pos.load(), position);
        assert!(saved.live.load(Relaxed));
        assert!(saved.data.lock().unwrap().is_empty());
        assert!(!world.entity_tracker.has_entity_with_id(id));
        world.flush_regional_entity_updates();
        world.apply_entity_chunk_changes();
        assert!(world.entity_tracker.has_entity_with_id(id));
        assert_eq!(world.entities.load().len(), 1);
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn queued_entity_chunks_follow_their_owner_through_a_merge_and_split() {
        let folder = tempfile::tempdir().unwrap();
        let basic = BasicConfiguration {
            default_level_name: folder.path().join("world").to_string_lossy().into_owned(),
            allow_chat_reports: false,
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = WorldPreset::Flat;
        let server = Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await
        .unwrap();
        let world = server.worlds.load()[0].clone();
        let west: Vec<_> = (10..16).map(|x| Vector2::new(x, 0)).collect();
        let bridge = Vector2::new(16, 0);
        let east = Vector2::new(17, 0);
        let watched: Vec<_> = west.iter().copied().chain([east]).collect();
        for &pos in &watched {
            world.level.spawn_entity_generation(pos);
        }
        world.level.mark_chunks_as_newly_watched(&watched);
        let cached = |pos| world.level.get_entity_chunk_sync(&pos).unwrap();
        let live = |pos| cached(pos).live.load(Relaxed);
        let stand = ArmorStandEntity::new(Entity::new(
            world.clone(),
            Vector3::new(280.5, 64.0, 8.5),
            &EntityType::ARMOR_STAND,
        ));
        let uuid = stand.get_entity().entity_uuid;
        let mut record = NbtCompound::new();
        stand.write_nbt(&mut record);
        cached(east).data.lock().unwrap().push(record);

        let mut regions = TickRegions::default();
        let mut publish = |active: &FxHashSet<_>| {
            regions.active_chunks_changed();
            regions.schedule_ticks(active, Vec::new(), false);
            let layout = regions.layout().clone();
            world.publish_region_layout(&layout, false);
            layout
        };
        let tick = |layout: &RegionLayout, pos| {
            let owner = layout.owner(pos).unwrap();
            world.advance_region_time(
                owner,
                layout.chunks(owner).unwrap(),
                TickDeadline {
                    at: Instant::now(),
                    period: Duration::from_millis(50),
                },
            );
        };
        let mut active = FxHashSet::from_iter(west.iter().copied());
        let initial = publish(&active);
        // East has a pending disk result before it has an active owner.
        world.queue_entity_chunk_changes(std::iter::once(west[0]).chain(watched));
        let advanced_with_locked_chunk = {
            let blocked = cached(west[0]);
            let _records = blocked.data.lock().unwrap();
            tick(&initial, west[0]);
            !live(west[0]) && west[1..4].iter().copied().all(live)
        };
        assert!(advanced_with_locked_chunk);
        assert!(!live(west[4]) && !live(west[5]) && !live(east));

        active.extend([bridge, east]);
        let merged = publish(&active);
        let saving = world.entity_chunk_changes.snapshot.try_write().unwrap();
        tick(&merged, east);
        drop(saving);
        active.remove(&bridge);
        let split = publish(&active);
        assert_ne!(split.owner(west[0]), split.owner(east));
        tick(&merged, east);
        assert!(!live(east));
        tick(&split, east);
        assert!(live(east));
        assert!(world.get_entity_by_uuid(uuid).is_some());
        assert!(!live(west[0]) && !live(west[4]));
        tick(&split, west[0]);
        assert!(west.iter().copied().all(live));

        world.queue_entity_chunk_changes([west[0]]);
        world.apply_entity_chunk_changes();
        world.flush_regional_entity_updates();
        assert!(!split.entity_chunk_work_at(west[0]).unwrap().has_work());
        assert_eq!(world.entities.load().len(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn regional_mob_preparation_reuses_matching_actors_with_the_latest_nbt() {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let pos = Vector2::new(10, 0);
        world.level.spawn_entity_generation(pos);
        let saved = world.level.get_entity_chunk_sync(&pos).unwrap();
        let record = |kind, x| {
            let uuid = Uuid::new_v4();
            let actor = from_type(kind, Vector3::new(x, 64.0, 8.5), &world, uuid);
            let mut record = NbtCompound::new();
            actor.write_nbt(&mut record);
            (uuid, record)
        };
        let (cow, cow_record) = record(&EntityType::COW, 160.5);
        let (sheep, sheep_record) = record(&EntityType::SHEEP, 162.5);
        saved
            .data
            .lock()
            .unwrap()
            .extend([cow_record, sheep_record]);
        world.level.mark_chunks_as_newly_watched(&[pos]);
        world.queue_entity_chunk_changes([pos]);

        let snapshot = world.entity_chunk_changes.snapshot.try_read().unwrap();
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let owns = |chunk| chunk == pos;
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &|_| false));
        assert!(world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        let (cow_id, sheep_id) = {
            let pending = world.entity_chunk_changes.pending.lock().unwrap();
            let prepared = &pending[&pos].as_ref().unwrap().actors;
            (
                prepared[&cow].get_entity().entity_id,
                prepared[&sheep].get_entity().entity_id,
            )
        };
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(cow).is_none());
        assert!(!saved.live.load(Relaxed));
        assert!(!world.entity_tracker.has_entity_with_id(cow_id));

        saved.data.lock().unwrap()[0].put_float("Health", 6.0);
        saved.data.lock().unwrap()[1].put_list("Pos", vec![163.5.into(), 64.0.into(), 8.5.into()]);
        drop(snapshot);
        world.apply_entity_chunk_changes();

        let cow = world.get_entity_by_uuid(cow).unwrap();
        assert_eq!(cow.get_entity().entity_id, cow_id);
        assert_eq!(cow.get_living_entity().unwrap().health.load(), 6.0);
        assert!(world.entity_tracker.has_entity_with_id(cow_id));
        let sheep = world.get_entity_by_uuid(sheep).unwrap();
        assert_ne!(sheep.get_entity().entity_id, sheep_id);
        assert_eq!(
            sheep.get_entity().pos.load(),
            Vector3::new(163.5, 64.0, 8.5)
        );
        assert!(saved.live.load(Relaxed));
        assert!(saved.data.lock().unwrap().is_empty());
        assert_eq!(world.entities.load().len(), 2);
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn the_region_restores_a_persistent_mob_and_its_effect_clock_once() {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let position = Vector3::new(160.5, 64.0, 8.5);
        let pos = BlockPos::floored_v(position).chunk_position();
        world.level.spawn_entity_generation(pos);
        world.level.mark_chunks_as_newly_watched(&[pos]);
        let chunk = world.level.get_entity_chunk_sync(&pos).unwrap();
        let uuid = Uuid::new_v4();
        let cow = from_type(&EntityType::COW, position, &world, uuid);
        let regeneration = &StatusEffect::REGENERATION;
        cow.get_living_entity().unwrap().add_effect(Effect {
            effect_type: regeneration,
            duration: 50,
            amplifier: 0,
            ambient: false,
            show_particles: false,
            show_icon: false,
            blend: false,
        });
        let mut record = NbtCompound::new();
        cow.write_nbt(&mut record);
        record.put_bool("PersistenceRequired", true);
        record.put_bool("AgeLocked", true);
        record.put_int("Age", -600);
        record.put_float("Health", 6.0);
        chunk.data.lock().unwrap().push(record);
        world.queue_entity_chunk_changes([pos]);

        let snapshot = world.entity_chunk_changes.snapshot.try_read().unwrap();
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let owns = |chunk| chunk == pos;
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        assert!(world.entity_chunk_changes.pending.lock().unwrap()[&pos].is_none());
        world.level.loaded_chunks.insert(
            pos,
            sculith_world::chunk::ChunkData::empty_sync(pos.x, pos.y),
        );
        assert!(!world.try_process_regional_chunk(pos, 0, deadline, false, &|_| false));
        assert!(world.get_entity_by_uuid(uuid).is_none());
        assert!(!chunk.live.load(Relaxed));
        assert_eq!(chunk.data.lock().unwrap().len(), 1);
        assert!(world.try_process_regional_chunk(pos, 0, deadline, false, &owns));
        assert!(chunk.live.load(Relaxed));
        assert!(chunk.data.lock().unwrap().is_empty());
        assert!(
            world
                .entity_chunk_changes
                .pending
                .lock()
                .unwrap()
                .is_empty()
        );

        let restored = world.get_entity_by_uuid(uuid).unwrap();
        let mob = restored.get_mob().unwrap();
        let age = mob.as_ageable().unwrap();
        let id = restored.get_entity().entity_id;
        assert_eq!(restored.get_entity().pos.load(), position);
        assert!(age.is_baby() && age.is_age_locked());
        assert_eq!(age.get_age(), -600);
        let living = &mob.get_mob_entity().living_entity;
        let state = || {
            (
                living.health.load(),
                living.get_effect(regeneration).unwrap().duration,
            )
        };
        assert!(world.regional_actors.read().unwrap().contains(id));
        assert_eq!(state(), (6.0, 50));
        assert!(!world.entity_tracker.has_entity_with_id(id));
        living.advance_regional_effects(
            deadline,
            || true,
            |_, _| panic!("step on restore deadline"),
        );
        assert_eq!(state(), (6.0, 50));
        let next = TickDeadline {
            at: deadline.at + deadline.period,
            ..deadline
        };
        living.advance_regional_effects(
            next,
            || true,
            |_, _| Some(RegionalActorDelivery::DELIVERED),
        );
        living.advance_regional_effects(next, || true, |_, _| panic!("duplicate step"));
        assert_eq!(state(), (7.0, 49));
        drop(snapshot);

        world.apply_entity_chunk_changes();
        world.flush_regional_entity_updates();
        assert!(world.entity_tracker.has_entity_with_id(id));
        assert_eq!(world.entities.load().len(), 1);
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn a_regional_restore_starts_drop_steps_on_the_next_deadline() {
        use crate::entity::experience_orb::ExperienceOrbEntity;

        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let pos = Vector2::new(10, 0);
        world.level.loaded_chunks.insert(
            pos,
            sculith_world::chunk::ChunkData::empty_sync(pos.x, pos.y),
        );
        world.level.spawn_entity_generation(pos);
        let saved = world.level.get_entity_chunk_sync(&pos).unwrap();
        let item = ItemEntity::new(
            Entity::new(
                world.clone(),
                Vector3::new(160.5, 64.0, 8.5),
                &EntityType::ITEM,
            ),
            ItemStack::new(1, &Item::STONE),
        );
        let mut record = NbtCompound::new();
        item.write_nbt(&mut record);
        let orb_position = Vector3::new(168.5, 64.0, 8.5);
        let orb = ExperienceOrbEntity::new(
            Entity::new(world.clone(), orb_position, &EntityType::EXPERIENCE_ORB),
            17,
        );
        let mut orb_record = NbtCompound::new();
        orb.write_nbt(&mut orb_record);
        orb_record.put_short("Age", 5_999);
        saved.data.lock().unwrap().extend([record, orb_record]);
        world.level.mark_chunks_as_newly_watched(&[pos]);
        world.queue_entity_chunk_changes([pos]);

        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let snapshot = world.entity_chunk_changes.snapshot.try_write().unwrap();
        let owner = 5;
        let owns = |chunk| chunk == pos;
        assert!(world.try_process_regional_chunk(pos, owner, deadline, true, &owns));
        drop(snapshot);

        let restored = world
            .get_entity_by_uuid(item.get_entity().entity_uuid)
            .unwrap();
        let restored = (restored.as_ref() as &dyn std::any::Any)
            .downcast_ref::<ItemEntity>()
            .unwrap();
        let id = restored.get_entity().entity_id;
        assert!(world.regional_actors.read().unwrap().contains(id));
        assert!(!world.entity_tracker.has_entity_with_id(id));
        let next = TickDeadline {
            at: deadline.at + deadline.period,
            ..deadline
        };
        assert!(matches!(
            restored.advance_regional_timers(owner, deadline, || true),
            RegionalItemStep::Skipped
        ));
        assert!(matches!(
            restored.advance_regional_timers(owner, next, || true),
            RegionalItemStep::Advanced
        ));
        let restored_orb = world
            .get_entity_by_uuid(orb.get_entity().entity_uuid)
            .unwrap();
        let restored_orb = restored_orb
            .cast_any()
            .downcast_ref::<ExperienceOrbEntity>()
            .unwrap();
        let orb_id = restored_orb.get_entity().entity_id;
        assert!(world.regional_actors.read().unwrap().contains(orb_id));
        assert!(!world.entity_tracker.has_entity_with_id(orb_id));
        let mut moved = 0;
        let mut publish = || moved += 1;
        restored_orb.try_regional_orb_tick(&world, pos, owner, deadline, &owns, &mut publish);
        assert_eq!(restored_orb.get_entity().pos.load(), orb_position);
        restored_orb.try_regional_orb_tick(&world, pos, owner, next, &owns, &mut publish);
        restored_orb.try_regional_orb_tick(&world, pos, owner, next, &owns, &mut publish);
        assert_eq!(moved, 1);
        assert_eq!(
            restored_orb.get_entity().pos.load(),
            orb_position.add_raw(0.0, -0.03, 0.0)
        );
        let mut record = NbtCompound::new();
        restored_orb.write_nbt(&mut record);
        assert_eq!(record.get_short("Age"), Some(6_000));
        assert_eq!(record.get_short("Value"), Some(17));
        world.level.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reactivated_shot_keeps_its_course_without_relaunching_drops()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::projectile::dragon_fireball::DragonFireballEntity;
        use crate::net::bedrock::mixed_content_session;

        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [_, java], client) = mixed_content_session(&dir, "all").await;
        let pos = Vector2::new(10, 0);
        world.level.loaded_chunks.insert(
            pos,
            sculith_world::chunk::ChunkData::empty_sync(pos.x, pos.y),
        );
        world.level.get_entity_chunk(pos).await?;
        let activate = || {
            world.level.mark_chunks_as_newly_watched(&[pos]);
            world.queue_entity_chunk_changes([pos]);
            world.apply_entity_chunk_changes();
        };
        activate();

        let start = Vector3::new(168.5, 90.0, 8.5);
        let owner = Entity::new(world.clone(), start, &EntityType::ENDER_DRAGON);
        let shot = Arc::new(DragonFireballEntity::new_shot(
            Entity::new(world.clone(), start, &EntityType::DRAGON_FIREBALL),
            &owner,
            Vector3::new(3.0, -1.0, 0.0),
        ));
        let item_pos = start.add_raw(0.0, -5.0, 0.0);
        let item = Arc::new(ItemEntity::new(
            Entity::new(world.clone(), item_pos, &EntityType::ITEM),
            ItemStack::new(1, &Item::STONE),
        ));
        assert!(world.spawn_entity(shot.clone()));
        assert!(world.spawn_entity(item.clone()));
        shot.tick(shot.as_ref(), &server);
        let flight = shot.get_entity().velocity.load();
        let saved = shot.get_entity().pos.load();
        assert!(saved.x > start.x && saved.y < start.y);
        assert!(item.get_entity().velocity.load().y > 0.0);

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([pos]));
        world.apply_entity_chunk_changes();
        assert!(shot.get_entity().is_removed());
        assert!(item.get_entity().is_removed());
        world.level.get_entity_chunk(pos).await?;
        activate();
        let restored = world
            .get_entity_by_uuid(shot.get_entity().entity_uuid)
            .ok_or("shot")?;
        let ground = world
            .get_entity_by_uuid(item.get_entity().entity_uuid)
            .ok_or("item")?;
        assert_eq!(ground.get_entity().velocity.load(), Vector3::default());
        let shooter = restored.get_projectile_owner().ok_or("owner")?;
        assert!(shooter.matches(&owner));
        assert_eq!(restored.get_entity().velocity.load(), flight);
        assert_eq!(restored.get_entity().pos.load(), saved);
        restored.tick(restored.as_ref(), &server);
        let next = restored.get_entity().pos.load();
        assert!(next.x > saved.x && next.y < saved.y);

        world.players.store(Arc::default());
        java.client.java().ok_or("Java session")?.close();
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_crossing_actor_retires_only_at_the_new_chunk() -> std::io::Result<()> {
        let folder = tempfile::tempdir().unwrap();
        let world = world(&folder);
        let source = Vector2::new(0, 0);
        let destination = Vector2::new(10, 0);
        for pos in [source, destination] {
            world.level.spawn_entity_generation(pos);
        }
        world
            .level
            .mark_chunks_as_newly_watched(&[source, destination]);
        world.queue_entity_chunk_changes([source, destination]);
        world.apply_entity_chunk_changes();

        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(8.5, 64.0, 8.5),
            &EntityType::COW,
        ));
        let uuid = cow.get_entity().entity_uuid;
        world.add_entity_silent(cow.clone());

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([source]));
        let retirement_pending = {
            let _handoff = world.regional_actors.read().unwrap();
            world.apply_entity_chunk_changes();
            assert!(world.get_entity_by_uuid(uuid).is_some());
            let pending = world.entity_chunk_changes.pending.lock().unwrap();
            pending.contains_key(&source)
        };
        assert!(retirement_pending);
        cow.get_entity().set_pos(Vector3::new(160.5, 64.0, 8.5));
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(uuid).is_some());
        assert!(world.level.get_entity_chunk_sync(&source).is_none());

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([destination]));
        world.level.mark_chunks_as_newly_watched(&[destination]);
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(uuid).is_some());

        world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([destination]));
        world.apply_entity_chunk_changes();
        assert!(world.get_entity_by_uuid(uuid).is_none());
        assert!(world.level.get_entity_chunk_sync(&destination).is_none());

        assert!(
            world
                .level
                .get_entity_chunk(source)
                .await?
                .data
                .lock()
                .unwrap()
                .is_empty()
        );
        let loaded = world.level.get_entity_chunk(destination).await?;
        let (count, position) = {
            let saved = loaded.data.lock().unwrap();
            (saved.len(), saved.first().and_then(Entity::saved_position))
        };
        assert_eq!(count, 1);
        assert_eq!(position, Some(Vector3::new(160.5, 64.0, 8.5)));
        cow.get_entity().set_pos(Vector3::new(8.5, 64.0, 8.5));
        assert_eq!(cow.get_entity().chunk_pos.load(), destination);
        world.level.mark_chunks_as_newly_watched(&[destination]);
        world.queue_entity_chunk_changes([destination, destination]);
        world.apply_entity_chunk_changes();
        let restored = world.get_entity_by_uuid(uuid).unwrap();
        assert_eq!(restored.get_entity().chunk_pos.load(), destination);
        assert_eq!(world.entities.load().len(), 1);
        world.level.shutdown().await;
        Ok(())
    }
}

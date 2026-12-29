use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use rustc_hash::FxHashMap;
use sculith_data::block_properties::{RespawnAnchorLikeProperties, WhiteBedLikeProperties};
use sculith_data::dimension::Dimension;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockStateId, tag};
use sculith_inventory::Clearable;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::{
    CGameEvent, CPlayerSpawnPosition, CRespawn, GameEvent, PlayerSpawnData,
};
use sculith_util::host_static::HostStatic;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::{chunk_system::ChunkLoading, level::Level, world::BlockFlags};
use tokio::task::JoinHandle;

use crate::entity::EntityBase;
use crate::net::bedrock::rejoin_respawn::RejoinRespawn;
use crate::plugin::player::{
    player_change_world::PlayerChangeWorldEvent, player_respawn::PlayerRespawnEvent,
    player_spawn_location::PlayerSpawnLocationEvent,
};
use crate::server::Server;
use crate::world::World;

use super::world_transfer::{
    ArrivalPhase, PendingWorldChange, WorldPosition, can_wait_for_world_change,
};
use super::{CalculatedRespawnPoint, GameMode, Player, RespawnPoint};

pub struct RespawnPitch {
    inventory: Weak<PlayerInventory>,
    point: RespawnPoint,
    pitch: f32,
}

type RespawnPitches = FxHashMap<(usize, i32), RespawnPitch>;

// Existing Rust plugins can read and write the public respawn point directly.
// Keep pitch outside its layout and use it only with the matching point.
pub static RESPAWN_PITCHES: HostStatic<LazyLock<Mutex<RespawnPitches>>> =
    HostStatic::new(LazyLock::new(Mutex::default));

pub fn bedrock_dimension_id(dimension: &Dimension) -> i32 {
    match dimension.minecraft_name {
        "minecraft:the_nether" => 1,
        "minecraft:the_end" => 2,
        _ => 0,
    }
}

pub(super) struct RespawnAnchor {
    position: BlockPos,
    charged: BlockStateId,
    spent: BlockStateId,
}

impl RespawnAnchor {
    pub(super) fn consume(&self, world: &World) -> bool {
        world
            .write_block_state_if(&self.position, self.spent, |_, current| {
                current == self.charged
            })
            .is_some()
    }

    pub(super) fn notify(self, world: &Arc<World>) {
        world.on_block_state_set(
            &self.position,
            self.charged,
            self.spent,
            BlockFlags::NOTIFY_ALL,
        );
    }
}

struct SavedRespawn {
    point: RespawnPoint,
    location: WorldPosition,
}

struct RespawnChunkTickets {
    level: Arc<Level>,
    positions: Vec<Vector2<i32>>,
}

impl RespawnChunkTickets {
    fn new(level: Arc<Level>, point: BlockPos) -> Self {
        let min_x = point.0.x.saturating_sub(2) >> 4;
        let max_x = point.0.x.saturating_add(2) >> 4;
        let min_z = point.0.z.saturating_sub(2) >> 4;
        let max_z = point.0.z.saturating_add(2) >> 4;
        let positions: Vec<_> = (min_x..=max_x)
            .flat_map(|x| (min_z..=max_z).map(move |z| Vector2::new(x, z)))
            .collect();
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &position in &positions {
            loading.add_ticket(position, ChunkLoading::FULL_CHUNK_LEVEL);
        }
        loading.send_change();
        drop(loading);
        Self { level, positions }
    }
}

impl Drop for RespawnChunkTickets {
    fn drop(&mut self) {
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for &position in &self.positions {
            loading.remove_ticket(position, ChunkLoading::FULL_CHUNK_LEVEL);
        }
        loading.send_change();
    }
}

impl SavedRespawn {
    fn owner(source: &Arc<World>, point: &RespawnPoint) -> Option<Arc<World>> {
        if let Some(root) = &point.world_root {
            source
                .server
                .upgrade()?
                .find_world_by_storage_key(root, &point.dimension)
        } else if source.dimension == point.dimension {
            Some(source.clone())
        } else {
            source
                .server
                .upgrade()?
                .find_sibling_dimension(source, &point.dimension)
        }
    }

    async fn load(
        world: &Arc<World>,
        point: RespawnPoint,
        pitch: f32,
    ) -> std::io::Result<Option<(Self, RespawnChunkTickets)>> {
        let chunks = RespawnChunkTickets::new(world.level.clone(), point.position);
        for &position in &chunks.positions {
            tokio::select! {
                biased;
                () = world.level.cancel_token.cancelled() => {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                result = world.level.get_or_fetch_chunk(position, |_| ()) => result?,
            }
        }

        let Some((position, _)) = Self::resolve(world, &point) else {
            tracing::trace!(
                target: "sculith::respawn",
                world = %world.uuid,
                point = ?point.position,
                "Saved respawn failed preparation validation"
            );
            return Ok(None);
        };
        let location = WorldPosition {
            world: world.clone(),
            position,
            yaw: point.yaw,
            pitch,
        };
        Ok(Some((Self { point, location }, chunks)))
    }

    fn resolve(
        world: &Arc<World>,
        point: &RespawnPoint,
    ) -> Option<(Vector3<f64>, Option<RespawnAnchor>)> {
        let pos = &point.position;
        let state = world.get_block_state_if_loaded(pos)?;
        if point.force {
            let above = world.get_block_state_if_loaded(&pos.up())?;
            return ((state.is_air() || !state.is_solid())
                && (above.is_air() || !above.is_solid()))
            .then(|| (pos.to_f64() + Vector3::new(0.0, 0.1, 0.0), None));
        }
        let block = Block::from_state_id(state.id);
        if block.has_tag(&tag::Block::MINECRAFT_BEDS) {
            let properties = WhiteBedLikeProperties::from_state_id(state.id);
            return Player::find_bed_spawn_position(world, pos, properties.facing)
                .map(|position| (position, None));
        }
        if block != &Block::RESPAWN_ANCHOR {
            return None;
        }
        let mut properties = RespawnAnchorLikeProperties::from_state_id(state.id);
        if properties.charges == 0 {
            return None;
        }
        let position = Player::find_anchor_spawn_position(world, pos)?;
        properties.charges -= 1;
        Some((
            position,
            Some(RespawnAnchor {
                position: *pos,
                charged: state.id,
                spent: properties.to_state_id(block),
            }),
        ))
    }
}

pub(super) struct RespawnCommit {
    request: RespawnRequest,
    saved: Option<SavedRespawn>,
    invalid: Option<RespawnPoint>,
}

impl RespawnCommit {
    pub(super) fn check(
        &self,
        player: &Player,
        destination: &Arc<World>,
    ) -> Result<Option<RespawnAnchor>, ()> {
        if !self.request.applies_to(player) {
            return Err(());
        }
        let Some(saved) = &self.saved else {
            return Ok(None);
        };
        let current = player
            .respawn_point
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A pitch-only edit affects the next respawn without invalidating this location.
        if current.as_ref() != Some(&saved.point)
            || !Arc::ptr_eq(destination, &saved.location.world)
        {
            return Err(());
        }
        let Some((position, anchor)) = SavedRespawn::resolve(destination, &saved.point) else {
            tracing::trace!(
                target: "sculith::respawn",
                world = %destination.uuid,
                point = ?saved.point.position,
                "Saved respawn failed commit validation"
            );
            return Err(());
        };
        if position != saved.location.position {
            return Err(());
        }
        Ok(anchor)
    }

    pub(super) fn clear_invalid_spawn(&self, player: &Player) {
        if let Some(point) = &self.invalid
            && !point.force
        {
            let mut current = player
                .respawn_point
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if current.as_ref() == Some(point) {
                *current = None;
                player.forget_respawn_pitch();
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RespawnRequest {
    Death,
    BedrockRejoin,
    Manual { alive: bool },
}

impl RespawnRequest {
    fn applies_to(self, player: &Player) -> bool {
        matches!(self, Self::Manual { .. }) || player.living_entity.is_dead_or_dying()
    }

    const fn keeps_data(self) -> bool {
        matches!(self, Self::Manual { alive: true })
    }
}

async fn world_spawn(world: &Arc<World>) -> Option<WorldPosition> {
    let (x, y, z, yaw, pitch) = {
        let info = world.level_info.load();
        (
            info.spawn_x,
            info.spawn_y,
            info.spawn_z,
            info.spawn_yaw,
            info.spawn_pitch,
        )
    };
    world
        .level
        .get_or_fetch_chunk(Vector2::new(x >> 4, z >> 4), |_| ())
        .await
        .ok()?;
    let top = world.get_top_block(Vector2::new(x, z));
    let y = if top > world.dimension.min_y {
        top + 1
    } else {
        y
    };
    Some(WorldPosition {
        world: world.clone(),
        position: Vector3::new(f64::from(x) + 0.5, f64::from(y), f64::from(z) + 0.5),
        yaw,
        pitch,
    })
}

impl Player {
    pub(crate) const fn clamp_respawn_pitch(pitch: f32) -> f32 {
        if pitch.is_finite() {
            pitch.clamp(-90.0, 90.0)
        } else {
            0.0
        }
    }

    fn respawn_pitch_key(&self) -> (usize, i32) {
        (Arc::as_ptr(&self.inventory).addr(), self.entity_id())
    }

    pub(crate) fn forget_respawn_pitch(&self) {
        RESPAWN_PITCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.respawn_pitch_key());
    }

    pub(super) fn store_saved_respawn(&self, point: RespawnPoint, pitch: f32) {
        let mut saved = self
            .respawn_point
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut pitches = RESPAWN_PITCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = self.respawn_pitch_key();
        if pitch == 0.0 {
            pitches.remove(&key);
        } else {
            // Reclaim entries from players dropped before they reached final save.
            pitches.retain(|_, entry| entry.inventory.strong_count() != 0);
            pitches.insert(
                key,
                RespawnPitch {
                    inventory: Arc::downgrade(&self.inventory),
                    point: point.clone(),
                    pitch,
                },
            );
        }
        *saved = Some(point);
    }

    pub(super) fn saved_respawn(&self) -> Option<(RespawnPoint, f32)> {
        let saved = self
            .respawn_point
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut pitches = RESPAWN_PITCHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = self.respawn_pitch_key();
        let pitch = match pitches.get(&key) {
            Some(entry) if saved.as_ref() == Some(&entry.point) => entry.pitch,
            _ => {
                pitches.remove(&key);
                0.0
            }
        };
        saved.clone().map(|point| (point, pitch))
    }

    async fn load_saved_respawn(
        &self,
        source: &Arc<World>,
    ) -> (
        Option<(SavedRespawn, RespawnChunkTickets)>,
        Option<RespawnPoint>,
    ) {
        let stored = self.saved_respawn();
        let owner = stored
            .as_ref()
            .and_then(|(point, _)| SavedRespawn::owner(source, point));
        let saved = match (stored.as_ref(), owner.as_ref()) {
            (Some((point, pitch)), Some(owner)) => {
                // An unavailable column does not invalidate a saved bed or anchor.
                let Ok(saved) = SavedRespawn::load(owner, point.clone(), *pitch).await else {
                    return (None, None);
                };
                saved
            }
            (Some((point, _)), None) => {
                tracing::trace!(
                    target: "sculith::respawn",
                    world = %source.uuid,
                    point = ?point.position,
                    "Saved respawn world is unavailable"
                );
                None
            }
            _ => None,
        };
        let invalid = stored.map(|(point, _)| point).filter(|point| {
            saved.is_none()
                && (point.world_root.is_none()
                    || owner.as_ref().is_some_and(|world| world.is_open()))
        });
        (saved, invalid)
    }

    /// Calculates the saved spawn without consuming an anchor charge.
    pub async fn calculate_respawn_point(&self) -> Option<CalculatedRespawnPoint> {
        let (saved, _chunks) = self.load_saved_respawn(&self.world()).await.0?;
        Some(CalculatedRespawnPoint {
            position: saved.location.position,
            yaw: saved.location.yaw,
            pitch: saved.location.pitch,
            dimension: saved.location.world.dimension.clone(),
        })
    }

    pub(crate) fn request_client_respawn(self: &Arc<Self>) {
        self.start_respawn(&self.world(), RespawnRequest::Death, None);
    }

    pub(crate) fn request_bedrock_rejoin_respawn(self: &Arc<Self>, rejoin: RejoinRespawn) {
        self.start_respawn(&self.world(), RespawnRequest::BedrockRejoin, Some(rejoin));
    }

    /// Schedules a respawn. Blocking tick hooks can return before the state is applied.
    pub fn request_respawn(self: &Arc<Self>) {
        self.start_respawn(&self.world(), RespawnRequest::Manual { alive: false }, None);
    }

    pub async fn respawn(self: &Arc<Self>) {
        self.respawn_in(&self.world(), false).await;
    }

    pub(crate) async fn respawn_in(self: &Arc<Self>, source: &Arc<World>, alive: bool) {
        let wait = source
            .server
            .upgrade()
            .as_deref()
            .is_some_and(can_wait_for_world_change);
        if let Some(task) = self.start_respawn(source, RespawnRequest::Manual { alive }, None)
            && wait
        {
            let _ = task.await;
        }
    }

    fn start_respawn(
        self: &Arc<Self>,
        source: &Arc<World>,
        request: RespawnRequest,
        rejoin: Option<RejoinRespawn>,
    ) -> Option<JoinHandle<()>> {
        let server = source.server.upgrade().filter(|_| request.applies_to(self));
        let Some((server, change)) = server.and_then(|server| {
            self.reserve_world_change(source)
                .map(|change| (server, change))
        }) else {
            if let Some(rejoin) = rejoin {
                rejoin.finish(false);
            }
            return None;
        };
        let player = self.clone();
        self.spawn_task(async move {
            let prepared = player.run_respawn(&server, &change, request).await;
            // Release the world change before resuming an early manual request.
            drop(change);
            if let Some(rejoin) = rejoin {
                rejoin.finish(prepared);
            }
        })
    }

    async fn respawn_destination(
        self: &Arc<Self>,
        server: &Arc<Server>,
        source: &Arc<World>,
        saved: &mut Option<SavedRespawn>,
    ) -> Option<WorldPosition> {
        let mut destination = if let Some(point) = saved.as_ref() {
            point.location.clone()
        } else {
            let default_world = server
                .find_sibling_dimension(source, &Dimension::OVERWORLD)
                .unwrap_or_else(|| source.clone());
            world_spawn(&default_world).await?
        };

        let mut spawn_event = PlayerSpawnLocationEvent::new(self.clone(), destination.position);
        server.plugin_manager.fire(server, &mut spawn_event).await;
        destination.position = spawn_event.spawn_pos;
        if !Arc::ptr_eq(source, &destination.world) {
            let mut event = PlayerChangeWorldEvent {
                player: self.clone(),
                previous_world: source.clone(),
                new_world: destination.world.clone(),
                position: destination.position,
                yaw: destination.yaw,
                pitch: destination.pitch,
                cancelled: false,
            };
            server.plugin_manager.fire(server, &mut event).await;
            if event.cancelled {
                destination = world_spawn(source).await?;
                *saved = None;
            } else {
                if !Arc::ptr_eq(&destination.world, &event.new_world) {
                    *saved = None;
                }
                destination = WorldPosition {
                    world: event.new_world,
                    position: event.position,
                    yaw: event.yaw,
                    pitch: event.pitch,
                };
            }
        }
        if !self
            .teleport_destination_allowed(server, destination.position)
            .await
        {
            destination = world_spawn(source).await?;
            *saved = None;
        }
        Some(destination)
    }

    async fn run_respawn(
        self: &Arc<Self>,
        server: &Arc<Server>,
        change: &PendingWorldChange,
        request: RespawnRequest,
    ) -> bool {
        let source = &change.source;
        let keep_inventory = source.level_info.load().game_rules.keep_inventory;
        let (prepared, invalid) = self.load_saved_respawn(source).await;
        // The queued transfer layout is shared with native plugins. Keep the tickets
        // in this task through arrival.
        let (mut saved, _arrival_chunks) = prepared.unzip();
        let Some(mut destination) = self.respawn_destination(server, source, &mut saved).await
        else {
            return false;
        };

        let mut notify_invalid = invalid.is_some();
        let respawn = RespawnCommit {
            request,
            saved,
            invalid,
        };
        if !self
            .apply_world_change(server, change, &destination, Some(respawn))
            .await
        {
            if self.client.closed() || server.stop_token.is_cancelled() || !request.applies_to(self)
            {
                return false;
            }
            tracing::trace!(
                target: "sculith::respawn",
                source = %source.uuid,
                destination = %destination.world.uuid,
                "Using source spawn after rejected respawn transfer"
            );
            let Some(spawn) = world_spawn(source).await else {
                return false;
            };
            destination = spawn;
            let fallback = RespawnCommit {
                request,
                saved: None,
                invalid: None,
            };
            if !self
                .apply_world_change(server, change, &destination, Some(fallback))
                .await
            {
                return false;
            }
            notify_invalid = true;
        }

        self.finish_respawn(
            server,
            source,
            &destination,
            request,
            keep_inventory,
            notify_invalid,
        )
        .await
    }

    async fn send_java_respawn(&self, world: &World, keep_attributes: bool) {
        if self.client.java().is_none() {
            return;
        }
        let last_death = self
            .last_death_location
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.send_client_packet(&CRespawn::new(
            PlayerSpawnData::new(
                world.dimension.clone(),
                sculith_world::biome::hash_seed(world.level.seed.0),
                self.gamemode.load() as u8,
                self.gamemode.load() as i8,
                false,
                world.is_flat(),
                last_death,
                VarInt(self.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                world.sea_level.into(),
            ),
            u8::from(keep_attributes),
        ))
        .await;
    }

    async fn finish_respawn(
        self: &Arc<Self>,
        server: &Arc<Server>,
        source: &Arc<World>,
        destination: &WorldPosition,
        request: RespawnRequest,
        keep_inventory: bool,
        notify_invalid: bool,
    ) -> bool {
        let world = &destination.world;
        let position = destination.position;
        let yaw = destination.yaw;
        let pitch = destination.pitch;
        let mut event = PlayerRespawnEvent::new(
            self.clone(),
            source.clone(),
            world.clone(),
            position,
            yaw,
            pitch,
            request.keeps_data(),
        );
        server.plugin_manager.fire(server, &mut event).await;
        if self.client.closed() {
            return false;
        }

        if notify_invalid {
            self.send_client_packet(&CGameEvent::new(GameEvent::NoRespawnBlockAvailable, 0.0))
                .await;
        }
        self.send_java_respawn(world, request.keeps_data()).await;
        if !Arc::ptr_eq(source, world) {
            self.send_bedrock_dimension_change(source, world, position, true)
                .await;
        }
        let spawn = BlockPos(Vector3::new(
            position.x.round() as i32,
            position.y.round() as i32,
            position.z.round() as i32,
        ));
        self.send_packet_now_editioned(
            &CPlayerSpawnPosition::new(
                spawn,
                yaw,
                pitch,
                world.dimension.minecraft_name.to_string(),
            ),
            &sculith_protocol::bedrock::client::CSetSpawnPosition {
                spawn_position_type:
                    sculith_protocol::bedrock::client::SpawnPositionType::WorldRespawn,
                block_position: spawn,
                dimension_type: bedrock_dimension_id(&world.dimension).into(),
                spawn_block_pos: spawn,
            },
        )
        .await;

        if !server
            .run_player_arrival(
                world,
                self,
                ArrivalPhase::PrepareRespawn {
                    same_world: Arc::ptr_eq(source, world),
                    keep_inventory,
                },
            )
            .await
        {
            return false;
        }
        if matches!(request, RespawnRequest::BedrockRejoin)
            && let Some(client) = self.client.bedrock()
        {
            let ready = self.bedrock_respawn_packet(
                sculith_protocol::bedrock::server::RespawnState::ReadyToSpawn,
            );
            client.send_packet(&ready).await;
        }
        world.send_center_chunk(self).await;
        server
            .run_player_arrival(
                world,
                self,
                ArrivalPhase::FinishRespawn {
                    death: matches!(
                        request,
                        RespawnRequest::Death | RespawnRequest::BedrockRejoin
                    ),
                },
            )
            .await;
        true
    }

    pub(super) fn prepare_respawn_in_world(
        self: &Arc<Self>,
        world: &World,
        same_world: bool,
        keep_inventory: bool,
    ) {
        self.living_entity.reset_state();
        self.restart_hunger();
        self.send_permission_lvl_update();
        if !keep_inventory {
            self.set_experience(0, 0.0, 0);
            self.inventory.clear();
        }

        if same_world {
            world
                .entity_tracker
                .respawn_entity(&(self.clone() as Arc<dyn EntityBase>), world);
        } else {
            world.add_arriving_player(self);
            world.entity_tracker.repair_respawned_player(self, world);
        }
    }

    pub(super) fn complete_respawn_in_world(self: &Arc<Self>, server: &Server, death: bool) {
        if death && self.client.java().is_some() {
            if server.basic_config.hardcore {
                self.set_gamemode(GameMode::Spectator);
            }
            self.current_screen_handler
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sync_state();
            self.abilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_for_gamemode(self.gamemode.load());
            self.send_abilities_update();
        }
        crate::entity::attributes::send_attribute_updates_for_living(
            &self.living_entity,
            vec![
                sculith_data::attributes::Attributes::ATTACK_SPEED,
                sculith_data::attributes::Attributes::ATTACK_DAMAGE,
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{io, time::Duration};

    use sculith_world::{
        CURRENT_MC_DATA_VERSION, world_info::data_files::write_world_gen_settings,
    };

    use crate::net::bedrock::play_input_session;

    use super::*;

    async fn wait_for_unload(level: &Level, pos: Vector2<i32>) -> io::Result<()> {
        level.should_unload.store(true, Ordering::Relaxed);
        level.level_channel.notify();
        tokio::time::timeout(Duration::from_secs(5), async {
            while level.is_chunk_loaded(&pos) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Unloading arena chunk {pos:?}: {error}"),
            )
        })
    }

    #[tokio::test]
    async fn named_respawn_retains_terrain_through_arrival()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (server, source, player, _) = play_input_session(&folder).await;
        // A newly named world picks its own generator from its saved metadata.
        write_world_gen_settings(
            &source.level.level_folder.root_folder.join("arena"),
            &source.level_info.load().world_gen_settings,
            CURRENT_MC_DATA_VERSION,
        )?;
        let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert!(arena.is_flat());
        let level = &arena.level;
        let point = BlockPos::new(6, -60, 6);
        let target_chunk = point.chunk_position();
        let unrelated_chunk = Vector2::new(32, 0);
        let fixtures = [target_chunk, unrelated_chunk];
        player.store_saved_respawn(
            RespawnPoint::new(&arena, Dimension::OVERWORLD, point, 0.0, true),
            0.0,
        );

        let fixture_tickets = |add| {
            let mut loading = level
                .chunk_loading
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for chunk in fixtures {
                if add {
                    loading.add_ticket(chunk, ChunkLoading::FULL_CHUNK_LEVEL);
                } else {
                    loading.remove_ticket(chunk, ChunkLoading::FULL_CHUNK_LEVEL);
                }
            }
            loading.send_change();
        };
        fixture_tickets(true);
        for chunk in fixtures {
            tokio::time::timeout(
                Duration::from_secs(10),
                level.get_or_fetch_chunk(chunk, |_| ()),
            )
            .await
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Loading arena chunk {chunk:?}: {error}"),
                )
            })??;
        }
        for position in [point, point.up()] {
            arena.write_block_state_if(&position, Block::AIR.default_state.id, |_, _| true);
            assert!(
                arena
                    .get_block_state_if_loaded(&position)
                    .is_some_and(sculith_data::BlockState::is_air)
            );
        }
        let (saved, invalid) = player.load_saved_respawn(&source).await;
        let (saved, arrival_chunks) =
            saved.ok_or("named respawn should resolve to its loaded terrain")?;
        assert!(invalid.is_none());
        assert!(Arc::ptr_eq(&saved.location.world, &arena));
        let commit = RespawnCommit {
            request: RespawnRequest::Manual { alive: false },
            saved: Some(saved),
            invalid: None,
        };
        fixture_tickets(false);

        wait_for_unload(level, unrelated_chunk).await?;
        assert!(level.is_chunk_loaded(&target_chunk));
        assert!(commit.check(&player, &arena).is_ok());
        drop(commit);
        assert!(
            level
                .chunk_loading
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ticket
                .contains_key(&target_chunk)
        );
        drop(arrival_chunks);
        wait_for_unload(level, target_chunk).await?;
        server.shutdown().await;
        Ok(())
    }
}

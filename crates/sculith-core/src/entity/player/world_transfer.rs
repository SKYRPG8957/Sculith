use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};

use sculith_inventory::screen_handler::InventoryPlayer;
use sculith_protocol::java::client::play::CSetSelectedSlot;
use sculith_util::host_static::HostStatic;
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use tokio::sync::{OwnedMutexGuard, oneshot};
use tokio::task::JoinHandle;

use crate::entity::EntityBase;
use crate::server::{Server, ticker};
use crate::world::World;

use super::Player;
use super::respawn::RespawnCommit;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WorldChange {
    Idle,
    Preparing,
    Arriving,
}

// Wire handshakes and the initial chunk can wait outside simulation. Each
// continuation must reacquire the owner and validate the original session.
#[derive(Clone, Copy)]
pub enum ArrivalPhase {
    PrepareTeleport,
    PrepareRespawn {
        same_world: bool,
        keep_inventory: bool,
    },
    FinishTeleport,
    FinishRespawn {
        death: bool,
    },
}

pub struct PendingWorldChange {
    player: Arc<Player>,
    pub(super) source: Arc<World>,
    portal_destination: Option<Arc<World>>,
}

struct WorldDeparture {
    source: Arc<World>,
    unwatched: Vec<Vector2<i32>>,
}

impl Drop for WorldDeparture {
    fn drop(&mut self) {
        self.source
            .pending_operations
            .fetch_sub(1, Ordering::Release);
    }
}

impl Drop for PendingWorldChange {
    fn drop(&mut self) {
        self.player.world_change.store(WorldChange::Idle);
    }
}

#[derive(Clone)]
pub(super) struct WorldPosition {
    pub(super) world: Arc<World>,
    pub(super) position: Vector3<f64>,
    pub(super) yaw: f32,
    pub(super) pitch: f32,
}

enum AppliedWorldChange {
    InPlace,
    Moved(WorldDeparture),
}

pub struct WorldTransfer {
    player: Arc<Player>,
    source: Arc<World>,
    destination: WorldPosition,
    portal_arrival: bool,
    respawn: Option<RespawnCommit>,
    completion: oneshot::Sender<Option<AppliedWorldChange>>,
}

pub struct WorldTransferReservation {
    _source: OwnedMutexGuard<()>,
    _destination: Option<OwnedMutexGuard<()>>,
}

impl WorldTransferReservation {
    pub(crate) fn for_worlds(source: &World, destination: &World) -> Option<Self> {
        Some(Self {
            _source: source.try_simulation()?,
            _destination: if std::ptr::eq(source, destination) {
                None
            } else {
                Some(destination.try_simulation()?)
            },
        })
    }

    pub(crate) const fn for_one_world(owner: OwnedMutexGuard<()>) -> Self {
        Self {
            _source: owner,
            _destination: None,
        }
    }
}

impl WorldTransfer {
    pub(crate) fn abandoned(&self) -> bool {
        self.completion.is_closed() || self.player.client.closed()
    }

    pub(crate) fn try_reserve_worlds(&self) -> Option<WorldTransferReservation> {
        if !self.player.ready_for_world_transfer() {
            return None;
        }
        WorldTransferReservation::for_worlds(&self.source, &self.destination.world)
    }

    /// Publishes one coherent destination membership between simulation ticks.
    pub(crate) fn apply(self, server: &Server, reservation: WorldTransferReservation) {
        // A region can still be processing this player while both world owners are idle.
        let bedrock = self.player.client.bedrock().cloned();
        let _input = match bedrock
            .as_ref()
            .map(|client| client.regional_work().try_lock())
        {
            Some(Ok(guard)) => Some(guard),
            Some(Err(TryLockError::Poisoned(error))) => Some(error.into_inner()),
            Some(Err(TryLockError::WouldBlock)) => {
                drop(reservation);
                server.submit_world_transfer(self);
                return;
            }
            None => None,
        };
        let departure = self.rebind_player(server);
        let _ = self.completion.send(departure);
    }

    fn rebind_player(&self, server: &Server) -> Option<AppliedWorldChange> {
        let player = &self.player;
        let destination = &self.destination.world;
        let admit = || {
            if self.abandoned()
                || server.stop_token.is_cancelled()
                || player.world_change.load() != WorldChange::Preparing
                || !Arc::ptr_eq(&player.world(), &self.source)
            {
                return None;
            }
            let worlds = server.worlds.load();
            if !worlds.iter().any(|world| Arc::ptr_eq(world, &self.source))
                || !worlds.iter().any(|world| Arc::ptr_eq(world, destination))
            {
                return None;
            }

            let login = server.player_admission_state();
            let world = destination
                .player_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *login
                || !*world
                || destination.players.load().iter().any(|other| {
                    other.gameprofile.id == player.gameprofile.id && !Arc::ptr_eq(other, player)
                })
                || !self
                    .source
                    .players
                    .load()
                    .iter()
                    .any(|active| Arc::ptr_eq(active, player))
            {
                return None;
            }
            Some((login, world))
        };
        let mut admission = admit()?;
        if self.respawn.is_none()
            && !Arc::ptr_eq(&self.source, destination)
            && !std::ptr::addr_eq(
                Arc::as_ptr(
                    &*player
                        .current_screen_handler
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
                Arc::as_ptr(&player.player_screen_handler),
            )
        {
            // Close the screen on its source owner so its cursor, inventory and
            // callbacks still see the departing player in the source world.
            drop(admission);
            player.close_handled_screen();
            admission = admit()?;
        }

        let anchor = match &self.respawn {
            Some(respawn) => respawn.check(player, destination).ok()?,
            None => None,
        };
        let keep_membership = self.respawn.is_some() && Arc::ptr_eq(&self.source, destination);
        let mut departure = if keep_membership {
            None
        } else {
            // Keep the source available until its unwatched chunks have been handed to storage.
            self.source
                .pending_operations
                .fetch_add(1, Ordering::AcqRel);
            let departure = WorldDeparture {
                source: self.source.clone(),
                unwatched: Vec::new(),
            };
            if !self.source.detach_player(player) {
                return None;
            }
            Some(departure)
        };
        if let Some(anchor) = &anchor
            && !anchor.consume(destination)
        {
            if departure.is_some() {
                self.source.register_player(player);
            }
            return None;
        }

        self.commit_destination(departure.as_mut());
        if let Some(respawn) = &self.respawn {
            respawn.clear_invalid_spawn(player);
        }
        drop(admission);
        if let Some(anchor) = anchor {
            anchor.notify(destination);
        }
        Some(departure.map_or_else(
            || AppliedWorldChange::InPlace,
            |departure| {
                self.source.notify_player_departure(player);
                AppliedWorldChange::Moved(departure)
            },
        ))
    }

    fn commit_destination(&self, departure: Option<&mut WorldDeparture>) {
        let player = &self.player;
        let destination = &self.destination.world;
        player.world_change.store(WorldChange::Arriving);
        let changed_world = !Arc::ptr_eq(&self.source, destination);
        if changed_world {
            player.clear_raid_omen_position();
        }
        if let Some(client) = player.client.bedrock() {
            client.begin_world_input_epoch();
            if changed_world || self.respawn.is_some() {
                client.retire_camera_attachment(None);
            }
            if changed_world {
                crate::world::scoreboard::bedrock_hud::retire_world(player, self.source.uuid);
            }
        }
        player.reset_mining();
        let entity = player.get_entity();
        let moved = departure.is_some();
        if let Some(departure) = departure {
            departure.unwatched = player.release_world_watchers(&self.source);
            player.change_world_chunks(&self.source.level, destination);
            player.bedrock_spawned.store(false, Ordering::Relaxed);
            entity.set_world(destination.clone());
            // Terrain loading and plugin callbacks can outlast the original
            // cooldown. Start it again at the committed exit, before respawn.
            if self.portal_arrival {
                entity
                    .portal_cooldown
                    .store(entity.default_portal_cooldown(), Ordering::Relaxed);
            }
        } else {
            player.set_client_loaded(false);
        }
        entity.set_pos(self.destination.position);
        entity.set_rotation(self.destination.yaw, self.destination.pitch);
        entity.last_pos.store(self.destination.position);
        if moved {
            destination.register_player(player);
        }
    }
}

/// The server's copy of the engine answers this for native plugins, whose own copy has none of
/// the thread-locals that mark these threads.
pub static ON_SIMULATION_THREAD: HostStatic<fn(&Server) -> bool> = HostStatic::new(|server| {
    ticker::is_ticker_thread() || server.simulation_pool.current_thread_index().is_some()
});

pub(super) fn can_wait_for_world_change(server: &Server) -> bool {
    !ON_SIMULATION_THREAD(server)
}

impl Player {
    pub(crate) fn ready_for_world_transfer(&self) -> bool {
        self.initial_spawn_complete.load(Ordering::Acquire)
            && (self.client.bedrock().is_none() || self.bedrock_spawned.load(Ordering::Acquire))
    }

    pub(super) async fn apply_world_change(
        self: &Arc<Self>,
        server: &Server,
        change: &PendingWorldChange,
        destination: &WorldPosition,
        respawn: Option<RespawnCommit>,
    ) -> bool {
        let (completion, applied) = oneshot::channel();
        server.submit_world_transfer(WorldTransfer {
            player: self.clone(),
            source: change.source.clone(),
            destination: destination.clone(),
            portal_arrival: change
                .portal_destination
                .as_ref()
                .is_some_and(|target| Arc::ptr_eq(target, &destination.world)),
            respawn,
            completion,
        });
        let Ok(Some(change)) = applied.await else {
            return false;
        };
        if let AppliedWorldChange::Moved(mut departure) = change {
            self.finish_world_departure(
                &departure.source,
                std::mem::take(&mut departure.unwatched),
            )
            .await;
        }
        !self.client.closed()
    }

    pub(crate) fn apply_arrival_phase(
        self: &Arc<Self>,
        server: &Server,
        world: &World,
        phase: ArrivalPhase,
    ) -> bool {
        if self.client.closed()
            || self.world_change.load() != WorldChange::Arriving
            || !std::ptr::eq(self.world().as_ref(), world)
            || !world.is_open()
            || !world
                .players
                .load()
                .iter()
                .any(|player| Arc::ptr_eq(player, self))
        {
            return false;
        }

        match phase {
            ArrivalPhase::PrepareTeleport => {
                self.send_permission_lvl_update();
                world.add_arriving_player(self);
                self.send_abilities_update();
                self.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
                    self.get_inventory().get_selected_slot() as i8,
                ));
                self.on_screen_handler_opened(&self.player_screen_handler);
                world.send_world_info(self);
            }
            ArrivalPhase::PrepareRespawn {
                same_world,
                keep_inventory,
            } => {
                self.prepare_respawn_in_world(world, same_world, keep_inventory);
                world.send_world_info(self);
            }
            ArrivalPhase::FinishTeleport => {
                self.send_arrival_health();
                self.send_arriving_position();
            }
            ArrivalPhase::FinishRespawn { death } => {
                self.send_arrival_health();
                self.send_arriving_position();
                world.refresh_java_player_for_bedrock(self);
                self.complete_respawn_in_world(server, death);
            }
        }
        true
    }

    fn send_arriving_position(&self) {
        let entity = self.get_entity();
        self.send_committed_world_position(
            entity.pos.load(),
            entity.yaw.load(),
            entity.pitch.load(),
        );
    }

    pub(crate) fn reserve_world_change(
        self: &Arc<Self>,
        source: &Arc<World>,
    ) -> Option<PendingWorldChange> {
        self.world_change
            .compare_exchange(WorldChange::Idle, WorldChange::Preparing)
            .ok()?;
        let change = PendingWorldChange {
            player: self.clone(),
            source: source.clone(),
            portal_destination: None,
        };
        if self.client.closed()
            || !Arc::ptr_eq(&self.world(), source)
            || !source
                .players
                .load()
                .iter()
                .any(|player| Arc::ptr_eq(player, self))
        {
            return None;
        }
        Some(change)
    }

    pub(crate) fn can_tick_in(&self, world: &World) -> bool {
        !self.client.closed()
            && self.world_change.load() != WorldChange::Arriving
            && std::ptr::eq(self.living_entity.entity.world.load().as_ref(), world)
    }

    pub(crate) fn can_simulate_in(&self, world: &World) -> bool {
        self.initial_spawn_complete.load(Ordering::Acquire) && self.can_tick_in(world)
    }

    pub(crate) fn has_stable_world_membership(&self) -> bool {
        self.world_change.load() == WorldChange::Idle
    }

    pub(crate) fn is_arriving_in_world(&self) -> bool {
        self.world_change.load() == WorldChange::Arriving
    }

    /// Schedules a change of world for this connection.
    ///
    /// Tick hooks can return immediately and observe completion through `PlayerChangedWorldEvent`.
    pub fn request_world_teleport(
        self: &Arc<Self>,
        destination: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) {
        self.start_world_teleport(destination, position, yaw, pitch, None);
    }

    /// Moves the player between worlds. Calls from a simulation thread schedule the move.
    pub async fn teleport_world(
        self: &Arc<Self>,
        destination: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) {
        let wait = self.ready_for_world_transfer()
            && self
                .world()
                .server
                .upgrade()
                .as_deref()
                .is_some_and(can_wait_for_world_change);
        if let Some(task) = self.start_world_teleport(destination, position, yaw, pitch, None)
            && wait
        {
            let _ = task.await;
        }
    }

    pub(crate) fn start_world_teleport(
        self: &Arc<Self>,
        destination: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        portal_source: Option<&Arc<World>>,
    ) -> Option<JoinHandle<()>> {
        let source = self.world();
        if portal_source.is_some_and(|origin| !Arc::ptr_eq(origin, &source)) {
            return None;
        }
        let server = source.server.upgrade()?;
        let mut change = self.reserve_world_change(&source)?;
        change.portal_destination = portal_source.map(|_| destination.clone());
        let player = self.clone();
        self.spawn_task(async move {
            player
                .finish_world_teleport(server, change, destination, position, yaw, pitch)
                .await;
        })
    }
}

#[cfg(test)]
mod tests {
    use sculith_data::{dimension::Dimension, entity::EntityType};
    use sculith_util::Difficulty;

    use super::*;
    use crate::entity::Entity;
    use crate::entity::ai::goal::{
        Goal, melee_attack::MeleeAttackGoal, track_target::TrackTargetGoal,
    };
    use crate::entity::mob::{Mob, zombie::zombie::ZombieEntity};
    use crate::net::bedrock::mixed_block_session;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn transfer_loaded_player(
        server: &Server,
        player: &Arc<Player>,
        world: &Arc<World>,
    ) -> TestResult {
        let source = player.world();
        let _change = player
            .reserve_world_change(&source)
            .ok_or("player should be able to change worlds")?;
        let (completion, mut applied) = oneshot::channel();
        let transfer = WorldTransfer {
            player: player.clone(),
            source,
            destination: WorldPosition {
                world: world.clone(),
                position: player.position(),
                yaw: 0.0,
                pitch: 0.0,
            },
            portal_arrival: false,
            respawn: None,
            completion,
        };
        let reservation = transfer
            .try_reserve_worlds()
            .ok_or("worlds should be idle")?;
        transfer.apply(server, reservation);
        assert!(matches!(
            applied.try_recv()?,
            Some(AppliedWorldChange::Moved(_))
        ));
        assert_eq!(
            player.get_entity().portal_cooldown.load(Ordering::Relaxed),
            0
        );
        // The test exercises target validity after the destination client finishes loading.
        player.set_client_loaded(true);
        player.bedrock_spawned.store(true, Ordering::Relaxed);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zombie_drops_a_player_who_moves_to_a_different_overworld() -> TestResult {
        let folder = tempfile::tempdir()?;
        let (server, source, players, bedrock_client) = mixed_block_session(&folder).await;
        let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
        assert_eq!(source.dimension, arena.dimension);
        assert_ne!(source.uuid, arena.uuid);
        source.set_difficulty(Difficulty::Normal);
        arena.set_difficulty(Difficulty::Normal);

        for player in &players {
            player.bedrock_spawned.store(true, Ordering::Relaxed);
            let position = player.position();
            let zombie = ZombieEntity::new(Entity::new(
                source.clone(),
                position - Vector3::new(1.0, 0.0, 0.0),
                &EntityType::ZOMBIE,
            ));
            let mob = zombie.get_mob_entity();
            let target: Arc<dyn EntityBase> = player.clone();
            mob.set_target(Some(target.clone()));
            let mut tracking = TrackTargetGoal::with_default(true);
            tracking.set_target_mob(Some(&target));
            assert!(zombie.is_in_attack_range(player.as_ref()));
            assert!(tracking.should_continue(zombie.as_ref()));
            let health = player.living_entity.health.load();

            transfer_loaded_player(&server, player, &arena)?;
            assert!(Arc::ptr_eq(&player.world(), &arena));
            assert_eq!(player.position(), position);
            assert!(!source.players.load().iter().any(|p| Arc::ptr_eq(p, player)));
            assert!(arena.players.load().iter().any(|p| Arc::ptr_eq(p, player)));
            MeleeAttackGoal::new(1.0, false).tick(zombie.as_ref());
            assert_eq!(player.living_entity.health.load(), health);
            assert!(mob.get_target().is_none());
            assert!(!tracking.should_continue(zombie.as_ref()));
            tracking.stop(zombie.as_ref());

            transfer_loaded_player(&server, player, &source)?;
            assert!(Arc::ptr_eq(&player.world(), &source));
            assert!(mob.get_target().is_none());
            mob.set_target(Some(target));
            MeleeAttackGoal::new(1.0, false).tick(zombie.as_ref());
            assert!(player.living_entity.health.load() < health);
        }

        source.players.store(Arc::default());
        bedrock_client.close().await;
        arena.level.shutdown().await;
        source.level.shutdown().await;
        Ok(())
    }
}

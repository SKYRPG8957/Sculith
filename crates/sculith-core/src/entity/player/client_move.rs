use std::sync::Arc;
use std::sync::atomic::Ordering;

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::data_component_impl::{EnchantmentsImpl, EquipmentSlot};
use sculith_data::{Block, BlockStateId, entity::EntityPose, tag::Taggable, translation};
use sculith_protocol::ClientPacket;
use sculith_protocol::bedrock::client::CMovePlayer;
use sculith_protocol::java::client::play::{
    CEntityPositionSync, CHeadRot, CPlayerPosition, CSetCamera, CUpdateEntityPos,
    CUpdateEntityPosRot, CUpdateEntityRot,
};
use sculith_util::GameMode;
use sculith_util::math::{position::BlockPos, vector3::Vector3, wrap_degrees};
use sculith_util::shard_map::TryResult;
use sculith_util::text::TextComponent;

use crate::entity::{Entity, EntityBase};
use crate::net::{ClientPlatform, DisconnectReason};
use crate::plugin::entity::entity_exhaustion::EntityExhaustionEvent;
use crate::plugin::player::player_input::PlayerInputEvent;
use crate::plugin::player::player_move::PlayerMoveEvent;
use crate::plugin::player::player_statistic_increment::PlayerStatisticIncrementEvent;
use crate::plugin::player::player_toggle_flight_event::PlayerToggleFlightEvent;
use crate::plugin::player::player_toggle_sneak_event::PlayerToggleSneakEvent;
use crate::plugin::player::player_toggle_sprint_event::PlayerToggleSprintEvent;
use crate::plugin::server::packet::PacketSentEvent;
use crate::server::Server;
use crate::world::entity_tracker::java_delta;
use crate::world::{RegionChunks, World, chunker};

use super::Player;
use super::statistics::{CustomStatistic, StatisticCategory};

bitflags::bitflags! {
    /// Player controls with the established native plugin and input event encoding.
    #[derive(Clone, Copy)]
    pub(crate) struct PlayerInput: i8 {
        const FORWARD = 1 << 0;
        const BACKWARD = 1 << 1;
        const LEFT = 1 << 2;
        const RIGHT = 1 << 3;
        const JUMP = 1 << 4;
        const SNEAK = 1 << 5;
        const SPRINT = 1 << 6;
    }
}

/// One client move this tick, from Java `ServerboundMovePlayerPacket` or Bedrock `PlayerAuthInput`.
#[derive(Clone, Copy)]
pub struct ClientMove {
    pub position: Option<Vector3<f64>>,
    pub yaw: Option<f32>,
    pub pitch: Option<f32>,
    pub head_yaw: Option<f32>,
    pub on_ground: bool,
    pub horizontal_collision: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientMoveOutcome {
    Applied,
    Rejected,
    Ignored,
}

/// A region queues each accepted pose immediately and flushes each Java connection
/// once when it finishes processing the ready players.
pub(crate) struct RegionalMoveContext<'a> {
    pub server: &'a Server,
    pub extent: &'a RegionChunks,
    pub java_recipients: &'a mut FxHashMap<u64, Arc<ClientPlatform>>,
}

#[derive(Clone, Copy)]
pub(crate) struct RegionalMoveStamp {
    world: uuid::Uuid,
    teleport: i32,
    epoch: u32,
    position: Vector3<f64>,
}

impl RegionalMoveStamp {
    pub(crate) fn matches_world(self, player: &Player, world: &World) -> bool {
        world.uuid == self.world && player.can_simulate_in(world)
    }

    pub(crate) fn is_current(self, player: &Player, world: &World) -> bool {
        self.matches_world(player, world)
            && player.teleport_id_count.load(Ordering::Relaxed) == self.teleport
            && player.chunk_send_epoch.load(Ordering::Relaxed) == self.epoch
            && player.get_entity().pos.load() == self.position
    }
}

pub(crate) struct CommittedPlayerMove {
    pub(crate) stamp: RegionalMoveStamp,
    from: Vector3<f64>,
    movement: ClientMove,
    rotation_changed: bool,
    received: Option<Arc<FxHashSet<i32>>>,
}

pub(crate) enum RegionalClientMove {
    Complete {
        position_changed: bool,
        rotation_changed: bool,
        stamp: RegionalMoveStamp,
    },
    Committed(CommittedPlayerMove),
}

#[derive(Clone, Copy)]
struct RegionalPose {
    rotation_changed: bool,
    stationary_settled: bool,
    grounded_move: bool,
}

/// Steps that the viewers of a player have not seen. See [`StepPacing`](crate::net::sent_events::StepPacing).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MissedSteps {
    Moved,
    Turned,
}

#[derive(Clone, Copy)]
enum MovePublication<'a> {
    Delta,
    Committed(&'a CommittedPlayerMove),
}

impl Player {
    const fn clamp_horizontal(pos: f64) -> f64 {
        pos.clamp(-3.0E7, 3.0E7)
    }

    const fn clamp_vertical(pos: f64) -> f64 {
        pos.clamp(-2.0E7, 2.0E7)
    }

    fn packed_rot(degrees: f32) -> u8 {
        (degrees * 256.0 / 360.0).rem_euclid(256.0) as u8
    }

    /// Applies the input mask exposed by the native plugin API.
    pub fn apply_client_input(&self, server: &Arc<Server>, input: i8) {
        self.apply_player_input(server, PlayerInput::from_bits_retain(input));
    }

    pub(crate) fn player_input(&self) -> PlayerInput {
        PlayerInput::from_bits_retain(self.last_input.load(Ordering::Relaxed))
    }

    pub(crate) fn apply_player_input(&self, server: &Arc<Server>, input: PlayerInput) {
        let Some(player) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return;
        };
        self.apply_player_input_with(player, server, input);
    }

    pub(crate) fn apply_player_input_for(
        self: &Arc<Self>,
        server: &Arc<Server>,
        input: PlayerInput,
    ) {
        if !self.can_tick_in(&self.world()) {
            return;
        }
        self.apply_player_input_with(self.clone(), server, input);
    }

    fn apply_player_input_with(&self, player: Arc<Self>, server: &Arc<Server>, input: PlayerInput) {
        let input_event = server.plugin_manager.fire_blocking_lazy(server, || {
            PlayerInputEvent::new(player.clone(), format!("{:b}", input.bits()))
        });
        if input_event.as_ref().is_some_and(|event| event.cancelled) {
            return;
        }

        self.last_input.store(input.bits(), Ordering::Relaxed);

        let sneak = input.contains(PlayerInput::SNEAK);
        if sneak
            && self.gamemode.load() == GameMode::Spectator
            && self.camera_target_id.load().is_some()
        {
            self.camera_target_id.store(None);
            self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
        }

        let entity = self.get_entity();
        if entity.is_sneaking() != sneak {
            send_cancellable_blocking! {{
                server;
                PlayerToggleSneakEvent::new(player, sneak);
                'after: {
                    entity.set_sneaking(event.is_sneaking);
                    if event.is_sneaking {
                        dismount_if_riding(entity);
                    }
                }
            }}
        } else if sneak {
            dismount_if_riding(entity);
        }
    }

    /// Vanilla `ServerboundPlayerCommandPacket` start/stop sprinting
    pub fn apply_sprint_input(&self, server: &Arc<Server>, sprinting: bool) {
        if self.get_entity().is_sprinting() == sprinting {
            return;
        }
        let Some(player) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return;
        };
        send_cancellable_blocking! {{
            server;
            PlayerToggleSprintEvent::new(player, sprinting);
            'after: {
                self.set_sprinting(event.is_sprinting);
                self.update_player_pose();
            }
        }}
    }

    /// Vanilla `ServerboundPlayerAbilitiesPacket` flying bit
    pub fn apply_flight_input(&self, server: &Arc<Server>, flying: bool) {
        let (is_flying, allow_flying) = {
            let abilities = self
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (abilities.flying, abilities.allow_flying)
        };
        let new_flying = flying && allow_flying;
        if is_flying == new_flying {
            return;
        }
        let Some(player) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return;
        };
        send_cancellable_blocking! {{
            server;
            PlayerToggleFlightEvent::new(player, new_flying);
            'after: {
                if event.is_flying {
                    self.living_entity.fall_distance.store(0.0);
                }
                self.abilities.lock().unwrap_or_else(std::sync::PoisonError::into_inner).flying = event.is_flying;
                self.send_abilities_update();
            }
            'cancelled: {
                self.send_abilities_update();
            }
        }}
    }

    /// Bedrock can stop a glide in the air or start one directly from creative flight.
    pub(crate) fn apply_bedrock_glide_input(&self, server: &Arc<Server>, gliding: bool) {
        let entity = self.get_entity();
        if entity.is_fall_flying() == gliding {
            return;
        }
        if !gliding {
            if !self.try_to_stop_fall_flying() {
                // Correct the client's predicted stop after a plugin veto.
                entity.set_fall_flying(true);
            }
            return;
        }

        let was_flying = self.is_flying();
        let set_flying = |flying| {
            self.abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flying = flying;
        };
        if was_flying {
            set_flying(false);
        }
        if !self.try_to_start_fall_flying(server) {
            if was_flying {
                set_flying(true);
            }
            entity.stop_fall_flying();
        }
        if was_flying {
            self.send_abilities_update();
        }
    }

    /// Snap the client back. Vanilla `ServerGamePacketListenerImpl.teleport` used when a move is refused.
    pub fn reject_client_move(&self) {
        let entity = self.get_entity();
        let position = entity.pos.load();
        let teleport_id = self.teleport_id_count.fetch_add(1, Ordering::Relaxed) + 1;
        if !matches!(
            self.client.as_ref(),
            ClientPlatform::Java(c)
                if c.version.load() < sculith_util::version::JavaMinecraftVersion::V_1_9
        ) {
            *self
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((teleport_id.into(), position));
        }
        match self.client.as_ref() {
            ClientPlatform::Java(_) => {
                self.try_send_client_packet(&CPlayerPosition::new(
                    teleport_id.into(),
                    position,
                    Vector3::new(0.0, 0.0, 0.0),
                    entity.yaw.load(),
                    entity.pitch.load(),
                    Vec::new(),
                ));
            }
            ClientPlatform::Bedrock(client) => {
                self.send_bedrock_teleport(client);
            }
        }
    }

    pub(crate) fn controlled_vehicle(&self) -> Option<Arc<dyn EntityBase>> {
        let vehicle = self.get_entity().get_vehicle()?;
        let base = vehicle.get_entity();
        if base.is_removed()
            || base.has_vehicle()
            || !Arc::ptr_eq(&base.world.load(), &self.world())
            || !self.has_client_loaded()
            || self.is_movement_locked()
            || self.living_entity.is_dead_or_dying()
            || self
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            return None;
        }
        vehicle
            .get_controlling_passenger()
            .is_some_and(|rider| rider.get_entity().entity_id == self.entity_id())
            .then_some(vehicle)
    }

    /// Applies the controlling rider's accepted movement to the shared vehicle and its riders.
    pub(crate) fn apply_client_vehicle_move(
        self: &Arc<Self>,
        vehicle: &dyn EntityBase,
        position: Vector3<f64>,
        yaw: f32,
        pitch: f32,
        on_ground: bool,
    ) {
        if ![position.x, position.y, position.z]
            .into_iter()
            .all(f64::is_finite)
            || !yaw.is_finite()
            || !pitch.is_finite()
        {
            self.kick_invalid_movement();
            return;
        }
        let position = Vector3::new(
            Self::clamp_horizontal(position.x),
            Self::clamp_vertical(position.y),
            Self::clamp_horizontal(position.z),
        );
        let previous = self.get_entity().pos.load();
        let base = vehicle.get_entity();
        let motion = position - base.pos.load();
        base.set_pos(position);
        base.set_rotation(wrap_degrees(yaw), wrap_degrees(pitch));
        base.on_ground.store(on_ground, Ordering::Relaxed);
        base.emit_client_movement(vehicle, motion);
        if let Some(living) = vehicle.get_living_entity() {
            living.fall(vehicle, motion.y, on_ground);
        }

        self.update_vehicle_lava_advancement(base, position);
        crate::entity::position_riders(vehicle);
        let cm = (previous
            .squared_distance_to_vec(&self.get_entity().pos.load())
            .sqrt()
            * 100.0)
            .round() as i32;
        if cm > 0 {
            let stat = self.get_movement_statistic();
            self.increment_stat(StatisticCategory::Custom, stat as i32, cm);
        }
        chunker::update_position(self);
    }

    fn update_vehicle_lava_advancement(&self, vehicle: &crate::entity::Entity, pos: Vector3<f64>) {
        let world = self.world();
        let block = pos.to_block_pos();
        let below = BlockPos::new(block.0.x, block.0.y - 1, block.0.z);
        if world.get_block(&block) == &Block::LAVA || world.get_block(&below) == &Block::LAVA {
            let start = self.entered_lava_pos.load().unwrap_or(pos);
            self.entered_lava_pos.store(Some(start));
            self.trigger_advancement(
                super::advancement::trigger::AdvancementTrigger::RideEntityInLava {
                    distance_horizontal: (pos.x - start.x).hypot(pos.z - start.z),
                    dimension: world.dimension.minecraft_name.to_string(),
                    vehicle_type: Some(format!("minecraft:{}", vehicle.entity_type.resource_name)),
                },
            );
        } else {
            self.entered_lava_pos.store(None);
        }
    }

    /// Vanilla `handlePlayerPositionChange`. Does not write `Entity.velocity`; that stays server
    /// owned (`deltaMovement`). Client motion this tick is `Entity.movement`.
    pub fn apply_client_move(
        &self,
        server: &Arc<Server>,
        requested: ClientMove,
    ) -> ClientMoveOutcome {
        self.apply_client_move_with_extent(server, requested, None)
    }

    pub(crate) fn apply_client_move_for(
        self: &Arc<Self>,
        server: &Arc<Server>,
        requested: ClientMove,
    ) -> ClientMoveOutcome {
        self.apply_client_move_with_extent_for(server, requested, None)
    }

    pub(crate) fn apply_client_move_with_extent(
        &self,
        server: &Arc<Server>,
        requested: ClientMove,
        extent: Option<&RegionChunks>,
    ) -> ClientMoveOutcome {
        self.apply_client_move_inner(None, server, requested, extent)
    }

    pub(crate) fn apply_client_move_with_extent_for(
        self: &Arc<Self>,
        server: &Arc<Server>,
        requested: ClientMove,
        extent: Option<&RegionChunks>,
    ) -> ClientMoveOutcome {
        self.apply_client_move_inner(Some(self), server, requested, extent)
    }

    #[allow(clippy::too_many_lines)]
    fn apply_client_move_inner(
        &self,
        known_player: Option<&Arc<Self>>,
        server: &Arc<Server>,
        requested: ClientMove,
        extent: Option<&RegionChunks>,
    ) -> ClientMoveOutcome {
        if !self.has_client_loaded() {
            return ClientMoveOutcome::Ignored;
        }

        if requested
            .position
            .is_some_and(|p| !(p.x.is_finite() && p.y.is_finite() && p.z.is_finite()))
            || requested.yaw.is_some_and(|yaw| !yaw.is_finite())
            || requested.pitch.is_some_and(|pitch| !pitch.is_finite())
            || requested.head_yaw.is_some_and(|yaw| !yaw.is_finite())
        {
            self.kick_invalid_movement();
            return ClientMoveOutcome::Rejected;
        }

        // Vanilla `absSnapRotationTo` while awaiting a teleport: look only.
        if self
            .awaiting_teleport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            self.apply_and_broadcast_look(requested);
            return ClientMoveOutcome::Ignored;
        }

        let entity = self.get_entity();
        let last_pos = entity.pos.load();
        let mut target = requested.position.map(|pos| {
            Vector3::new(
                Self::clamp_horizontal(pos.x),
                Self::clamp_vertical(pos.y),
                Self::clamp_horizontal(pos.z),
            )
        });

        if self.is_movement_locked.load(Ordering::Relaxed) {
            self.apply_and_broadcast_look(requested);
            self.reject_client_move();
            return ClientMoveOutcome::Rejected;
        }

        if entity.has_vehicle() {
            // Vanilla passenger: rotation only, keep the vehicle's position.
            entity.on_ground.store(false, Ordering::Relaxed);
            entity.horizontal_collision.store(false, Ordering::Relaxed);
            self.apply_and_broadcast_look(requested);
            entity.movement.store(Vector3::default());
            return ClientMoveOutcome::Applied;
        }

        if self.sleeping_since.load().is_some()
            && let Some(pos) = target
            && (pos - last_pos).length_squared() > 1.0
        {
            self.reject_client_move();
            return ClientMoveOutcome::Rejected;
        }

        if let Some(pos) = target
            && !self.admits_client_step(entity, last_pos, pos)
        {
            self.apply_and_broadcast_look(requested);
            self.reject_client_move();
            return ClientMoveOutcome::Rejected;
        }

        if let Some(pos) = target
            && pos != last_pos
            && server.plugin_manager.has_handlers::<PlayerMoveEvent>()
        {
            let world = self.world();
            let player = match known_player {
                Some(player) if player.can_tick_in(&world) => player.clone(),
                Some(_) => return ClientMoveOutcome::Ignored,
                None => {
                    let Some(player) = world.get_player_by_uuid(self.gameprofile.id) else {
                        return ClientMoveOutcome::Ignored;
                    };
                    player
                }
            };
            let mut cancelled = false;
            send_cancellable_blocking! {{
                server;
                PlayerMoveEvent::new(player, last_pos, pos);
                'after: {
                    target = Some(event.to);
                }
                'cancelled: {
                    cancelled = true;
                }
            }}
            if cancelled {
                self.reject_client_move();
                return ClientMoveOutcome::Rejected;
            }
        }

        let pos = target.unwrap_or(last_pos);
        let was_on_ground = entity.on_ground.load(Ordering::Relaxed);
        if !extent.is_some_and(|extent| {
            self.try_update_regional_pose(
                server,
                extent,
                last_pos,
                pos,
                None,
                None::<fn() -> Option<()>>,
            )
            .is_some()
        }) {
            entity.set_pos(pos);
        }
        if requested.position != target {
            self.flight_time
                .reset(self.tick_counter.load(Ordering::Relaxed));
        } else if requested.position.is_some() {
            self.flight_time
                .report(self.tick_counter.load(Ordering::Relaxed), pos != last_pos);
        }
        self.finish_client_move(
            known_player,
            last_pos,
            pos,
            requested,
            was_on_ground,
            MovePublication::Delta,
        );
        ClientMoveOutcome::Applied
    }

    fn finish_client_move(
        &self,
        known_player: Option<&Arc<Self>>,
        last_pos: Vector3<f64>,
        pos: Vector3<f64>,
        requested: ClientMove,
        was_on_ground: bool,
        publication: MovePublication<'_>,
    ) {
        let entity = self.get_entity();
        let delta = Vector3::new(pos.x - last_pos.x, pos.y - last_pos.y, pos.z - last_pos.z);
        let cm = move_distance_cm(last_pos, pos);
        if cm > 0 {
            let stat = self.get_movement_statistic();
            self.increment_stat(StatisticCategory::Custom, stat as i32, cm);
        }

        // Vanilla `onGround && !isOnGround && movedUpwards` -> `jumpFromGround`
        if was_on_ground && !requested.on_ground && delta.y > 0.0 {
            self.jump();
        }

        entity
            .on_ground
            .store(requested.on_ground, Ordering::Relaxed);
        entity
            .horizontal_collision
            .store(requested.horizontal_collision, Ordering::Relaxed);
        if requested.on_ground {
            self.try_to_stop_fall_flying();
        }

        let pos_changed = delta.length_squared() > 0.0;
        let rot_changed = match publication {
            MovePublication::Delta => {
                let changed = self.look_changed(requested);
                self.apply_look(requested);
                changed
            }
            MovePublication::Committed(committed) => committed.rotation_changed,
        };

        if pos_changed || rot_changed {
            self.broadcast_client_move(
                last_pos,
                pos,
                requested.on_ground,
                pos_changed,
                rot_changed,
                publication,
            );
        }

        self.do_check_fall_damage(delta, requested.on_ground, requested.horizontal_collision);
        if delta.y > 0.0 {
            self.living_entity.fall_distance.store(0.0);
        }
        if requested.on_ground
            || self.living_entity.has_landed_in_liquid()
            || self.on_climbable()
            || self.is_spectator()
            || entity.is_fall_flying()
            || self.living_entity.is_auto_spin_attack()
        {
            self.living_entity.try_reset_current_impulse_context();
        }

        if pos_changed {
            let world = self.world();
            if let Some(player) = known_player.filter(|p| p.can_tick_in(&world)) {
                chunker::update_position(player);
            } else if known_player.is_none()
                && let Some(player) = world.get_player_by_uuid(self.gameprofile.id)
            {
                chunker::update_position(&player);
            }
        }
        if delta.length_squared() > 1.0E-5 {
            self.update_last_action_time();
            self.check_location_enchantments(pos, requested.on_ground);
        }
        entity.emit_client_movement(self, delta);
        self.progress_motion(delta);
    }

    pub(crate) fn try_accept_regional_client_move(
        &self,
        region: &mut RegionalMoveContext<'_>,
        movement: ClientMove,
        input: PlayerInput,
        stationary_action: Option<impl FnOnce() -> Option<()>>,
    ) -> Option<RegionalClientMove> {
        let (server, extent) = (region.server, region.extent);
        let entity = self.get_entity();
        let from = entity.pos.load();
        let to = movement.position?;
        let difference = to - from;
        let chunk = entity.chunk_pos.load();
        if !self.has_client_loaded()
            || self.is_movement_locked.load(Ordering::Relaxed)
            || self.camera_target_id.load().is_some()
            || self.sleeping_since.load().is_some()
            || self.living_entity.dead.load(Ordering::Relaxed)
            || self.living_entity.health.load() <= 0.0
            || entity.pose.load() != EntityPose::Standing
            || entity.is_fall_flying()
            || self.living_entity.is_auto_spin_attack()
            || entity.touching_water.load(Ordering::Relaxed)
            || entity.touching_lava.load(Ordering::Relaxed)
            || movement.horizontal_collision
            || movement.on_ground != entity.on_ground.load(Ordering::Relaxed)
            || !movement.on_ground && !self.is_flying()
            || stationary_action.is_some() && from != to && (!movement.on_ground || from.y != to.y)
            || difference.y.abs() > 0.000_02
            || difference.horizontal_length_squared() > 1.0
            || to.x != Self::clamp_horizontal(to.x)
            || to.z != Self::clamp_horizontal(to.z)
            || to.y != Self::clamp_vertical(to.y)
            || server.plugin_manager.has_handlers::<PlayerMoveEvent>()
            || server.plugin_manager.has_handlers::<PlayerInputEvent>()
            || server
                .plugin_manager
                .has_handlers::<PlayerStatisticIncrementEvent>()
        {
            return None;
        }
        let awaiting = self.awaiting_teleport.try_lock().ok()?;
        let vehicle = entity.vehicle.try_lock().ok()?;
        let passengers = entity.passengers.try_lock().ok()?;
        if awaiting.is_some() || vehicle.is_some() || !passengers.is_empty() {
            return None;
        }
        let budget = self.regional_step_budget(from, to)?;
        let _checkpoint = server.try_entity_save_guard()?;
        let world = self.world();
        let stamp = RegionalMoveStamp {
            world: world.uuid,
            teleport: self.teleport_id_count.load(Ordering::Relaxed),
            epoch: self.chunk_send_epoch.load(Ordering::Relaxed),
            position: to,
        };
        let pose = self.try_update_regional_pose(
            server,
            extent,
            from,
            to,
            Some(movement),
            stationary_action,
        )?;
        self.spend_step_budget(budget);
        self.flight_time
            .report(self.tick_counter.load(Ordering::Relaxed), from != to);
        // A partially completed move leaves its remaining effects on the same
        // input queue. Its accepted controls already apply to the player.
        self.last_input.store(input.bits(), Ordering::Relaxed);
        let rotation_changed = pose.rotation_changed;
        let position_changed = from != to;
        if pose.stationary_settled && !rotation_changed {
            return Some(RegionalClientMove::Complete {
                position_changed,
                rotation_changed,
                stamp,
            });
        }
        let (received, all_viewers_queued) = if (position_changed || pose.stationary_settled)
            && (entity.chunk_pos.load() == chunk || pose.grounded_move)
            && stamp.is_current(self, &world)
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
        {
            let recipients = &mut *region.java_recipients;
            self.try_publish_regional_pose(&world, to, movement.on_ground, pose, recipients)
        } else {
            (None, false)
        };
        if all_viewers_queued
            && (pose.stationary_settled
                || pose.grounded_move
                    && self
                        .try_finish_grounded_move(server, &world, extent, from, to)
                        .is_some())
        {
            return Some(RegionalClientMove::Complete {
                position_changed,
                rotation_changed,
                stamp,
            });
        }
        Some(RegionalClientMove::Committed(CommittedPlayerMove {
            stamp,
            from,
            movement,
            rotation_changed,
            received,
        }))
    }

    /// Completes a level step which needs only the player's local movement accounting.
    fn try_finish_grounded_move(
        &self,
        server: &Server,
        world: &Arc<World>,
        extent: &RegionChunks,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<()> {
        let entity = self.get_entity();
        let bounds = entity.bounding_box.index.try_write().ok()?;
        let chunk = entity.chunk_pos.load();
        let layout = world.region_layout.load();
        if !std::ptr::eq(bounds.as_ptr(), Arc::as_ptr(&world.entity_index))
            || !self.can_simulate_in(world)
            || entity.is_removed()
            || entity.pos.load() != to
            || !layout
                .owner(chunk)
                .and_then(|owner| layout.chunks(owner))
                .is_some_and(|current| Arc::ptr_eq(current, extent))
            || entity.pose.load() != EntityPose::Standing
            || !self.has_settled_ground_contact()
            || entity.is_sneaking()
            || entity.is_fall_flying()
            || entity.is_swimming()
            || self.is_swimming()
            || entity.is_in_water()
            || entity.is_submerged_in_water()
            || self.living_entity.climbing.load(Ordering::Relaxed)
            || self.is_spectator()
            || server
                .plugin_manager
                .has_handlers::<EntityExhaustionEvent>()
        {
            return None;
        }
        let abilities = self.abilities.try_lock().ok()?;
        if abilities.flying {
            return None;
        }
        let sprinting = entity.is_sprinting();

        let movement = to - from;
        let (walked, flown) = entity.movement_distances(movement, false);
        if walked > entity.next_step.load() {
            return None;
        }
        let active = movement.length_squared() > 1.0E-5;
        let equipment = self.inventory.entity_equipment.try_lock().ok()?;
        if active
            && equipment
                .get(&EquipmentSlot::FEET)
                .get_data_component::<EnchantmentsImpl>()
                .is_some_and(|enchantments| {
                    enchantments
                        .enchantment
                        .iter()
                        .any(|(entry, _)| !entry.effects.location_changed.is_empty())
                })
        {
            return None;
        }
        let cm = move_distance_cm(from, to);
        let stats = (cm > 0).then(|| self.stats.try_lock()).transpose().ok()?;
        let view = chunker::try_advance_bedrock_view(self, world, BlockPos::floored_v(from))?;
        if let Some(mut stats) = stats {
            let stat = if sprinting {
                CustomStatistic::SprintOneCm
            } else {
                CustomStatistic::WalkOneCm
            };
            stats.increment_custom(stat, cm);
        }
        entity.movement.store(movement);
        if active {
            self.update_last_action_time();
        }
        entity.move_dist.store(walked);
        entity.fly_dist.store(flown);
        if !abilities.invulnerable
            && let Some(exhaustion) = Self::grounded_movement_exhaustion(movement, sprinting)
        {
            self.hunger_manager.add_exhaustion(exhaustion);
        }
        drop(equipment);
        drop(abilities);
        drop(bounds);
        view.dispatch(world, self);
        Some(())
    }

    fn try_publish_regional_pose(
        &self,
        world: &World,
        position: Vector3<f64>,
        on_ground: bool,
        pose: RegionalPose,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> (Option<Arc<FxHashSet<i32>>>, bool) {
        let entity = self.get_entity();
        let head = pose.rotation_changed.then(|| self.head_rotation_packet());
        let bedrock = self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0);
        let tracker = &world.entity_tracker;
        if pose.stationary_settled {
            tracker.try_publish_regional_player_move(
                world,
                entity,
                &self.rotation_packet(on_ground),
                head.as_ref(),
                &bedrock,
                java_recipients,
            )
        } else {
            tracker.try_publish_regional_player_move(
                world,
                entity,
                &self.absolute_position_packet(position, on_ground),
                head.as_ref(),
                &bedrock,
                java_recipients,
            )
        }
    }

    pub(crate) fn finish_regional_client_move_for(
        self: &Arc<Self>,
        committed: &CommittedPlayerMove,
    ) -> bool {
        let world = self.world();
        if !committed.stamp.matches_world(self, &world) {
            return false;
        }
        if committed.stamp.is_current(self, &world) {
            self.finish_client_move(
                Some(self),
                committed.from,
                committed.stamp.position,
                committed.movement,
                committed.movement.on_ground,
                MovePublication::Committed(committed),
            );
            return true;
        }
        if let Some(received) = &committed.received {
            self.reconcile_regional_move(&world, committed, received);
        }
        false
    }

    /// Holds the pose against a new teleport while completing an unobserved edit.
    pub(crate) fn try_edit_at_regional_move(
        &self,
        stamp: RegionalMoveStamp,
        world: &World,
        apply: impl FnOnce() -> Option<()>,
    ) -> Option<()> {
        let awaiting = self.awaiting_teleport.try_lock().ok()?;
        let entity = self.get_entity();
        let bounds = entity.bounding_box.index.try_write().ok()?;
        if awaiting.is_some()
            || entity.is_removed()
            || !std::ptr::eq(bounds.as_ptr(), Arc::as_ptr(&world.entity_index))
            || !stamp.is_current(self, world)
        {
            return None;
        }
        apply()
    }

    fn reconcile_regional_move(
        &self,
        world: &World,
        committed: &CommittedPlayerMove,
        received: &FxHashSet<i32>,
    ) {
        let entity = self.get_entity();
        let pos = entity.pos.load();
        if entity.is_removed()
            || pos == committed.stamp.position && !self.look_changed(committed.movement)
        {
            return;
        }
        // A teleport can supersede an already sent pose. Across chunks, only
        // correct an existing pairing once its new terrain has been queued.
        let chunk = entity.chunk_pos.load();
        let same_chunk = chunk == BlockPos::floored_v(committed.stamp.position).chunk_position();
        let on_ground = entity.on_ground.load(Ordering::Relaxed);
        let already_received = |viewer: &Self| {
            received.contains(&viewer.entity_id())
                && (same_chunk
                    || viewer.can_simulate_in(world)
                        && viewer
                            .watched_section
                            .load()
                            .is_within_distance(chunk.x, chunk.y)
                        && viewer
                            .chunk_sender
                            .try_lock()
                            .is_ok_and(|sender| sender.is_chunk_ready(&chunk)))
        };
        world.send_to_tracking_players_filtered_editioned_with_java_followup(
            entity,
            &self.absolute_position_packet(pos, on_ground),
            &self.head_rotation_packet(),
            &self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
            already_received,
        );
    }

    /// With a current-protocol regional input, commit position and look under the player's
    /// bounds guard. A world-owned move already handles look in its normal effects.
    fn try_update_regional_pose(
        &self,
        server: &Server,
        extent: &RegionChunks,
        from: Vector3<f64>,
        to: Vector3<f64>,
        movement: Option<ClientMove>,
        stationary_action: Option<impl FnOnce() -> Option<()>>,
    ) -> Option<RegionalPose> {
        if ![to.x, to.y, to.z].into_iter().all(f64::is_finite) || from == to && movement.is_none() {
            return None;
        }
        let _native = server.plugin_manager.try_without_native_code()?;
        let entity = self.get_entity();
        let world = self.world();
        let origin = entity.chunk_pos.load();
        let owner = world.region_layout.load().owner(origin)?;
        let owns = |chunk| {
            let layout = world.region_layout.load();
            layout.owner(chunk) == Some(owner)
                && layout
                    .chunks(owner)
                    .is_some_and(|live| Arc::ptr_eq(live, extent))
        };
        let bounds_owner = entity.bounding_box.index.try_write().ok()?;
        if !std::ptr::eq(bounds_owner.as_ptr(), Arc::as_ptr(&world.entity_index))
            || (movement.is_some() && entity.pose.load() != EntityPose::Standing)
        {
            return None;
        }
        let owns_player = || {
            self.can_simulate_in(&world)
                && !entity.is_removed()
                && entity.pos.load() == from
                && entity.chunk_pos.load() == origin
                && owns(origin)
        };
        let commit_look = |movement| {
            let rotation_changed = self.look_changed(movement);
            self.apply_look(movement);
            rotation_changed
        };
        if from == to {
            return self.try_commit_stationary_pose(
                &world,
                movement.filter(|_| owns_player())?,
                stationary_action,
            );
        }
        let bounds =
            Entity::make_bounding_box(entity.entity_type, to, &entity.entity_dimension.load());
        let swept = entity.bounding_box.load().minmax(&bounds);
        let destination = BlockPos::floored_v(to);
        let mut first = BlockPos::floored_v(swept.min);
        let last = swept.max_block_pos();
        let floor = movement
            .filter(|input| input.on_ground)
            .map(|_| from.y.round() as i32 - 1);
        if let Some(floor) = floor {
            if (from.y - f64::from(floor + 1)).abs() > 0.000_02 {
                return None;
            }
            first.0.y = floor;
        }
        let can_finish_grounded_move = floor.is_some() && from.y == to.y;
        // Reuse the normal position fields without reacquiring the pinned chunk or index.
        world
            .level
            .try_with_regional_path(
                first,
                last,
                owns,
                |read| {
                    (movement.is_none() || clear_movement_path(first, last, floor, read)).then(|| {
                        let grounded_move = can_finish_grounded_move && read(destination).is_some_and(|id| {
                            !id.to_block().has_tag(&sculith_data::tag::Block::MINECRAFT_CLIMBABLE)
                        });
                        (destination, grounded_move)
                    })
                },
                |grounded_move, biome| {
                    world.entity_index.try_move_regional_player(
                        &world,
                        self,
                        bounds,
                        movement.map(|_| swept.expand(1.0, 0.5, 1.0)),
                        || {
                            if !owns_player() {
                                return None;
                            }
                            entity.set_pos_with(
                                to,
                                || entity.bounding_box.value.store(bounds),
                                |_| biome,
                            );
                            Some(RegionalPose {
                                rotation_changed: movement.is_some_and(commit_look),
                                stationary_settled: false,
                                grounded_move,
                            })
                        },
                    )
                },
            )
            .flatten()
            .inspect(|_| {
                tracing::trace!(player = %self.gameprofile.name, region = owner, position = ?to, "Committed player position in its region");
            })
    }

    fn try_commit_stationary_pose(
        &self,
        world: &World,
        movement: ClientMove,
        action: Option<impl FnOnce() -> Option<()>>,
    ) -> Option<RegionalPose> {
        let rotation_changed = self.look_changed(movement);
        let entity = self.get_entity();
        let stationary_settled = movement.on_ground
            && self.has_settled_ground_contact()
            && entity.movement.load() == Vector3::default()
            && entity.move_dist.load() <= entity.next_step.load()
            && matches!(
                world.level.loaded_chunks.try_get(&entity.chunk_pos.load()),
                TryResult::Present(_)
            );
        if let Some(commit) = action {
            // An inventory action can finish here only when no pose packet or
            // other movement effect needs a second owner to finish the input.
            if rotation_changed || !stationary_settled {
                return None;
            }
            commit()?;
        } else if !rotation_changed && !stationary_settled {
            return None;
        }
        self.apply_look(movement);
        Some(RegionalPose {
            rotation_changed,
            stationary_settled,
            grounded_move: false,
        })
    }

    fn has_settled_ground_contact(&self) -> bool {
        let entity = self.get_entity();
        entity.on_ground.load(Ordering::Relaxed)
            && !entity.horizontal_collision.load(Ordering::Relaxed)
            && self.living_entity.fall_distance.load() == 0.0
            && !self.living_entity.is_in_post_impulse_grace_time()
            && !self
                .living_entity
                .is_ignoring_fall_damage_from_current_impulse()
    }

    fn look_changed(&self, requested: ClientMove) -> bool {
        let entity = self.get_entity();
        requested
            .yaw
            .is_some_and(|yaw| (wrap_degrees(yaw) % 360.0 - entity.yaw.load()).abs() > f32::EPSILON)
            || requested.pitch.is_some_and(|pitch| {
                (wrap_degrees(pitch).clamp(-90.0, 90.0) - entity.pitch.load()).abs() > f32::EPSILON
            })
            || requested.head_yaw.is_some_and(|head_yaw| {
                (wrap_degrees(head_yaw) % 360.0 - entity.head_yaw.load()).abs() > f32::EPSILON
            })
    }

    /// Look without position: teleport pending, movement locked or riding.
    fn apply_and_broadcast_look(&self, requested: ClientMove) {
        let rot_changed = self.look_changed(requested);
        self.apply_look(requested);
        if rot_changed {
            let entity = self.get_entity();
            let pos = entity.pos.load();
            let on_ground = entity.on_ground.load(Ordering::Relaxed);
            self.broadcast_client_move(pos, pos, on_ground, false, true, MovePublication::Delta);
        }
    }

    fn apply_look(&self, requested: ClientMove) {
        let entity = self.get_entity();
        let head_yaw = requested.head_yaw.map(|yaw| wrap_degrees(yaw) % 360.0);
        if requested.yaw.is_some() || requested.pitch.is_some() {
            let yaw = requested
                .yaw
                .map_or_else(|| entity.yaw.load(), |yaw| wrap_degrees(yaw) % 360.0);
            let pitch = requested
                .pitch
                .map_or_else(|| entity.pitch.load(), wrap_degrees);
            entity.set_rotation_with_head(yaw, pitch, head_yaw.unwrap_or(yaw));
        } else if let Some(head_yaw) = head_yaw {
            entity.head_yaw.store(head_yaw);
        }
    }

    fn kick_invalid_movement(&self) {
        self.client.try_kick(
            DisconnectReason::Kicked,
            &TextComponent::translate_cross(
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_PLAYER_MOVEMENT,
                [],
            ),
        );
    }

    fn absolute_position_packet(
        &self,
        pos: Vector3<f64>,
        on_ground: bool,
    ) -> impl ClientPacket + Sync + use<> {
        let entity = self.get_entity();
        CEntityPositionSync::new(
            entity.entity_id.into(),
            pos,
            Vector3::default(),
            entity.yaw.load(),
            entity.pitch.load(),
            on_ground,
        )
        .with_head_yaw(entity.head_yaw.load())
    }

    fn head_rotation_packet(&self) -> CHeadRot {
        let entity = self.get_entity();
        CHeadRot::new(
            entity.entity_id.into(),
            Self::packed_rot(entity.head_yaw.load()),
        )
    }

    fn rotation_packet(&self, on_ground: bool) -> CUpdateEntityRot {
        let entity = self.get_entity();
        CUpdateEntityRot::new(
            entity.entity_id.into(),
            Self::packed_rot(entity.yaw.load()),
            Self::packed_rot(entity.pitch.load()),
            on_ground,
        )
    }

    pub(super) fn publish_player_teleport(&self, position: Vector3<f64>) {
        self.broadcast_absolute_move(
            &self.world(),
            position,
            self.get_entity().on_ground.load(Ordering::Relaxed),
            true,
            Some(&self.head_rotation_packet()),
            None,
        );
    }

    fn broadcast_absolute_move(
        &self,
        world: &World,
        pos: Vector3<f64>,
        on_ground: bool,
        long_move: bool,
        head: Option<&CHeadRot>,
        received: Option<&FxHashSet<i32>>,
    ) {
        let entity = self.get_entity();
        let outstanding =
            |viewer: &Self| received.is_none_or(|ids| !ids.contains(&viewer.entity_id()));
        let mode = if long_move {
            CMovePlayer::MODE_TELEPORT
        } else {
            CMovePlayer::MODE_NORMAL
        };
        let java_move = self.absolute_position_packet(pos, on_ground);
        let bedrock_move = self.bedrock_move_packet(mode, on_ground, 0);
        match (received.is_some(), head) {
            (true, Some(head)) => {
                world.send_to_tracking_players_filtered_editioned_with_java_followup(
                    entity,
                    &java_move,
                    head,
                    &bedrock_move,
                    outstanding,
                );
            }
            (true, None) => {
                world.send_to_tracking_players_filtered_editioned(
                    entity,
                    &java_move,
                    &bedrock_move,
                    outstanding,
                );
            }
            (false, Some(head)) => {
                world.send_to_tracking_players_editioned_with_java_followup(
                    entity,
                    &java_move,
                    head,
                    &bedrock_move,
                );
            }
            (false, None) => {
                world.send_to_tracking_players_editioned(entity, &java_move, &bedrock_move);
            }
        }
        // Bedrock ignores head yaw on teleport -> a normal move re-asserts it
        if long_move {
            world.send_to_tracking_players_bedrock(
                entity,
                &self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
            );
        }
    }

    /// Sends the steps that viewers have missed as one. `false` if there were none.
    pub(crate) fn show_missed_steps(&self) -> bool {
        let Some(missed) = self.missed_steps.take() else {
            return false;
        };
        let entity = self.get_entity();
        self.broadcast_absolute_move(
            &entity.world.load_full(),
            entity.pos.load(),
            entity.on_ground.load(Ordering::Relaxed),
            false,
            (missed == MissedSteps::Turned)
                .then(|| self.head_rotation_packet())
                .as_ref(),
            None,
        );
        true
    }

    fn broadcast_client_move(
        &self,
        last_pos: Vector3<f64>,
        pos: Vector3<f64>,
        on_ground: bool,
        pos_changed: bool,
        rot_changed: bool,
        publication: MovePublication<'_>,
    ) {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        let entity_id = entity.entity_id;
        let missed = self.missed_steps.take();
        let received = match publication {
            MovePublication::Committed(committed) if missed.is_none() => {
                committed.received.as_deref()
            }
            _ => None,
        };
        let outstanding =
            |viewer: &Self| received.is_none_or(|ids| !ids.contains(&viewer.entity_id()));

        let rot_changed = rot_changed || missed == Some(MissedSteps::Turned);
        if received.is_none() && world.step_pacing.withholds() {
            let missed = if rot_changed {
                MissedSteps::Turned
            } else {
                MissedSteps::Moved
            };
            self.missed_steps.store(Some(missed));
            return;
        }
        // Viewers do not know `last_pos` after missed steps.
        let pos_changed = pos_changed || missed.is_some();
        let long_move = (pos - last_pos).length_squared() >= 64.0;
        let relative = match publication {
            MovePublication::Delta if pos_changed && !long_move && missed.is_none() => {
                java_delta(last_pos, pos)
            }
            _ => None,
        };
        let head = rot_changed.then(|| self.head_rotation_packet());
        if pos_changed && relative.is_none() {
            self.broadcast_absolute_move(
                &world,
                pos,
                on_ground,
                long_move,
                head.as_ref(),
                received,
            );
        } else if let (Some(offset), Some(head)) = (relative, head.as_ref()) {
            let java_move = CUpdateEntityPosRot::new(
                entity_id.into(),
                offset,
                Self::packed_rot(entity.yaw.load()),
                Self::packed_rot(entity.pitch.load()),
                on_ground,
            );
            let bedrock_move = self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0);
            world.send_to_tracking_players_editioned_with_java_followup(
                entity,
                &java_move,
                head,
                &bedrock_move,
            );
        } else if let Some(offset) = relative {
            world.send_to_tracking_players_editioned(
                entity,
                &CUpdateEntityPos::new(entity_id.into(), offset, on_ground),
                &self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
            );
        } else if let Some(head) = head.as_ref() {
            let java = self.rotation_packet(on_ground);
            let bedrock = self.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0);
            if received.is_some() {
                world.send_to_tracking_players_filtered_editioned_with_java_followup(
                    entity,
                    &java,
                    head,
                    &bedrock,
                    outstanding,
                );
            } else {
                world.send_to_tracking_players_editioned_with_java_followup(
                    entity, &java, head, &bedrock,
                );
            }
        }
    }
}

fn move_distance_cm(from: Vector3<f64>, to: Vector3<f64>) -> i32 {
    (from.squared_distance_to_vec(&to).sqrt() * 100.0) as i32
}

fn clear_movement_path(
    first: BlockPos,
    last: BlockPos,
    floor: Option<i32>,
    read: &dyn Fn(BlockPos) -> Option<BlockStateId>,
) -> bool {
    for x in first.0.x..=last.0.x {
        for z in first.0.z..=last.0.z {
            for y in first.0.y..=last.0.y {
                let Some(id) = read(BlockPos::new(x, y, z)) else {
                    return false;
                };
                let state = id.to_state();
                if if floor == Some(y) {
                    !state.is_full_cube()
                        || World::get_fluid_from_state_id(id).id
                            != sculith_data::fluid::Fluid::EMPTY.id
                } else {
                    !state.is_air()
                } {
                    return false;
                }
            }
        }
    }
    true
}

fn dismount_if_riding(entity: &crate::entity::Entity) {
    if let Some(vehicle) = entity.get_vehicle() {
        vehicle.get_entity().remove_passenger(entity.entity_id);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use bytes::Bytes;
    use sculith_data::packet::CURRENT_MC_VERSION;

    use super::{Player, PlayerInput, PlayerInputEvent, PlayerToggleSneakEvent, Server, World};
    use crate::entity::EntityBase;
    use crate::net::bedrock::{BedrockClient, mixed_block_session, play_input_session};
    use crate::net::java::JavaClient;
    use crate::plugin::{BoxFuture, EventHandler, EventPriority};

    struct InputObserver(mpsc::Sender<(Arc<Player>, String, bool)>);

    #[test]
    fn java_walk_deltas_stay_on_the_receiver_grid() -> Result<(), &'static str> {
        use sculith_util::math::vector3::Vector3;

        let start = Vector3::new(-29_990_000.5, -60.0, 1280.5);
        let mut prev = start;
        let mut total = [0i64; 3];
        for step in 1..=1800 {
            let distance = f64::from(step) * 0.2158;
            let next = start + Vector3::new(distance, 0.0, -distance);
            let delta = super::java_delta(prev, next).ok_or("walking step out of range")?;
            total[0] += i64::from(delta.x);
            total[1] += i64::from(delta.y);
            total[2] += i64::from(delta.z);
            let positive = (distance * 4096.0).round() as i64;
            assert_eq!(total, [positive, 0, -positive]);
            prev = next;
        }
        Ok(())
    }

    #[test]
    fn java_walk_falls_back_when_rounding_would_overflow_a_short() {
        use sculith_util::math::vector3::Vector3;

        let start = Vector3::new(0.0, 0.0, 0.0);
        let end = Vector3::new(7.999_99, 0.0, 0.0);
        assert_eq!(super::java_delta(start, end), None);
        assert_eq!(
            super::java_delta(end, start),
            Some(Vector3::new(i16::MIN, 0, 0))
        );
    }

    impl EventHandler<PlayerInputEvent> for InputObserver {
        fn handle<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a PlayerInputEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                assert!(
                    self.0
                        .send((event.player.clone(), event.input.clone(), event.cancelled))
                        .is_ok()
                );
            })
        }
    }

    impl EventHandler<PlayerToggleSneakEvent> for InputObserver {}

    struct CancelPlayerInput;

    impl EventHandler<PlayerInputEvent> for CancelPlayerInput {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PlayerInputEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event.input.push('!');
                event.cancelled = true;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn player_input_event_respects_listener_presence_and_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let manager = &server.plugin_manager;

        let mut created = false;
        let mut create_event = || {
            created = true;
            PlayerInputEvent::new(player.clone(), "0".into())
        };
        assert!(
            manager
                .fire_blocking_lazy(&server, &mut create_event)
                .is_none()
        );

        let (sender, observed) = mpsc::channel();
        let observer = Arc::new(InputObserver(sender));
        manager.register::<PlayerToggleSneakEvent, _>(
            observer.clone(),
            EventPriority::Normal,
            false,
        );
        assert!(
            manager
                .fire_blocking_lazy(&server, &mut create_event)
                .is_none()
        );
        assert!(!created);

        player.apply_client_input(&server, PlayerInput::SNEAK.bits());
        assert_eq!(player.player_input().bits(), PlayerInput::SNEAK.bits());
        assert!(player.get_entity().is_sneaking());

        manager.register::<PlayerInputEvent, _>(observer, EventPriority::Normal, false);
        player.apply_client_input(&server, PlayerInput::FORWARD.bits());
        let (actor, descriptor, cancelled) = observed.try_recv()?;
        assert!(Arc::ptr_eq(&actor, &player));
        assert_eq!(descriptor, "1");
        assert!(!cancelled);
        assert_eq!(player.player_input().bits(), PlayerInput::FORWARD.bits());
        assert!(!player.get_entity().is_sneaking());

        manager.register::<PlayerInputEvent, _>(
            Arc::new(CancelPlayerInput),
            EventPriority::Normal,
            true,
        );
        player.apply_client_input(&server, PlayerInput::SNEAK.bits());
        let (actor, descriptor, cancelled) = observed.try_recv()?;
        assert!(Arc::ptr_eq(&actor, &player));
        assert_eq!(descriptor, "100000!");
        assert!(cancelled);
        assert!(observed.try_recv().is_err());
        assert_eq!(player.player_input().bits(), PlayerInput::FORWARD.bits());
        assert!(!player.get_entity().is_sneaking());

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn absolute_pose_preserves_bedrock_look_for_java_viewers()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_protocol::ClientPacket;
        use sculith_util::version::JavaMinecraftVersion;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        player.apply_look(super::ClientMove {
            position: None,
            yaw: Some(45.0),
            pitch: Some(-15.0),
            head_yaw: Some(-75.0),
            on_ground: true,
            horizontal_collision: false,
        });
        let pose = player.absolute_position_packet(player.position(), true);
        player.get_entity().head_yaw.store(10.0);
        let mut suffix = Vec::new();
        for angle in [45.0f32, -15.0, -75.0] {
            suffix.extend_from_slice(&angle.to_be_bytes());
        }
        suffix.push(1);
        for version in [JavaMinecraftVersion::V_26_4, JavaMinecraftVersion::V_26_4_1] {
            assert!(pose.serialize_packet(&version)?.ends_with(&suffix));
        }
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    struct TeleportPackets(mpsc::Sender<(uuid::Uuid, i32, bytes::Bytes)>);

    impl EventHandler<crate::plugin::server::packet::PacketSentEvent> for TeleportPackets {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::server::packet::PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let _ = self.0.send((
                    event.player.gameprofile.id,
                    event.packet_id,
                    event.payload.clone(),
                ));
            })
        }
    }

    struct CancelTeleport;

    impl EventHandler<crate::plugin::player::player_teleport::PlayerTeleportEvent> for CancelTeleport {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::player::player_teleport::PlayerTeleportEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event.cancelled = true;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn teleport_updates_paired_viewers_before_destination_chunks_arrive()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::num::NonZeroU8;
        use std::sync::atomic::Ordering::Relaxed;

        use sculith_protocol::ConnectionState;
        use sculith_protocol::bedrock::client::CMovePlayer;
        use sculith_protocol::ser::NetworkReadExt;
        use sculith_util::math::vector2::Vector2;
        use sculith_util::math::vector3::Vector3;
        use sculith_world::cylindrical_chunk_iterator::Cylindrical;

        use crate::net::bedrock::mixed_block_session;

        for java_moves in [false, true] {
            let directory = tempfile::tempdir()?;
            let (server, world, [bedrock, java], bedrock_client) =
                mixed_block_session(&directory).await;
            let java_client = java.client.java().ok_or("missing Java client")?;
            java_client.connection_state.store(ConnectionState::Play);
            java_client.set_player(java.clone());
            bedrock_client.player.store(Arc::new(Some(bedrock.clone())));

            let from = Vector2::new(0, 0);
            let radius = NonZeroU8::new(4).ok_or("missing view radius")?;
            for viewer in [&bedrock, &java] {
                viewer.watched_section.store(Cylindrical::new(from, radius));
                viewer
                    .chunk_sender
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_sent_out_of_band(from);
            }
            for actor in [&bedrock, &java] {
                world
                    .entity_tracker
                    .add_entity(&(actor.clone() as Arc<dyn EntityBase>), &world);
            }

            let (tx, rx) = mpsc::channel();
            server.plugin_manager.register(
                Arc::new(TeleportPackets(tx)),
                EventPriority::Normal,
                true,
            );
            let (actor, viewer) = if java_moves {
                (&java, &bedrock)
            } else {
                (&bedrock, &java)
            };
            let destination = Vector3::new(1280.5, 100.0, -1280.5);
            actor.teleport(destination, Some(45.0), Some(15.0), world.clone());
            assert_eq!(actor.position(), destination);
            viewer.client.packets_seen().await;
            let sent: Vec<_> = rx
                .try_iter()
                .filter(|event| event.0 == viewer.gameprofile.id)
                .collect();
            let on_ground = actor.get_entity().on_ground.load(Relaxed);
            let expected = if java_moves {
                bedrock_client.serialize_packet(&actor.bedrock_move_packet(
                    CMovePlayer::MODE_TELEPORT,
                    on_ground,
                    0,
                ))?
            } else {
                java_client
                    .serialize_packet(&actor.absolute_position_packet(destination, on_ground))?
            };
            let mut payload = expected.as_ref();
            let id = payload.get_var_int()?.0;
            assert!(
                sent.iter()
                    .any(|(_, packet, body)| *packet == id && body.as_ref() == payload),
                "missing position for paired viewer, java_moves={java_moves}"
            );

            server
                .plugin_manager
                .register(Arc::new(CancelTeleport), EventPriority::Normal, true);
            actor.teleport(Vector3::new(8.5, 100.0, 8.5), None, None, world.clone());
            assert_eq!(actor.position(), destination);
            viewer.client.packets_seen().await;
            assert!(
                !rx.try_iter()
                    .any(|(uuid, packet, _)| uuid == viewer.gameprofile.id && packet == id)
            );

            java_client.clear_player();
            bedrock_client.player.store(Arc::new(None));
            world.players.store(Arc::default());
            bedrock_client.close().await;
            world.level.shutdown().await;
        }
        Ok(())
    }

    /// The name of the receiver, the ID and the payload.
    type SentPacket = (String, i32, Bytes);

    #[derive(Clone, Default)]
    struct PacketObserver(Arc<std::sync::Mutex<Vec<SentPacket>>>);

    impl PacketObserver {
        fn take(&self) -> Vec<SentPacket> {
            std::mem::take(
                &mut *self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        }
    }

    impl EventHandler<crate::plugin::server::packet::PacketSentEvent> for PacketObserver {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut crate::plugin::server::packet::PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if let Ok(mut guard) = self.0.lock() {
                    guard.push((
                        event.player.gameprofile.name.clone(),
                        event.packet_id,
                        event.payload.clone(),
                    ));
                }
            })
        }
    }

    fn test_move(x: f64, yaw: f32, pitch: f32) -> super::ClientMove {
        super::ClientMove {
            position: Some(sculith_util::math::vector3::Vector3::new(x, 100.0, 10.5)),
            yaw: Some(yaw),
            pitch: Some(pitch),
            head_yaw: Some(yaw),
            on_ground: true,
            horizontal_collision: false,
        }
    }

    /// A Bedrock and a Java player who see each other.
    type FacingPlayers = (
        Arc<Server>,
        Arc<World>,
        [Arc<Player>; 2],
        Arc<BedrockClient>,
    );

    async fn facing_players(
        directory: &tempfile::TempDir,
    ) -> Result<FacingPlayers, Box<dyn std::error::Error>> {
        use std::num::NonZeroU8;

        use sculith_protocol::ConnectionState;
        use sculith_util::math::vector2::Vector2;
        use sculith_world::cylindrical_chunk_iterator::Cylindrical;

        let (server, world, [bedrock, java], bedrock_client) = mixed_block_session(directory).await;
        let java_client = java.client.java().ok_or("expected Java viewer")?;
        java_client.connection_state.store(ConnectionState::Play);
        java_client.set_player(java.clone());
        bedrock_client.player.store(Arc::new(Some(bedrock.clone())));

        let chunk = Vector2::new(0, 0);
        let radius = NonZeroU8::new(4).ok_or("invalid fixture view radius")?;
        for viewer in [&bedrock, &java] {
            viewer
                .watched_section
                .store(Cylindrical::new(chunk, radius));
            viewer
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_sent_out_of_band(chunk);
        }
        let bedrock_base: Arc<dyn EntityBase> = bedrock.clone();
        let java_base: Arc<dyn EntityBase> = java.clone();
        world.entity_tracker.add_entity(&bedrock_base, &world);
        world.entity_tracker.add_entity(&java_base, &world);
        Ok((server, world, [bedrock, java], bedrock_client))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broadcast_client_move_fuses_java_head_rotation_and_keeps_packet_sent_events()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering::Relaxed;

        use sculith_protocol::MultiVersionJavaPacket;
        use sculith_protocol::bedrock::client::CMovePlayer;
        use sculith_protocol::java::client::play::{CHeadRot, CUpdateEntityPosRot};
        use sculith_util::math::vector3::Vector3;

        let directory = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) = facing_players(&directory).await?;
        let java_client = java.client.java().ok_or("expected Java viewer")?;

        let expected_java = JavaClient::serialize_packet_for_version(
            &CUpdateEntityPosRot::new(
                bedrock.entity_id().into(),
                Vector3::new(0, 0, 0),
                0,
                0,
                true,
            ),
            CURRENT_MC_VERSION,
        )?
        .len()
            + JavaClient::serialize_packet_for_version(
                &CHeadRot::new(bedrock.entity_id().into(), 0),
                CURRENT_MC_VERSION,
            )?
            .len();
        let expected_bedrock = bedrock_client
            .serialize_packet(&java.bedrock_move_packet(CMovePlayer::MODE_NORMAL, true, 0))?
            .len();

        let java_before = java_client.pending_bytes.load(Relaxed);
        bedrock.apply_client_move_for(&server, test_move(10.0, 45.0, 10.0));
        assert_eq!(
            java_client.pending_bytes.load(Relaxed) - java_before,
            expected_java
        );

        let bedrock_before = bedrock_client.pending_bytes.load(Relaxed);
        java.apply_client_move_for(&server, test_move(13.0, 90.0, 5.0));
        assert_eq!(
            bedrock_client.pending_bytes.load(Relaxed) - bedrock_before,
            expected_bedrock
        );

        let observer = PacketObserver::default();
        server
            .plugin_manager
            .register(Arc::new(observer.clone()), EventPriority::Normal, true);
        bedrock.apply_client_move_for(&server, test_move(10.25, 90.0, 15.0));
        java_client.packets_seen().await;
        let events = observer.take();
        for packet in [
            CUpdateEntityPosRot::to_id(CURRENT_MC_VERSION),
            CHeadRot::to_id(CURRENT_MC_VERSION),
        ] {
            assert!(
                events
                    .iter()
                    .any(|(viewer, id, _)| *viewer == java.gameprofile.name && *id == packet)
            );
        }

        java_client.clear_player();
        bedrock_client.player.store(Arc::new(None));
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn viewers_get_the_steps_they_missed_as_one_position()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering::Relaxed;

        use sculith_data::bedrock_packet::MOVE_PLAYER;
        use sculith_protocol::bedrock::client::CMovePlayer;
        use sculith_protocol::java::client::play::{
            CEntityPositionSync, CHeadRot, CUpdateEntityPos, CUpdateEntityPosRot, CUpdateEntityRot,
        };
        use sculith_protocol::{ClientPacket, MultiVersionJavaPacket, ser::NetworkReadExt};
        use sculith_util::math::vector3::Vector3;

        fn payload(packet: &impl ClientPacket) -> Result<Bytes, Box<dyn std::error::Error>> {
            let frame = JavaClient::serialize_packet_for_version(packet, CURRENT_MC_VERSION)?;
            let mut data = frame.as_ref();
            data.get_var_int()?;
            Ok(frame.slice_ref(data))
        }

        let directory = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) = facing_players(&directory).await?;
        let java_client = java.client.java().ok_or("expected Java viewer")?;
        let observer = PacketObserver::default();
        let manager = &server.plugin_manager;
        manager.register(Arc::new(observer.clone()), EventPriority::Normal, true);

        let moves = [
            CEntityPositionSync::to_id(CURRENT_MC_VERSION),
            CHeadRot::to_id(CURRENT_MC_VERSION),
            CUpdateEntityPos::to_id(CURRENT_MC_VERSION),
            CUpdateEntityPosRot::to_id(CURRENT_MC_VERSION),
            CUpdateEntityRot::to_id(CURRENT_MC_VERSION),
        ];
        let seen = async || {
            world.packets_seen().await;
            let mut packets = observer.take();
            packets.retain(|(viewer, id, _)| {
                if *viewer == java.gameprofile.name {
                    moves.contains(id)
                } else {
                    *id == MOVE_PLAYER
                }
            });
            // The connections of both viewers run on their own.
            packets.sort_by_key(|(viewer, ..)| *viewer != java.gameprofile.name);
            packets
        };

        let to_java =
            |index: usize, payload| (java.gameprofile.name.clone(), moves[index], payload);

        // Far behind, so only one of the two players gets a turn per tick.
        let players = [bedrock.clone(), java.clone()];
        let tick = || world.process_player_packets(&players, None, true, None);
        manager.sent_packets.waiting.store(1 << 20, Relaxed);
        world.step_pacing.begin(&manager.sent_packets);
        for x in [10.0, 10.25, 10.5] {
            bedrock.apply_client_move_for(&server, test_move(x, 45.0, 10.0));
            java.apply_client_move_for(&server, test_move(x + 3.0, 0.0, 0.0));
        }
        assert!(seen().await.is_empty());
        tick();
        let position = |x| Vector3::new(x, 100.0, 10.5);
        let absolute = payload(&bedrock.absolute_position_packet(position(10.5), true))?;
        let head = payload(&bedrock.head_rotation_packet())?;
        assert_eq!(seen().await, [to_java(0, absolute), to_java(1, head)]);
        tick();
        let java_move = java.bedrock_move_packet(CMovePlayer::MODE_NORMAL, true, 0);
        let java_move = bedrock_client.serialize_packet(&java_move)?.slice(1..);
        let to_bedrock = (bedrock.gameprofile.name.clone(), MOVE_PLAYER, java_move);
        assert_eq!(seen().await, [to_bedrock]);

        // Viewers know the position now, so the next step is relative to it again.
        manager.sent_packets.waiting.store(0, Relaxed);
        tick();
        let step =
            CUpdateEntityPos::new(bedrock.entity_id().into(), Vector3::new(1024, 0, 0), true);
        bedrock.apply_client_move_for(&server, test_move(10.75, 45.0, 10.0));
        assert_eq!(seen().await, [to_java(2, payload(&step)?)]);

        // The player missed the last turn, for instance in a change of worlds.
        manager.sent_packets.waiting.store(1 << 20, Relaxed);
        world.step_pacing.begin(&manager.sent_packets);
        bedrock.apply_client_move_for(&server, test_move(11.0, 45.0, 10.0));
        world
            .step_pacing
            .take_turns(&manager.sent_packets, 0, |_| false);
        bedrock.apply_client_move_for(&server, test_move(11.25, 45.0, 10.0));
        let absolute = payload(&bedrock.absolute_position_packet(position(11.25), true))?;
        assert_eq!(seen().await, [to_java(0, absolute)]);

        java_client.clear_player();
        bedrock_client.player.store(Arc::new(None));
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    /// In a crowd everybody is pushed all the time, and everybody around gets to know.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn viewers_get_pushes_once_plugins_have_caught_up()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::Ordering::Relaxed;

        use sculith_data::packet::clientbound::play::SET_ENTITY_MOTION;
        use sculith_util::math::vector3::Vector3;

        let directory = tempfile::tempdir()?;
        let (server, world, [bedrock, java], bedrock_client) = facing_players(&directory).await?;
        let java_client = java.client.java().ok_or("expected Java viewer")?;
        let observer = PacketObserver::default();
        let manager = &server.plugin_manager;
        manager.register(Arc::new(observer.clone()), EventPriority::Normal, true);
        let motion = SET_ENTITY_MOTION.to_id(CURRENT_MC_VERSION);
        let sent = async || {
            bedrock.send_velocity_changes();
            world.packets_seen().await;
            let packets = observer.take();
            let to_java = |viewer: &str| viewer == java.gameprofile.name;
            packets
                .iter()
                .filter(|(viewer, id, _)| to_java(viewer) && *id == motion)
                .count()
        };
        let entity = bedrock.get_entity();
        let push = |x| {
            entity.velocity.store(Vector3::new(x, 0.0, 0.0));
            entity.velocity_dirty.store(true, Relaxed);
        };

        push(0.25);
        assert_eq!(sent().await, 1);
        manager.sent_packets.waiting.store(1 << 20, Relaxed);
        world.step_pacing.begin(&manager.sent_packets);
        push(0.5);
        assert_eq!(sent().await, 0);
        // A blow has to show at once.
        entity.mark_hurt();
        assert_eq!(sent().await, 1);
        push(0.75);
        assert_eq!(sent().await, 0);
        manager.sent_packets.waiting.store(0, Relaxed);
        world.process_player_packets(&[bedrock.clone(), java.clone()], None, true, None);
        assert_eq!(sent().await, 1);

        java_client.clear_player();
        bedrock_client.player.store(Arc::new(None));
        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

//! Track unsupported flight in simulation ticks, independently of packet rate.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering::Relaxed};

use sculith_data::{effect::StatusEffect, translation};
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
use sculith_util::text::TextComponent;

use super::Player;
use crate::{entity::EntityBase, net::DisconnectReason, server::Server, world::World};

// A stationary Java player normally sends a position every 20 ticks. A network
// pause must not keep advancing a flight timer from a single old position.
const REPORT_GRACE: i32 = 40;
const NORMAL_LIMIT: u32 = 80;

pub(super) struct FlightTime {
    last_report: AtomicI32,
    last_height: AtomicCell<f64>,
    ticks: AtomicU32,
}

impl FlightTime {
    pub(super) const fn new() -> Self {
        Self {
            last_report: AtomicI32::new(-REPORT_GRACE - 1),
            last_height: AtomicCell::new(0.0),
            ticks: AtomicU32::new(0),
        }
    }

    fn recent(&self, tick: i32) -> bool {
        (0..=REPORT_GRACE).contains(&tick.wrapping_sub(self.last_report.load(Relaxed)))
    }

    // A spawn or a server teleport alone never starts the timer.
    pub(super) fn report(&self, tick: i32, moved: bool) {
        if moved || self.recent(tick) {
            self.last_report.store(tick, Relaxed);
        }
    }

    pub(super) fn reset(&self, tick: i32) {
        self.last_report
            .store(tick.wrapping_sub(REPORT_GRACE + 1), Relaxed);
        self.ticks.store(0, Relaxed);
    }
}

fn flight_limit(gravity: f64) -> u32 {
    // As in Java's getMaximumFlyingTicks, reduced gravity lengthens jumps.
    if gravity < 1.0e-5 {
        return u32::MAX;
    }
    (f64::from(NORMAL_LIMIT) * (0.08 / gravity).max(1.0)).ceil() as u32
}

fn open_air(world: &World, bounds: BoundingBox) -> bool {
    let min = bounds.min_block_pos();
    let max = bounds.max_block_pos();
    world.has_chunks_at(min.0.x, min.0.z, max.0.x, max.0.z)
        && world
            .for_each_non_air_block_in_box(min, max, |_, _| ControlFlow::Break(()))
            .is_continue()
}

impl Player {
    fn may_check_flight(&self, server: &Server) -> bool {
        let living = &self.living_entity;
        let entity = self.get_entity();
        self.has_client_loaded()
            && !self.is_creative()
            && !self.is_spectator()
            && !self.is_sleeping()
            && !self.is_movement_locked()
            && !server.management_hub.settings.allow_flight.load(Relaxed)
            && living.is_alive()
            && !entity.has_vehicle()
            && !entity.is_fall_flying()
            && !entity.has_no_gravity()
            && !entity.is_in_liquid()
            && !living.climbing.load(Relaxed)
            && !living.is_auto_spin_attack()
            && !living.is_in_post_impulse_grace_time()
    }

    fn unsupported_flight(&self, server: &Server, bounds: BoundingBox) -> bool {
        if !self.may_check_flight(server) {
            return false;
        }
        let world = self.world();
        // Check the usual support under the centre first. The on-ground bit is
        // input, and cannot establish contact with a surface by itself.
        let mut feet = self.get_entity().pos.load();
        feet.y = bounds.min.y;
        if world
            .get_block_state_if_loaded(&BlockPos::floored_v(feet))
            .is_some_and(|state| !state.is_air())
        {
            return false;
        }
        world.level_info.load().game_rules.player_movement_check
            && self.awaiting_teleport.try_lock().is_ok_and(|pending| pending.is_none())
            && self.abilities.try_lock().is_ok_and(|a| !a.allow_flying && !a.flying)
            && self.living_entity.try_has_effect(&StatusEffect::LEVITATION) == Some(false)
            && self.living_entity.try_has_effect(&StatusEffect::SLOW_FALLING) == Some(false)
            && open_air(&world, bounds)
            // A boat or a shulker can support a player even without a block below.
            && world.no_entity_collision(self, bounds)
    }

    fn flight_time_exceeded(&self, server: &Server) -> bool {
        let time = &self.flight_time;
        let entity = self.get_entity();
        let y = entity.pos.load().y;
        let dy = y - time.last_height.swap(y);
        let bounds = entity
            .bounding_box
            .load()
            .expand_all(0.0625)
            .expand_towards(0.0, -0.55, 0.0);
        if dy < -0.03125
            || !time.recent(self.tick_counter.load(Relaxed))
            || !self.unsupported_flight(server, bounds)
        {
            time.ticks.store(0, Relaxed);
            return false;
        }
        let ticks = time.ticks.fetch_add(1, Relaxed).wrapping_add(1);
        if ticks <= NORMAL_LIMIT || ticks <= flight_limit(self.living_entity.get_gravity()) {
            return false;
        }
        time.ticks.store(0, Relaxed);
        true
    }

    pub(super) fn tick_flight_time(&self, server: &Server) {
        if self.flight_time_exceeded(server) {
            self.kick(
                DisconnectReason::Kicked,
                &TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_DISCONNECT_FLYING,
                    translation::java::MULTIPLAYER_DISCONNECT_FLYING,
                    [],
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::player::{ClientMove, ClientMoveOutcome};
    use sculith_data::Block;
    use sculith_util::{GameMode, math::vector3::Vector3};
    use sculith_world::world::BlockFlags;

    #[test]
    fn gravity_and_position_silence_bound_the_flight_timer() {
        assert_eq!(flight_limit(0.16), 80);
        assert_eq!(flight_limit(0.08), 80);
        assert_eq!(flight_limit(0.04), 160);
        assert_eq!(flight_limit(0.0), u32::MAX);
        let time = FlightTime::new();
        time.report(0, false);
        assert!(!time.recent(0));
        time.report(15, true);
        time.report(35, false);
        assert!(time.recent(75));
        assert!(!time.recent(76));
        time.report(i32::MAX, true);
        assert!(time.recent(i32::MIN));
        time.reset(i32::MIN);
        assert!(!time.recent(i32::MIN));
    }

    fn check_flight_exemptions(player: &Player, server: &Server) {
        use crate::entity::r#type::from_type;
        use sculith_data::{entity::EntityType, potion::Effect};
        use std::sync::Arc;

        let entity = player.get_entity();
        let time = &player.flight_time;
        let check = |expected| {
            time.report(player.tick_counter.fetch_add(1, Relaxed), false);
            assert!(!player.flight_time_exceeded(server));
            assert_eq!(time.ticks.load(Relaxed), expected);
        };
        let setting = &server.management_hub.settings.allow_flight;
        setting.store(true, Relaxed);
        check(0);
        setting.store(false, Relaxed);
        check(1);
        player.set_movement_locked(true);
        check(0);
        player.set_movement_locked(false);
        check(1);
        player.living_entity.climbing.store(true, Relaxed);
        check(0);
        player.living_entity.climbing.store(false, Relaxed);
        check(1);
        player.set_allow_flight(true);
        check(0);
        player.set_allow_flight(false);
        check(1);
        entity.set_fall_flying(true);
        check(0);
        entity.set_fall_flying(false);
        check(1);
        entity.set_has_no_gravity(true);
        check(0);
        entity.set_has_no_gravity(false);
        check(1);
        let boat = from_type(
            &EntityType::OAK_BOAT,
            entity.pos.load(),
            &player.world(),
            uuid::Uuid::from_u128(1),
        );
        *entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(&boat));
        check(0);
        *entity
            .vehicle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        check(1);
        for effect_type in [&StatusEffect::LEVITATION, &StatusEffect::SLOW_FALLING] {
            player.living_entity.add_effect(Effect {
                effect_type,
                duration: 100,
                amplifier: 0,
                ambient: false,
                show_particles: false,
                show_icon: false,
                blend: false,
            });
            check(0);
            assert!(player.living_entity.remove_effect(effect_type));
            check(1);
        }
        player.gamemode.store(GameMode::Creative);
        check(0);
        player.gamemode.store(GameMode::Spectator);
        check(0);
        player.gamemode.store(GameMode::Adventure);
        check(1);
        player.gamemode.store(GameMode::Survival);
        entity.set_pos(Vector3::new(6.5, 159.8, 6.5));
        check(0);
        check(1);
        let _ = player.begin_teleport(entity.pos.load());
        assert_eq!(time.ticks.load(Relaxed), 0);
        assert!(!time.recent(player.tick_counter.load(Relaxed)));
        time.report(player.tick_counter.load(Relaxed), true);
        check(0);
        *player
            .awaiting_teleport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        check(1);
        entity.set_pos(Vector3::new(640.5, 159.8, 640.5));
        check(0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flight_time_counts_ticks_on_both_editions_and_resets_on_support()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, players, client) =
            crate::net::bedrock::mixed_content_session(&dir, "all").await;
        let support = BlockPos::new(6, 159, 6);
        let set = |block: &Block| {
            world.set_block_state(&support, block.default_state.id, BlockFlags::FORCE_STATE);
        };
        set(&Block::AIR);
        for player in &players {
            player.set_client_loaded(true);
            player.gamemode.store(GameMode::Survival);
            player.set_flying(false);
            player.set_allow_flight(false);
            *player
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            let entity = player.get_entity();
            entity.set_pos(Vector3::new(6.25, 160.0, 6.5));
            let pos = Vector3::new(6.5, 160.0, 6.5);
            let report = ClientMove {
                position: Some(pos),
                yaw: None,
                pitch: None,
                head_yaw: None,
                on_ground: false,
                horizontal_collision: false,
            };
            let advance = || {
                player.tick_counter.fetch_add(1, Relaxed);
                player.flight_time_exceeded(&server)
            };
            for _ in 0..4 {
                assert_eq!(
                    player.apply_client_move_for(&server, report),
                    ClientMoveOutcome::Applied
                );
            }
            assert_eq!(player.flight_time.ticks.load(Relaxed), 0);
            for t in 0..NORMAL_LIMIT {
                if t % 20 == 0 {
                    assert_eq!(
                        player.apply_client_move_for(&server, report),
                        ClientMoveOutcome::Applied
                    );
                }
                assert!(!advance());
            }
            assert!(advance());
            assert!(!advance());
            for support_block in [&Block::STONE, &Block::WATER] {
                set(support_block);
                assert!(!advance());
                assert_eq!(player.flight_time.ticks.load(Relaxed), 0);
                set(&Block::AIR);
                assert!(!advance());
                assert_eq!(player.flight_time.ticks.load(Relaxed), 1);
            }
            check_flight_exemptions(player, &server);
        }
        world.players.store(std::sync::Arc::default());
        players[1]
            .client
            .java()
            .ok_or("missing Java client")?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

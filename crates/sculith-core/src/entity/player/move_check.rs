//! Bounds on the positions a client reports for itself or for the vehicle it steers.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use sculith_data::{BlockId, BlockState};
use sculith_util::GameMode;
use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use super::Player;
use crate::entity::{Entity, EntityBase};
use crate::world::World;

const TICK: Duration = Duration::from_millis(50);
/// Vanilla `ServerGamePacketListenerImpl` limits, in squared blocks per tick.
const MAX_STEP_SQUARED: f64 = 100.0;
const MAX_GLIDING_STEP_SQUARED: f64 = 300.0;
const MAX_COUNTED_PACKETS: u32 = 5;
/// Moves which a stalled connection may deliver at once, one second's worth.
const MAX_STALLED_TICKS: u32 = 20;

const PROBE_STEP: f64 = 0.2;
const PROBE_HALF_WIDTH: f64 = 0.1;
/// Longer steps only pass the speed check while its game rule is off.
const MAX_SWEPT_DISTANCE: f64 = 32.0;

/// How far a client has moved within the current tick.
#[derive(Clone, Copy)]
pub(super) struct MoveBudget {
    started: Instant,
    origin: Vector3<f64>,
    last: Vector3<f64>,
    packets: u32,
    ticks: u32,
}

impl MoveBudget {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            origin: Vector3::default(),
            last: Vector3::default(),
            packets: 0,
            ticks: 1,
        }
    }

    /// Returns the budget after this step, or `None` when the step is too fast.
    fn after(
        mut self,
        now: Instant,
        from: Vector3<f64>,
        to: Vector3<f64>,
        max_step_squared: f64,
        server_velocity: Vector3<f64>,
    ) -> Option<Self> {
        let elapsed = now.saturating_duration_since(self.started);
        // The server moved the player when the last accepted step is not the current position.
        let relocated = self.last != from;
        if relocated || elapsed >= TICK {
            self.started = now;
            self.origin = from;
            self.packets = 0;
            self.ticks = if relocated {
                1
            } else {
                ((elapsed.as_millis() / TICK.as_millis()) as u32).clamp(1, MAX_STALLED_TICKS)
            };
        }
        self.packets += 1;
        self.last = to;

        let moved = (to - self.origin).length_squared();
        let burst = f64::from(self.packets.min(MAX_COUNTED_PACKETS));
        // Packets held back by a stall arrive together, yet each one covers its own tick.
        let caught_up = f64::from(self.packets.min(self.ticks));
        (moved - server_velocity.length_squared() <= max_step_squared * burst
            || moved <= max_step_squared * caught_up * caught_up)
            .then_some(self)
    }
}

impl Player {
    fn step_budget(
        &self,
        budget: MoveBudget,
        entity: &Entity,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<MoveBudget> {
        let gliding = entity.is_fall_flying();
        let limit = if gliding {
            MAX_GLIDING_STEP_SQUARED
        } else {
            MAX_STEP_SQUARED
        };
        let next = budget.after(Instant::now(), from, to, limit, entity.velocity.load());
        if next.is_some() {
            return next;
        }
        let world = self.world();
        let info = world.level_info.load();
        let rules = &info.game_rules;
        let checked = rules.player_movement_check && (!gliding || rules.elytra_movement_check);
        // Leave `last` behind, so that the next step starts a fresh window.
        (!checked).then_some(budget)
    }

    /// Whether the client may take this step, which counts towards its speed when it may.
    pub(super) fn admits_client_step(
        &self,
        entity: &Entity,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> bool {
        if from == to {
            return true;
        }
        let budget = *self
            .move_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(budget) = self.step_budget(budget, entity, from, to) else {
            tracing::debug!(player = %self.gameprofile.name, ?from, ?to, "Client moved too quickly");
            return false;
        };
        if !matches!(
            self.gamemode.load(),
            GameMode::Creative | GameMode::Spectator
        ) && enters_solid(
            &self.world(),
            f64::from(entity.entity_dimension.load().height),
            from,
            to,
        ) {
            tracing::debug!(player = %self.gameprofile.name, ?from, ?to, "Client moved into a solid block");
            return false;
        }
        // Spent last: a step refused above would otherwise look like a relocation by the
        // server and open a fresh window for the next one.
        self.spend_step_budget(budget);
        true
    }

    /// The budget to store once a region has committed this step. The region checks its path.
    pub(super) fn regional_step_budget(
        &self,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<MoveBudget> {
        let budget = *self.move_budget.try_lock().ok()?;
        if from == to {
            return Some(budget);
        }
        self.step_budget(budget, self.get_entity(), from, to)
    }

    pub(super) fn spend_step_budget(&self, budget: MoveBudget) {
        *self
            .move_budget
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = budget;
    }

    /// Checks a Java client's vehicle step. Bedrock steps are collided by the server instead.
    pub(crate) fn admits_vehicle_step(&self, vehicle: &Entity, to: Vector3<f64>) -> bool {
        self.admits_client_step(vehicle, vehicle.pos.load(), to)
    }
}

/// Bedrock and Java disagree about these shapes, or the server cannot derive them from the state.
const fn has_uncertain_shape(id: BlockId) -> bool {
    matches!(
        id,
        BlockId::BAMBOO
            | BlockId::POINTED_DRIPSTONE
            | BlockId::MOVING_PISTON
            | BlockId::POWDER_SNOW
            | BlockId::SCAFFOLDING
    )
}

/// The middle of the body. Editions round block shapes, steps and corners differently, and
/// none of those differences reach this far into a player.
fn core(position: Vector3<f64>, height: f64) -> BoundingBox {
    let height = height.min(0.6);
    BoundingBox {
        min: Vector3::new(
            position.x - PROBE_HALF_WIDTH,
            0.5f64.mul_add(height, position.y),
            position.z - PROBE_HALF_WIDTH,
        ),
        max: Vector3::new(
            position.x + PROBE_HALF_WIDTH,
            0.9f64.mul_add(height, position.y),
            position.z + PROBE_HALF_WIDTH,
        ),
    }
}

fn hits_block(world: &World, bounds: &BoundingBox) -> bool {
    let mut first = BlockPos::floored_v(bounds.min);
    // Fences and walls reach into the block above them.
    first.0.y -= 1;
    world
        .for_each_non_air_block_in_box(first, BlockPos::floored_v(bounds.max), |pos, id| {
            let state = BlockState::from_id(id);
            if !has_uncertain_shape(id.to_block().id)
                && World::check_collision(bounds, pos, state, false, |_| ())
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
}

/// Whether the step puts the player's core inside a block or carries it through one.
fn enters_solid(world: &World, height: f64, from: Vector3<f64>, to: Vector3<f64>) -> bool {
    let start = core(from, height);
    let end = core(to, height);
    let distance = (to - from).length_squared().sqrt();
    if distance <= 2.0 && !hits_block(world, &start.minmax(&end)) {
        return false;
    }
    // Whoever is already inside a block, such as fallen sand, has to be able to leave it.
    if hits_block(world, &start) {
        return false;
    }
    if hits_block(world, &end) {
        return true;
    }
    if distance > MAX_SWEPT_DISTANCE {
        return false;
    }
    let is_clear = |from: Vector3<f64>, to: Vector3<f64>| {
        let steps = ((to - from).length_squared().sqrt() / PROBE_STEP).ceil() as u32;
        (1..=steps).all(|step| {
            let position = from.lerp(&to, f64::from(step) / f64::from(steps));
            !hits_block(world, &core(position, height))
        })
    };
    if is_clear(from, to) {
        return false;
    }
    // Clients resolve a step axis by axis, so it can lead around a corner.
    let through = |points: [Vector3<f64>; 2]| {
        is_clear(from, points[0]) && is_clear(points[0], points[1]) && is_clear(points[1], to)
    };
    ![
        [
            Vector3::new(from.x, to.y, from.z),
            Vector3::new(to.x, to.y, from.z),
        ],
        [
            Vector3::new(from.x, to.y, from.z),
            Vector3::new(from.x, to.y, to.z),
        ],
        [
            Vector3::new(to.x, from.y, from.z),
            Vector3::new(to.x, from.y, to.z),
        ],
        [
            Vector3::new(from.x, from.y, to.z),
            Vector3::new(to.x, from.y, to.z),
        ],
    ]
    .into_iter()
    .any(through)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(budget: MoveBudget, now: Instant, x: f64, to: f64) -> Option<MoveBudget> {
        budget.after(
            now,
            Vector3::new(x, 0.0, 0.0),
            Vector3::new(to, 0.0, 0.0),
            MAX_STEP_SQUARED,
            Vector3::default(),
        )
    }

    #[test]
    fn many_small_steps_share_one_tick() {
        let mut budget = MoveBudget::new();
        let start = budget.started;
        let mut x = 0.0;
        while let Some(next) = walk(budget, start, x, x + 1.0) {
            budget = next;
            x += 1.0;
            assert!(x < 100.0);
        }
        assert!(x <= (MAX_STEP_SQUARED * 5.0).sqrt());
        // The next tick starts from the accepted position.
        assert!(walk(budget, start + TICK, x, x + 1.0).is_some());
    }

    #[test]
    fn a_stalled_connection_may_catch_up() -> Result<(), &'static str> {
        let budget = MoveBudget::new();
        let start = budget.started;
        let mut budget = walk(budget, start, 0.0, 1.0).ok_or("first step")?;
        let now = start + TICK * 20;
        // Falling at terminal velocity while a second of packets was held back.
        let mut x = 1.0;
        for _ in 0..20 {
            budget = walk(budget, now, x, x + 3.92).ok_or("delayed step")?;
            x += 3.92;
        }
        // The held back second is all there is, however many packets follow.
        while let Some(next) = walk(budget, now, x, x + 3.92) {
            budget = next;
            x += 3.92;
            assert!(x < 1000.0);
        }
        assert!(x - 1.0 <= MAX_STEP_SQUARED.sqrt() * f64::from(MAX_STALLED_TICKS));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_editions_are_held_to_walkable_steps() -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::player::{ClientMove, ClientMoveOutcome};
        use sculith_data::Block;
        use sculith_world::world::BlockFlags;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, players, _client) =
            crate::net::bedrock::mixed_content_session(&directory, "all").await;
        let set = |x, y, z, block: &Block| {
            world.set_block_state(
                &BlockPos::new(x, y, z),
                block.default_state.id,
                BlockFlags::FORCE_STATE,
            );
        };
        for x in 0..16 {
            for z in 0..16 {
                set(x, 99, z, &Block::STONE);
                for y in 100..104 {
                    set(x, y, z, &Block::AIR);
                }
            }
        }
        // A wall with a corner at its end, and a slab leading onto a block.
        for z in 0..8 {
            set(8, 100, z, &Block::STONE);
            set(8, 101, z, &Block::STONE);
        }
        set(3, 100, 10, &Block::STONE_SLAB);
        set(4, 100, 10, &Block::STONE);

        for player in &players {
            let step = |from: (f64, f64, f64), to: (f64, f64, f64)| {
                *player
                    .awaiting_teleport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                player
                    .get_entity()
                    .set_pos(Vector3::new(from.0, from.1, from.2));
                let outcome = player.apply_client_move_for(
                    &server,
                    ClientMove {
                        position: Some(Vector3::new(to.0, to.1, to.2)),
                        yaw: None,
                        pitch: None,
                        head_yaw: None,
                        on_ground: true,
                        horizontal_collision: false,
                    },
                );
                let now = player.get_entity().pos.load();
                let moved = now == Vector3::new(to.0, to.1, to.2);
                assert_eq!(moved, outcome == ClientMoveOutcome::Applied);
                moved
            };
            player.set_client_loaded(true);
            player.gamemode.store(GameMode::Survival);

            // Up against the wall, around its corner and up the steps.
            assert!(step((7.4, 100.0, 4.5), (7.7, 100.0, 4.5)));
            assert!(step((7.7, 100.0, 7.9), (8.0, 100.0, 8.3)));
            assert!(step((2.6, 100.0, 10.5), (2.8, 100.5, 10.5)));
            assert!(step((3.6, 100.5, 10.5), (3.8, 101.0, 10.5)));
            assert!(step((5.5, 103.0, 10.5), (5.5, 100.0, 10.5)));

            // Into the wall, through it, through the floor and across the map.
            assert!(!step((7.7, 100.0, 4.5), (8.5, 100.0, 4.5)));
            assert!(!step((7.7, 100.0, 4.5), (9.3, 100.0, 4.5)));
            assert!(!step((5.5, 100.0, 10.5), (5.5, 98.0, 10.5)));
            assert!(!step((5.5, 100.0, 10.5), (5000.5, 200.0, -7000.5)));

            // Running into a wall does not renew the budget of this tick.
            let from = Vector3::new(7.7, 100.0, 4.5);
            let near = Vector3::new(7.6, 100.0, 4.5);
            let entity = player.get_entity();
            assert!(player.admits_client_step(entity, near, from));
            let spent = player
                .move_budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .packets;
            assert!(!player.admits_client_step(entity, from, Vector3::new(8.5, 100.0, 4.5)));
            let budget = *player
                .move_budget
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!((budget.last, budget.packets), (from, spent));

            // Being buried must not trap the player.
            assert!(step((8.5, 100.0, 4.5), (8.8, 100.0, 4.5)));
            player.gamemode.store(GameMode::Spectator);
            assert!(step((7.7, 100.0, 4.5), (8.5, 100.0, 4.5)));
            player.gamemode.store(GameMode::Survival);
        }

        world.level_info.rcu(|current| {
            let mut updated = (**current).clone();
            updated.game_rules.player_movement_check = false;
            updated
        });
        let player = &players[1];
        *player
            .awaiting_teleport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let entity = player.get_entity();
        let from = Vector3::new(5.5, 100.0, 10.5);
        assert!(player.admits_client_step(entity, from, Vector3::new(5.5, 150.0, 10.5)));
        Ok(())
    }
}

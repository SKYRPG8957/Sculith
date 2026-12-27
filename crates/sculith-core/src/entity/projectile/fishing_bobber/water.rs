use super::{FishingBobberEntity, tracked};
use crate::{
    entity::{EntityBase, player::Player},
    plugin::player::fish::PlayerFishState,
    world::World,
};
use rand::RngExt;
use sculith_data::{
    Block,
    fluid::Fluid,
    particle::Particle,
    sound::{Sound, SoundCategory},
};
use sculith_protocol::{
    bedrock::{
        client::set_actor_data::{MetadataValue, SyncedActorDataList, entity_data_key},
        server::actor_event::{ActorEventID, SActorEvent},
    },
    codec::{var_int::VarInt, var_ulong::VarULong},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use std::sync::{Arc, atomic::Ordering::Relaxed};

impl FishingBobberEntity {
    /// Java checks four complete, uniform layers, starting one below the hook.
    /// Water may give way to air, but never the reverse. Unloaded cells fail closed.
    fn clear_pool(world: &World, pos: &BlockPos) -> bool {
        let mut above = false;
        for y in -1..=2 {
            let mut water_cells = 0;
            for x in -2..=2 {
                for z in -2..=2 {
                    let cell = pos.offset(Vector3::new(x, y, z));
                    let Some(state) = world.get_block_state_if_loaded(&cell) else {
                        return false;
                    };
                    if state.is_air() || state.id.to_block() == &Block::LILY_PAD {
                        continue;
                    }
                    let (fluid, water) = World::fluid_state_from_block_state(state.id);
                    if above
                        || !fluid.matches_type(&Fluid::WATER)
                        || !water.is_source
                        || !state.collision_shapes.is_empty()
                    {
                        return false;
                    }
                    water_cells += 1;
                }
            }
            match water_cells {
                25 => {}
                0 if y != -1 => above = true,
                _ => return false,
            }
        }
        true
    }

    pub(crate) fn in_open_water(&self, world: &World) -> bool {
        let point = self.entity.pos.load();
        self.open_water.load(Relaxed)
            && Self::clear_pool(world, &BlockPos::containing(point.x, point.y, point.z))
    }

    pub(super) fn bob(
        &self,
        caller: &dyn EntityBase,
        player: &Arc<Player>,
        world: &Arc<World>,
        pos: &BlockPos,
        surface: f64,
    ) {
        let actor = &self.entity;
        let mut velocity = actor.velocity.load();
        if !self.bobbing.swap(true, Relaxed) {
            velocity = velocity.multiply(0.3, 0.2, 0.3);
            let mut size = SyncedActorDataList::new();
            size.set(entity_data_key::WIDTH, MetadataValue::Float(0.15));
            size.set(entity_data_key::HEIGHT, MetadataValue::Float(0.15));
            actor.send_bedrock_actor_data(&size);
        }
        self.advance(player, world, pos);
        if actor.is_removed() || !self.owner_in_range(player, world) {
            return;
        }
        let depth = if self.bite_countdown.load(Relaxed) > 0 {
            0.24
        } else {
            0.04
        };
        // Dampen around the local water surface, including flowing and embedded water.
        let error = surface - depth - actor.pos.load().y;
        velocity.y = error.mul_add(0.35, velocity.y * 0.3).clamp(-0.3, 0.35);
        velocity = velocity.multiply(0.82, 1.0, 0.82);
        actor.velocity.store(velocity);
        actor.move_entity(caller, velocity);
    }

    pub(super) fn reset_wait(&self) {
        if self.bite_countdown.swap(0, Relaxed) > 0 {
            self.entity.set_synced_data(tracked::BITING, false);
        }
        self.approaching.store(0, Relaxed);
        self.open_water.store(true, Relaxed);
        self.wait_countdown.store(
            rand::rng().random_range(100..=600) - self.lure_ticks,
            Relaxed,
        );
    }

    fn advance(&self, player: &Arc<Player>, world: &World, pos: &BlockPos) {
        let bite = self.bite_countdown.load(Relaxed);
        let approach = self.approaching.load(Relaxed);
        if (bite > 0 || approach > 0)
            && self.open_water.load(Relaxed)
            && !Self::clear_pool(world, pos)
        {
            // Closing the pool at any time during the approach invalidates this bite.
            self.open_water.store(false, Relaxed);
        }
        if bite > 0 {
            if bite == 1 {
                self.reset_wait();
                let _ = self.fish_event(player, PlayerFishState::FailedAttempt, self.hand, None, 0);
            } else {
                self.bite_countdown.store(bite - 1, Relaxed);
            }
            return;
        }

        let sky = pos.up();
        let mut rng = rand::rng();
        let rain = rng.random_bool(0.25) && world.is_raining_at(&sky);
        let shade = rng.random_bool(0.5) && !world.can_see_sky(&sky);
        let step = 1 + i32::from(rain) - i32::from(shade);
        if approach > 0 {
            let next = (approach - step).max(0);
            self.approaching.store(next, Relaxed);
            if next == 0 {
                self.bite(player, world);
            } else {
                let angle = self.fish_angle.load() + rng.random_range(-0.16..0.16);
                self.fish_angle.store(angle);
                self.show_fish(world, angle, next as f32 * 0.1, true);
            }
            return;
        }

        let remaining = self.wait_countdown.load(Relaxed);
        if remaining <= 0 {
            // High Lure levels may roll a non-positive wait. Draw again next tick.
            self.reset_wait();
            return;
        }
        let remaining = remaining - step;
        self.wait_countdown.store(remaining, Relaxed);
        if remaining <= 0 {
            self.approaching.store(rng.random_range(20..=80), Relaxed);
            self.fish_angle
                .store(rng.random_range(0.0..std::f32::consts::TAU));
            self.open_water.store(Self::clear_pool(world, pos), Relaxed);
        } else {
            let chance = match remaining {
                1..=20 => 0.5,
                21..=40 => 0.25,
                _ => 0.15,
            };
            if rng.random_bool(chance) {
                self.show_fish(
                    world,
                    rng.random_range(0.0..std::f32::consts::TAU),
                    rng.random_range(2.5..6.0),
                    false,
                );
            }
        }
    }

    fn bite(&self, player: &Arc<Player>, world: &World) {
        if self
            .fish_event(player, PlayerFishState::Bite, self.hand, None, 0)
            .is_none()
            || self.entity.is_removed()
            || !self.owner_in_range(player, world)
        {
            self.reset_wait();
            return;
        }
        // A cancelled retrieve cannot re-roll the same bite.
        self.bite_seed.store(rand::random(), Relaxed);
        self.bite_countdown
            .store(rand::rng().random_range(20..=40), Relaxed);
        self.entity.set_synced_data(tracked::BITING, true);
        self.bedrock_event(world, ActorEventID::FishhookHookTime);
        let point = self.entity.pos.load();
        world.play_sound(
            Sound::EntityFishingBobberSplash,
            SoundCategory::Neutral,
            &point,
        );
        world.spawn_particle(
            point,
            Vector3::new(0.15, 0.1, 0.15),
            0.0,
            6,
            Particle::Bubble,
        );
    }

    fn show_fish(&self, world: &World, angle: f32, radius: f32, approach: bool) {
        let (sin, cos) = angle.sin_cos();
        let (dx, dz) = (radius * sin, radius * cos);
        let point = self
            .entity
            .pos
            .load()
            .add_raw(f64::from(dx), 0.0, f64::from(dz));
        let event = if approach {
            ActorEventID::FishhookFishPos
        } else {
            ActorEventID::FishhookTease
        };
        if world
            .entity_tracker
            .get_tracked_entity(self.entity.entity_id)
            .is_some_and(|t| t.has_bedrock_watchers())
        {
            // BDS sends absolute tease coordinates, then relative offsets and an angle in radians.
            let mut data = SyncedActorDataList::new();
            let (x, z) = if approach {
                data.set(entity_data_key::FISH_ANGLE, MetadataValue::Float(angle));
                (dx, dz)
            } else {
                (point.x as f32, point.z as f32)
            };
            data.set(entity_data_key::FISH_X, MetadataValue::Float(x));
            data.set(entity_data_key::FISH_Z, MetadataValue::Float(z));
            self.entity.send_bedrock_actor_data(&data);
            self.bedrock_event(world, event);
        }
        let pos = BlockPos::containing(point.x, point.y, point.z);
        if world
            .get_block_state_id_if_loaded(&pos)
            .is_some_and(|id| World::get_fluid_from_state_id(id).matches_type(&Fluid::WATER))
        {
            let particle = if approach {
                Particle::Fishing
            } else {
                Particle::Splash
            };
            world.spawn_particle(point, Vector3::new(0.05, 0.0, 0.05), 0.0, 1, particle);
        }
    }

    fn bedrock_event(&self, world: &World, event_id: ActorEventID) {
        let Some(tracked) = world
            .entity_tracker
            .get_tracked_entity(self.entity.entity_id)
        else {
            return;
        };
        tracked.send_to_tracking_players_bedrock(
            &SActorEvent {
                target_runtime_id: VarULong(self.entity.entity_id as u64),
                event_id,
                data: VarInt(0),
                fire_at_position: None,
            },
            world,
        );
    }
}

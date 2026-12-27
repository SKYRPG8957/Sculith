use super::{VexEntity, targeting::present};
use crate::entity::{
    EntityBase,
    ai::goal::{Controls, Goal, to_goal_ticks},
    mob::Mob,
};
use sculith_data::{sound::Sound, tracked_data};
use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag;
use sculith_util::math::vector3::Vector3;
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct Flight {
    destination: Option<Vector3<f64>>,
    victim: Option<Weak<dyn EntityBase>>,
}

fn roam(mob: &dyn Mob) -> Option<Vector3<f64>> {
    let entity = mob.get_entity();
    let world = entity.world.load();
    let origin = mob
        .cast_any()
        .downcast_ref::<VexEntity>()?
        .bound
        .load()
        .filter(|origin| world.is_in_build_limit(*origin))
        .unwrap_or_else(|| entity.block_pos.load());
    if !world.is_in_build_limit(origin) {
        return None;
    }
    for _ in 0..3 {
        let offset = || rand::random_range(-7..=7);
        let at = origin.add(offset(), rand::random_range(-5..=5), offset());
        if world
            .get_block_state_id_if_loaded(&at)
            .is_some_and(|id| id.to_state().is_air())
        {
            return Some(at.to_centered_f64());
        }
    }
    None
}

fn charging(mob: &dyn Mob, on: bool) {
    let entity = mob.get_entity();
    entity.set_synced_data(tracked_data::vex::DATA_FLAGS_ID, i8::from(on));
    entity.set_bedrock_flag(entity_data_flag::CHARGING, on);
}

impl Flight {
    fn victim(&self, mob: &dyn Mob) -> Option<Arc<dyn EntityBase>> {
        let target = self.victim.as_ref()?.upgrade()?;
        let current = mob.get_mob_entity().get_target()?;
        (Arc::ptr_eq(&current, &target) && present(mob, &target)).then_some(target)
    }
}

impl Goal for Flight {
    fn controls(&self) -> Controls {
        Controls::MOVE
    }
    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if rand::random_range(0..to_goal_ticks(7)) != 0 {
            return false;
        }
        self.victim = None;
        if let Some(target) = mob.get_mob_entity().get_target()
            && mob
                .get_entity()
                .pos
                .load()
                .squared_distance_to_vec(&target.get_entity().pos.load())
                > 4.0
            && present(mob, &target)
        {
            self.destination = Some(target.get_entity().get_eye_pos());
            self.victim = Some(Arc::downgrade(&target));
        } else {
            self.destination = roam(mob);
        }
        self.destination.is_some()
    }

    fn start(&mut self, mob: &dyn Mob) {
        if self.victim.is_some() {
            charging(mob, true);
            mob.get_entity().play_sound(Sound::EntityVexCharge);
        }
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.destination.is_some() && (self.victim.is_none() || self.victim(mob).is_some())
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.destination = None;
        if self.victim.take().is_some() {
            charging(mob, false);
        }
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let entity = mob.get_entity();
        let pos = entity.pos.load();
        if self.victim.is_some() {
            let Some(target) = self.victim(mob) else {
                self.stop(mob);
                return;
            };
            let other = target.get_entity();
            if entity
                .bounding_box
                .load()
                .intersects(&other.bounding_box.load())
            {
                mob.do_hurt_target(target.as_ref());
                self.stop(mob);
                return;
            }
            // The initial pass can miss. Only steer at a moving target inside three blocks.
            if pos.squared_distance_to_vec(&other.pos.load()) < 9.0 {
                self.destination = Some(other.get_eye_pos());
            }
        }
        let Some(dest) = self.destination else {
            return;
        };
        let delta = dest - pos;
        let velocity = entity.velocity.load();
        let size = f64::from(2.0 * entity.width() + entity.height()) / 3.0;
        if delta.length() < size {
            entity.store_velocity(velocity * 0.5);
            self.stop(mob);
            return;
        }
        let acceleration = if self.victim.is_some() { 0.05 } else { 0.0125 };
        entity.store_velocity(velocity + delta.normalize() * acceleration);
        entity.look_at(dest);
        entity.body_yaw.store(entity.yaw.load());
    }
}

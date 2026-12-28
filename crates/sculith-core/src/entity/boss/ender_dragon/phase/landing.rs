use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::{EnderDragonEntity, Vector3Ext};
use sculith_util::math::vector3::Vector3;
use std::sync::atomic::Ordering;

pub struct LandingPhase;

impl super::Phase for LandingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Landing
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        dragon.set_flight_target(Some(dragon.podium()));
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let entity = &dragon.mob_entity.living_entity.entity;
        let pos = entity.pos.load();
        if dragon
            .flight_target()
            .is_some_and(|target| pos.distance_squared(target) < 1.0)
        {
            entity.velocity.store(Vector3::default());
            *dragon
                .yaw_rot_accel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = 0.0;
            dragon.flame_count.store(0, Ordering::Relaxed);
            dragon.set_phase(EnderDragonPhase::SitScanning);
        }
    }

    fn get_fly_speed(&self) -> f32 {
        1.5
    }

    fn get_turn_speed(&self, horizontal_speed: f32) -> f32 {
        let speed = horizontal_speed + 1.0;
        speed.min(40.0) / speed
    }
}

use super::EnderDragonPhase;
use crate::entity::EntityBase;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::boss::ender_dragon::EnderDragonEntity;
use sculith_util::math::{vector3::Vector3, wrap_degrees};
use std::sync::atomic::Ordering;

pub struct SitScanningPhase;

impl super::Phase for SitScanningPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::SitScanning
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let ticks = dragon.phase_ticks.fetch_add(1, Ordering::Relaxed) + 1;
        let entity = dragon.get_entity();
        let pos = entity.pos.load();
        let world = entity.world.load();
        let scan = TargetPredicate::create_attackable().set_base_max_distance(20.0);
        let nearby = world.get_nearest_player(pos, scan.base_max_distance, |player| {
            (player.get_entity().pos.load().y - pos.y).abs() <= 10.0
                && scan.test(&world, Some(dragon), player.as_ref())
        });
        if let Some(player) = nearby {
            if ticks > 25 {
                dragon.set_phase(EnderDragonPhase::SitAttacking);
            } else {
                Self::turn_to(dragon, player.get_entity().pos.load());
            }
        } else if ticks >= 100 {
            let charge = scan.set_base_max_distance(150.0);
            if let Some(player) =
                world.get_nearest_player(pos, charge.base_max_distance, |player| {
                    charge.test(&world, Some(dragon), player.as_ref())
                })
            {
                dragon.set_phase(EnderDragonPhase::Charging);
                dragon.set_flight_target(Some(player.get_entity().pos.load()));
            } else {
                dragon.set_phase(EnderDragonPhase::TakingOff);
            }
        }
    }
}

impl SitScanningPhase {
    fn turn_to(dragon: &EnderDragonEntity, target: Vector3<f64>) {
        let entity = dragon.get_entity();
        let yaw = entity.yaw.load();
        let desired = EnderDragonEntity::yaw_toward(entity.pos.load(), target);
        if wrap_degrees(desired - yaw).abs() <= 9.5 {
            return;
        }

        let head = dragon.parts[0].entity.pos.load();
        let distance = (target - head).horizontal_length() as f32 + 1.0;
        let delta = wrap_degrees(EnderDragonEntity::yaw_toward(head, target) - yaw);
        let mut turn = dragon
            .yaw_rot_accel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *turn = *turn * 0.8 + delta.clamp(-100.0, 100.0) * (0.7 / distance.min(40.0) / distance);
        entity.yaw.store(wrap_degrees(yaw + *turn));
    }
}

use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::EnderDragonEntity;
use std::sync::atomic::Ordering;

pub struct ChargingPhase;

impl super::Phase for ChargingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Charging
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        if dragon.flight_target().is_none() {
            dragon.set_phase(EnderDragonPhase::Circling);
            return;
        }
        // Continue past the target for ten ticks before resuming the patrol.
        if (dragon.phase_ticks.load(Ordering::Relaxed) > 0 || dragon.needs_new_target())
            && dragon.phase_ticks.fetch_add(1, Ordering::Relaxed) >= 10
        {
            dragon.set_phase(EnderDragonPhase::Circling);
        }
    }

    fn get_fly_speed(&self) -> f32 {
        3.0
    }
}

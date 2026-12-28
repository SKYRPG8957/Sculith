use super::EnderDragonPhase;
use crate::entity::EntityBase;
use crate::entity::boss::ender_dragon::{ARENA_RADIUS, EnderDragonEntity, Vector3Ext};

pub struct CirclingPhase;

impl super::Phase for CirclingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Circling
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        Self::follow_route(dragon, |bound| rand::random_range(0..bound) == 0);
    }
}

impl CirclingPhase {
    pub(in crate::entity::boss::ender_dragon) fn follow_route(
        dragon: &EnderDragonEntity,
        mut one_in: impl FnMut(i32) -> bool,
    ) {
        if !dragon.needs_new_target() || dragon.advance_path() {
            return;
        }

        let crystals = dragon.crystal_count();
        // The holding pattern rolls once per completed route, never on entry
        // and never once per tick while traversing a long arc.
        if dragon.flight_target().is_some() {
            if one_in(crystals + 3) {
                dragon.set_phase(EnderDragonPhase::LandingApproach);
                return;
            }
            let podium = dragon.podium();
            if let Some(player) = dragon.nearest_player(podium, ARENA_RADIUS, |_| true) {
                let distance = player.get_entity().pos.load().distance_squared(podium);
                let bound = (distance / 512.0 + 2.0) as i32;
                if one_in(bound) || one_in(crystals + 2) {
                    dragon.start_strafe(&player);
                    return;
                }
            }
        }
        dragon.start_orbit(crystals);
    }
}

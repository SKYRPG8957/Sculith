use super::EnderDragonPhase;
use crate::entity::EntityBase;
use crate::entity::boss::ender_dragon::{ARENA_RADIUS, EnderDragonEntity, NODE_Y};
use sculith_util::math::vector3::Vector3;

pub struct LandingApproachPhase;

impl super::Phase for LandingApproachPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::LandingApproach
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        if !dragon.needs_new_target() {
            return;
        }
        if dragon.flight_target().is_none() {
            let podium = dragon.podium();
            // Approach from the far side so the dragon faces the player when it lands.
            let mut approach = podium + Vector3::new(40.0, 0.0, 0.0);
            if let Some(player) = dragon.nearest_player(podium, ARENA_RADIUS, |_| true) {
                let delta = podium - player.get_entity().pos.load();
                let away = Vector3::new(delta.x, 0.0, delta.z).normalize();
                approach = podium + away * 40.0;
                approach.y = f64::from(NODE_Y);
            }
            let to = dragon.find_closest_node_to(approach);
            dragon.route_to(dragon.find_closest_node(), to);
        }

        if !dragon.advance_path() {
            dragon.set_phase(EnderDragonPhase::Landing);
        }
    }
}

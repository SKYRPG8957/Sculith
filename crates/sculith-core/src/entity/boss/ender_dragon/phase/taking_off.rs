use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::{EnderDragonEntity, NODE_Y, Vector3Ext};

pub struct TakingOffPhase;

impl super::Phase for TakingOffPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::TakingOff
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let podium = dragon.podium();
        let pos = dragon.mob_entity.living_entity.entity.pos.load();
        if pos.distance_squared(podium) >= 100.0 {
            dragon.set_phase(EnderDragonPhase::Circling);
        } else if dragon.flight_target().is_none() {
            let mut outbound = podium + dragon.forward() * 40.0;
            outbound.y = f64::from(NODE_Y);
            let to = dragon.find_closest_node_to(outbound);
            dragon.route_to(dragon.find_closest_node(), to);
            if !dragon.advance_path() {
                dragon.set_flight_target(Some(outbound));
            }
        }
    }
}

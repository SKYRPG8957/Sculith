use super::EnderDragonPhase;
use crate::entity::{
    Entity, EntityBase,
    boss::ender_dragon::{ARENA_RADIUS, EnderDragonEntity, NODE_REACH_SQ, Vector3Ext},
    projectile::{dragon_fireball::DragonFireballEntity, fireball::play_bedrock_volley},
};
use sculith_data::{entity::EntityType, world::WorldEvent};
use sculith_util::math::vector3::Vector3;
use std::sync::Arc;

pub struct StrafingPhase;

impl super::Phase for StrafingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Strafing
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .fireball_charge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let target = *dragon
            .target_player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entity = dragon.get_entity();
        let world = entity.world.load();
        let player = target
            .and_then(|id| world.get_player_by_uuid(id))
            .filter(|player| dragon.mob_entity.living_entity.can_attack(player.as_ref()));
        let Some(player) = player else {
            dragon.set_phase(EnderDragonPhase::Circling);
            return;
        };

        let target = player.get_entity();
        let pos = target.pos.load();
        let distance = pos.distance_squared(entity.pos.load());
        if distance > ARENA_RADIUS * ARENA_RADIUS {
            dragon.set_phase(EnderDragonPhase::Circling);
            return;
        }
        Self::navigate(dragon, pos, distance);

        let visible = distance < 4096.0 && entity.has_line_of_sight(target);
        let mut charge = dragon
            .fireball_charge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !visible {
            *charge = (*charge - 1).max(0);
            return;
        }
        *charge += 1;
        let delta = pos - entity.pos.load();
        let aim = Vector3::new(delta.x, 0.0, delta.z).normalize();
        let angle = dragon.forward().dot(&aim).clamp(-1.0, 1.0).acos();
        if *charge >= 5 && angle.to_degrees() + 0.5 < 10.0 {
            *charge = 0;
            drop(charge);
            Self::shoot(dragon, target);
            dragon.set_phase(EnderDragonPhase::Circling);
        }
    }
}

impl StrafingPhase {
    fn navigate(dragon: &EnderDragonEntity, player: Vector3<f64>, distance: f64) {
        if dragon.flight_target().is_none() {
            let to = dragon.find_closest_node_to(player);
            dragon.route_to(dragon.find_closest_node(), to);
        }
        if dragon.needs_new_target() {
            if dragon.advance_path() {
                return;
            }
            if distance < NODE_REACH_SQ {
                // A missed pass needs room to turn back into the firing cone.
                dragon.start_orbit(dragon.crystal_count());
                return;
            }
        }
        if distance >= NODE_REACH_SQ
            && dragon
                .path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            let horizontal = (player - dragon.get_entity().pos.load()).horizontal_length();
            let y = player.y + (0.4 + horizontal / 80.0 - 1.0).min(10.0);
            dragon.set_flight_target(Some(Vector3::new(player.x, y, player.z)));
        }
    }

    fn shoot(dragon: &EnderDragonEntity, target: &Entity) {
        let entity = dragon.get_entity();
        let world = entity.world.load();
        // The dragon faces backwards relative to a normal mob's view vector.
        // Its head is one block tall, even though the part shares the actor type.
        let mut start = dragon.parts[0].entity.pos.load() + dragon.forward();
        start.y += 1.0;
        let mut aim = target.pos.load() - start;
        aim.y += f64::from(target.height()) * 0.5;
        let projectile = Entity::new(world.clone(), start, &EntityType::DRAGON_FIREBALL);
        let shot = DragonFireballEntity::new_shot(projectile, entity, aim);
        if world.spawn_entity(Arc::new(shot)) && !entity.is_silent() {
            world.sync_world_event(WorldEvent::SoundDragonFireball, entity.block_pos.load(), 0);
            // Bedrock shares the fire-charge sample with the ghast launch.
            play_bedrock_volley(entity, "mob.ghast.fireball", 2.0);
        }
    }
}

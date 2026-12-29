use super::EnderDragonPhase;
use crate::entity::{
    Entity, EntityBase,
    area_effect_cloud::AreaEffectCloudEntity,
    boss::ender_dragon::{BREATH_CLOUD_TICK, BREATH_END_TICK, BREATH_LIMIT, EnderDragonEntity},
};
use sculith_data::{block_properties::is_air, entity::EntityType, item::Item};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use std::sync::atomic::Ordering;

pub struct SitBreathingPhase;

impl super::Phase for SitBreathingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::SitBreathing
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        dragon.flame_count.fetch_add(1, Ordering::Relaxed);
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let ticks = dragon.phase_ticks.fetch_add(1, Ordering::Relaxed) + 1;
        // The head is a virtual part on Bedrock. Show the wind-up at the
        // mouth, then let the server's cloud actor own the lingering effect.
        if ticks < BREATH_CLOUD_TICK && ticks.is_multiple_of(2) {
            let head = dragon.parts[0].entity.bounding_box.load().get_center();
            let pos = head + dragon.forward() * (f64::from(ticks) * 0.25);
            let actor = &dragon.mob_entity.living_entity.entity;
            crate::entity::particles::show_dragon_breath(actor, pos);
        } else if ticks == BREATH_CLOUD_TICK {
            Self::breathe(dragon);
        } else if ticks >= BREATH_END_TICK {
            let phase = if dragon.flame_count.load(Ordering::Relaxed) >= BREATH_LIMIT {
                EnderDragonPhase::TakingOff
            } else {
                EnderDragonPhase::SitScanning
            };
            dragon.set_phase(phase);
        }
    }
}

impl SitBreathingPhase {
    pub(crate) fn owns_cloud(dragon: uuid::Uuid, actor: &dyn EntityBase) -> bool {
        let Some(cloud) = actor.cast_any().downcast_ref::<AreaEffectCloudEntity>() else {
            return false;
        };
        // Fireball clouds have the same owner and item marker but grow over time.
        cloud.owner.uuid() == Some(dragon)
            && cloud
                .item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .item
                .id
                == Item::DRAGON_BREATH.id
            && *cloud
                .radius_on_tick
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == 0.0
    }

    fn breathe(dragon: &EnderDragonEntity) {
        let entity = &dragon.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let head = dragon.parts[0].entity.pos.load();
        let offset = head - entity.pos.load();
        let forward = Vector3::new(offset.x, 0.0, offset.z).normalize();
        let mut pos = head + forward * 2.5;
        pos.y += 0.5;

        // Find the surface beneath the mouth, including under an overhang.
        // Over the void keep the cloud at mouth height.
        let mut block = BlockPos::floored_v(pos);
        while let Some(state) = world.get_block_state_id_if_loaded(&block) {
            if !is_air(state) {
                pos.y = f64::from(block.0.y + 1);
                break;
            }
            block = block.down();
        }

        let base = Entity::new(world.clone(), pos, &EntityType::AREA_EFFECT_CLOUD);
        let id = base.entity_uuid;
        let cloud = AreaEffectCloudEntity::create_perched_dragon_breath(base, entity);
        if world.spawn_entity(cloud) {
            *dragon
                .breath_cloud
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
        }
    }
}

use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::EnderDragonEntity;
use crate::entity::projectile::fireball::play_bedrock_volley;
use sculith_data::sound::{Sound, SoundCategory};
use std::sync::atomic::Ordering;

pub struct SitAttackingPhase;

impl super::Phase for SitAttackingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::SitAttacking
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let ticks = dragon.phase_ticks.fetch_add(1, Ordering::Relaxed);
        let entity = &dragon.mob_entity.living_entity.entity;
        if ticks == 0 && !entity.is_silent() {
            entity.world.load().play_sound(
                Sound::EntityEnderDragonGrowl,
                SoundCategory::Hostile,
                &entity.pos.load(),
            );
            play_bedrock_volley(entity, "mob.enderdragon.growl", 2.5);
        }
        if ticks >= 40 {
            dragon.set_phase(EnderDragonPhase::SitBreathing);
        }
    }
}

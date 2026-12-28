use crate::entity::effect::MobEffect;
use crate::entity::living::LivingEntity;

pub struct SaturationMobEffect;

impl MobEffect for SaturationMobEffect {
    fn should_apply_effect_tick(&self, _duration: i32, _amplifier: u8) -> bool {
        true
    }

    fn apply_effect_tick(&self, living: &LivingEntity, amplifier: u8) {
        let world = living.entity.world.load();
        if let Some(player) = world.get_player_by_id(living.entity.entity_id) {
            let food = amplifier.saturating_add(1);
            player
                .hunger_manager
                .eat(&player, food, f32::from(food) * 2.0);
        }
    }
}

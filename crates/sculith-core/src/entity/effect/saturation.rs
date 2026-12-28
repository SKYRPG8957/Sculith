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

#[cfg(test)]
mod tests {
    use crate::net::bedrock::mixed_content_session;
    use sculith_data::{effect::StatusEffect, potion::Effect};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saturation_feeds_both_editions_and_never_lingers()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (_server, world, players, client) = mixed_content_session(&root, "all").await;
        assert!(world.full_vanilla);
        assert_eq!(world.level_info.load().game_rules.max_entity_cramming, 24);

        for player in &players {
            player.set_food_level(6);
            player.set_saturation(0.0);
            for (amplifier, food, saturation) in [(0, 7, 2.0), (1, 9, 6.0), (255, 20, 20.0)] {
                player.add_effect(Effect {
                    effect_type: &StatusEffect::SATURATION,
                    duration: 1,
                    amplifier,
                    ambient: false,
                    show_particles: true,
                    show_icon: true,
                    blend: false,
                });
                assert_eq!(player.get_food_level(), food);
                assert!((player.get_saturation() - saturation).abs() < f32::EPSILON);
                assert!(!player.has_effect(&StatusEffect::SATURATION));
            }
        }
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

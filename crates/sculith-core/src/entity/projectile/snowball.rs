use crate::entity::projectile::owner::ProjectileOwner;

use crate::entity::projectile::ProjectileHit;
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
    world::SoundVariant,
};
use sculith_data::damage::DamageType;
use sculith_data::entity::{EntityStatus, EntityType};
use sculith_data::sound::SoundCategory;
use sculith_protocol::bedrock::server::actor_event::ActorEventID;
use sculith_util::math::vector3::Vector3;

const GRAVITY: f64 = 0.03;

pub(crate) fn ball_sound_pitch() -> f32 {
    0.4 / (rand::random::<f32>() * 0.4 + 0.8)
}

pub struct SnowballEntity {
    pub thrown: ThrownItemEntity,
}

impl SnowballEntity {
    pub fn new(entity: Entity) -> Self {
        // Keep the velocity initialization
        entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));

        // Initialize without owner
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self { thrown }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(0.0, 0.1, 0.0));
        Self { thrown }
    }
}

fn impact_damage(kind: &EntityType, target: &EntityType, speed: f32) -> f32 {
    if kind == &EntityType::ICE_BALL {
        // The game uses the impact velocity, not the original launch speed.
        (speed * 1.3).clamp(0.0, i32::MAX as f32).ceil() as i32 as f32
    } else if target == &EntityType::BLAZE {
        3.0
    } else {
        0.0
    }
}

impl EntityBase for SnowballEntity {
    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, hit: crate::entity::projectile::ProjectileHit) {
        let projectile = self.get_entity();
        let world = projectile.world.load();

        // Always send particle status regardless of what was hit
        world.send_entity_status(projectile, EntityStatus::Death, ActorEventID::Death);

        // Handle entity-specific damage
        if let ProjectileHit::Entity {
            ref entity,
            hit_pos,
            ..
        } = hit
        {
            let damage = impact_damage(
                projectile.entity_type,
                entity.get_entity().entity_type,
                projectile.velocity.load().length() as f32,
            );
            let owner = self.thrown.owner.get(&world);
            entity.damage_with_context(
                entity.as_ref(),
                damage,
                DamageType::THROWN,
                Some(hit_pos),
                Some(self),
                owner.as_deref(),
            );
        }
        if projectile.entity_type == &EntityType::ICE_BALL && !projectile.is_silent() {
            world.play_versioned_sound(
                &hit.hit_pos(),
                0.5,
                SoundVariant::new(
                    "minecraft:entity.ice_ball.break",
                    SoundCategory::Neutral,
                    ball_sound_pitch(),
                ),
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::mixed_block_session;
    use sculith_data::game_rules::{GameRule, GameRuleValue};
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn ice_ball_uses_impact_speed_while_snowball_keeps_the_blaze_exception() {
        for (speed, expected) in [(0.0, 0.0), (0.6, 1.0), (1.45, 2.0), (1.6, 3.0), (2.4, 4.0)] {
            for target in [&EntityType::BLAZE, &EntityType::ZOMBIE] {
                assert_eq!(
                    impact_damage(&EntityType::ICE_BALL, target, speed),
                    expected
                );
            }
        }
        assert_eq!(
            impact_damage(&EntityType::SNOWBALL, &EntityType::BLAZE, 0.5),
            3.0
        );
        assert_eq!(
            impact_damage(&EntityType::SNOWBALL, &EntityType::ZOMBIE, 2.5),
            0.0
        );
    }

    #[tokio::test]
    async fn vanilla_pack_controls_snowball_hits_on_both_editions()
    -> Result<(), Box<dyn std::error::Error>> {
        for enabled in [false, true] {
            let folder = tempfile::tempdir()?;
            if enabled {
                crate::content::install_for_test(&folder)?;
            }
            let (_server, world, players, client) = mixed_block_session(&folder).await;
            for (n, player) in players.iter().enumerate() {
                let entity = player.get_entity();
                let health = player.living_entity.health.load();
                let direction = Vector3::new(if n == 0 { -1.0 } else { 1.0 }, 0.0, 0.0);
                let hit_pos = entity.pos.load() - direction;
                let snowball = SnowballEntity::new_shot(
                    Entity::new(world.clone(), hit_pos, &EntityType::SNOWBALL),
                    players[1 - n].get_entity(),
                );
                // new_shot starts at the other player's eye before the first tick.
                snowball.get_entity().set_pos(hit_pos);
                snowball.get_entity().set_velocity(direction);
                player.living_entity.hurt_cooldown.store(0, Relaxed);
                entity.velocity.store(Vector3::default());
                assert!(!player.damage(player.as_ref(), 0.0, DamageType::GENERIC));
                assert_eq!(entity.velocity.load(), Vector3::default());
                if enabled {
                    world.set_game_rule(&GameRule::Pvp, GameRuleValue::Bool(false));
                    snowball.on_hit(ProjectileHit::Entity {
                        entity: player.clone(),
                        hit_pos,
                        normal: direction * -1.0,
                    });
                    assert_eq!(entity.velocity.load(), Vector3::default());
                    assert_eq!(player.living_entity.hurt_cooldown.load(Relaxed), 0);
                    world.set_game_rule(&GameRule::Pvp, GameRuleValue::Bool(true));
                    player.set_client_loaded(false);
                    assert!(!player.damage_with_context(
                        player.as_ref(),
                        0.0,
                        DamageType::THROWN,
                        Some(hit_pos),
                        Some(&snowball),
                        Some(players[1 - n].as_ref()),
                    ));
                    player.set_client_loaded(true);
                    assert_eq!(entity.velocity.load(), Vector3::default());
                }
                snowball.on_hit(ProjectileHit::Entity {
                    entity: player.clone(),
                    hit_pos,
                    normal: direction * -1.0,
                });
                assert_eq!(player.living_entity.health.load(), health);
                if enabled {
                    assert!(entity.velocity.load().x * direction.x > 0.0, "edition {n}");
                } else {
                    assert_eq!(entity.velocity.load(), Vector3::default());
                }
            }
            client.close().await;
            world.level.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn vanilla_pack_controls_shield_direction_for_snowballs() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        crate::content::install_for_test(&folder)?;
        let (_server, world, players, client) = mixed_block_session(&folder).await;
        let player = &players[1];
        let entity = player.get_entity();
        entity.velocity.store(Vector3::default());
        let front = entity.pos.load() + Vector3::new(0.0, 0.0, 1.0);
        let snowball =
            SnowballEntity::new(Entity::new(world.clone(), front, &EntityType::SNOWBALL));
        player.living_entity.hurt_cooldown.store(0, Relaxed);
        snowball
            .get_entity()
            .set_velocity(Vector3::new(0.0, 0.0, -1.0));
        entity.head_yaw.store(0.0);
        *player
            .living_entity
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
            sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::SHIELD),
        );
        player.living_entity.item_use_time.store(0, Relaxed);
        assert!(player.living_entity.is_blocking());
        snowball.on_hit(ProjectileHit::Entity {
            entity: player.clone(),
            hit_pos: front,
            normal: Vector3::new(0.0, 0.0, 1.0),
        });
        assert_eq!(entity.velocity.load(), Vector3::default());
        assert_eq!(player.living_entity.hurt_cooldown.load(Relaxed), 0);
        let behind = entity.pos.load() - Vector3::new(0.0, 0.0, 1.0);
        snowball.get_entity().set_pos(behind);
        snowball
            .get_entity()
            .set_velocity(Vector3::new(0.0, 0.0, 1.0));
        snowball.on_hit(ProjectileHit::Entity {
            entity: player.clone(),
            hit_pos: behind,
            normal: Vector3::new(0.0, 0.0, -1.0),
        });
        assert!(entity.velocity.load().z > 0.0);
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

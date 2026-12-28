use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::{DEATH_TIMER_MAX, EnderDragonEntity, Vector3Ext};
use crate::entity::experience_orb::ExperienceOrbEntity;
use sculith_data::particle::Particle;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_util::math::{vector2::Vector2, vector3::Vector3};

pub struct DyingPhase;

impl super::Phase for DyingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Dying
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *dragon
            .dragon_death_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
    }

    fn get_fly_speed(&self) -> f32 {
        3.0
    }

    fn get_fly_target_location(&self) -> Option<Vector3<f64>> {
        None
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let death_time = {
            let mut t = dragon
                .dragon_death_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *t += 1;
            *t
        };

        let entity = &dragon.mob_entity.living_entity.entity;
        let world = entity.world.load();
        let pos = entity.pos.load();

        // Approach once. During the upward death animation, the increasing
        // distance to the podium must not restart the approach or revive the mob.
        if death_time == 1 {
            let origin = *dragon
                .fight_origin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let top = world.get_top_block(Vector2::new(origin.0.x, origin.0.z));
            let goal = Vector3::new(
                f64::from(origin.0.x) + 0.5,
                if top > world.min_y {
                    f64::from(top)
                } else {
                    65.0
                },
                f64::from(origin.0.z) + 0.5,
            );
            *dragon
                .target_location
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(goal);
        }
        let target = {
            let mut target = dragon
                .target_location
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if target.is_some_and(|goal| {
                death_time > 150 || !(100.0..=22500.0).contains(&pos.distance_squared(goal))
            }) {
                *target = None;
            }
            *target
        };
        if let Some(goal) = target {
            dragon.steer_toward(pos, goal, 3.0, 0.1);
        } else {
            entity.velocity.store(Vector3::new(0.0, 0.1, 0.0));
            entity.move_entity(dragon, entity.velocity.load());
        }

        if death_time == 1 {
            world.play_sound(Sound::EntityEnderDragonDeath, SoundCategory::Hostile, &pos);
        }

        if death_time % 10 == 0 || (180..=200).contains(&death_time) {
            let xo = (rand::random::<f32>() - 0.5) * 8.0;
            let yo = (rand::random::<f32>() - 0.5) * 4.0;
            let zo = (rand::random::<f32>() - 0.5) * 8.0;
            world.spawn_particle(
                Vector3::new(
                    pos.x + xo as f64,
                    pos.y + 2.0 + yo as f64,
                    pos.z + zo as f64,
                ),
                Vector3::new(0.0, 0.0, 0.0),
                0.0,
                1,
                Particle::ExplosionEmitter,
            );
        }

        // Ten installments of 8%, then a final 20% on tick 200.
        if death_time > 150 && death_time % 5 == 0 && world.level_info.load().game_rules.mob_drops {
            let first = world.dragon_fight.as_ref().is_some_and(|mutex| {
                let fight = mutex
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                fight.dragon_uuid() == Some(entity.entity_uuid)
                    && !fight.has_previously_killed_dragon()
            });
            let reward = if first { 12_000 } else { 500 };
            ExperienceOrbEntity::spawn(&world, pos, reward * 8 / 100);
            if death_time == DEATH_TIMER_MAX {
                ExperienceOrbEntity::spawn(&world, pos, reward / 5);
            }
        }

        if death_time >= DEATH_TIMER_MAX {
            if let Some(mutex) = &world.dragon_fight {
                let mut fight = mutex
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if fight.dragon_uuid() == Some(entity.entity_uuid) {
                    fight.set_dragon_killed(&world, entity.entity_uuid);
                }
            }
            for part in &dragon.parts {
                part.entity.remove();
            }
            entity.remove();
        }
    }
}

use crate::entity::EntityBase;
use crate::entity::projectile_deflection::{ProjectileDeflection, default_deflection};
use sculith_data::sound::Sound;
use std::sync::{Arc, Weak};

use sculith_data::entity::{EntityPose, EntityType};
use sculith_util::math::vector3::Vector3;
use sculith_world::clip::{ClipBlock, ClipContext, ClipFluid};
use std::sync::atomic::Ordering::Relaxed;

use crate::entity::{
    Entity,
    ai::{
        goal::{
            Controls, Goal, active_target::ActiveTargetGoal, look_around::RandomLookAroundGoal,
            look_at_entity::LookAtEntityGoal, swim::SwimGoal, wander_around::WanderAroundGoal,
        },
        pathfinder::NavigatorGoal,
        target_match::TargetMatch,
    },
    mob::{Mob, MobEntity},
    projectile::{
        ThrownItemEntity,
        wind_charge::{WIND_CHARGE_GRAVITY, WindChargeEntity},
    },
};

pub struct BreezeEntity {
    pub mob_entity: MobEntity,
}

impl BreezeEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mob_entity = MobEntity::new(entity);
        let breeze = Self { mob_entity };
        let mob_arc = Arc::new(breeze);
        let mob_weak: Weak<dyn Mob> = {
            let mob_arc: Arc<dyn Mob> = mob_arc.clone();
            Arc::downgrade(&mob_arc)
        };

        {
            let goal_selector = &mob_arc.mob_entity.goals_selector;

            goal_selector.add_goal(0, Box::new(SwimGoal::default()));
            goal_selector.add_goal(2, Box::new(WindAttack::default()));
            goal_selector.add_goal(5, Box::new(WanderAroundGoal::new(1.0)));
            goal_selector.add_goal(
                6,
                LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
            );
            goal_selector.add_goal(7, Box::new(RandomLookAroundGoal::default()));

            let target_selector = &mob_arc.mob_entity.target_selector;
            target_selector.add_goal(
                1,
                ActiveTargetGoal::with_default(
                    &mob_arc.mob_entity,
                    TargetMatch::AnyOf(&[&EntityType::PLAYER, &EntityType::IRON_GOLEM]),
                    true,
                ),
            );
        };

        mob_arc
    }
}

impl Mob for BreezeEntity {
    fn cause_fall_damage(
        &self,
        caller: &dyn EntityBase,
        fall_distance: f32,
        damage_modifier: f32,
    ) -> bool {
        if fall_distance > 3.0 {
            caller.play_entity_sound(Sound::EntityBreezeLand, 1.0, 1.0);
        }
        self.mob_entity
            .living_entity
            .cause_fall_damage(caller, fall_distance, damage_modifier)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn deflection(&self, projectile: &dyn EntityBase) -> ProjectileDeflection {
        let projectile_type = projectile.get_entity().entity_type;
        if projectile_type == &EntityType::WIND_CHARGE
            || projectile_type == &EntityType::BREEZE_WIND_CHARGE
        {
            ProjectileDeflection::None
        } else if default_deflection(&self.mob_entity.living_entity.entity)
            == ProjectileDeflection::Reverse
        {
            ProjectileDeflection::Breeze
        } else {
            ProjectileDeflection::None
        }
    }
}

// Bedrock fire_at_target uses a 0.75 s windup and 0.2 s recovery before
// a 0.5 s cooldown. The selector also ticks this goal on its off ticks.
#[derive(Default)]
struct WindAttack {
    winding_up: Option<(i32, u8)>,
    fired_at: Option<i32>,
    repath_delay: u8,
}

impl WindAttack {
    const RANGE: f64 = 16.0;
    const WINDUP: u8 = 15;
    const RECOVERY: i32 = 4;
    const COOLDOWN: i32 = 10;

    fn stand(entity: &Entity) {
        if entity.pose.load() == EntityPose::Shooting {
            entity.set_pose(EntityPose::Standing);
        }
    }

    fn cancel_charge(&mut self, entity: &Entity) {
        if self.winding_up.take().is_some() {
            Self::stand(entity);
        }
    }

    fn fire(mob: &dyn Mob, destination: Vector3<f64>) {
        let entity = mob.get_entity();
        let world = entity.world.load_full();
        let origin = entity.pos.load().add_raw(
            0.0,
            f64::from(entity.entity_dimension.load().height) * 0.5 + 0.3,
            0.0,
        );
        let aim = destination.add_raw(0.0, 0.5, 0.0);
        let delta = aim - origin;
        // The eyes can see over a wall that still blocks the launch point.
        if delta.length_squared() <= f64::EPSILON
            || !world
                .clip(&ClipContext::new(
                    origin,
                    aim,
                    ClipBlock::Collider,
                    ClipFluid::None,
                ))
                .is_miss
        {
            return;
        }
        let projectile = Entity::new(world.clone(), origin, &EntityType::BREEZE_WIND_CHARGE);
        let shot = ThrownItemEntity::owned(projectile, entity, WIND_CHARGE_GRAVITY);
        shot.set_velocity(delta.x, delta.y, delta.z, 0.7, 5.0);
        if world.spawn_entity(Arc::new(WindChargeEntity::new_breeze(shot))) {
            mob.play_entity_sound(Sound::EntityBreezeShoot, 1.0, 1.0);
        }
    }
}

impl Goal for WindAttack {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let state = mob.get_mob_entity();
        !state.is_no_ai()
            && state.living_entity.is_alive()
            && state.get_target().is_some()
            && mob
                .get_entity()
                .world
                .load()
                .allows_entity(&EntityType::BREEZE_WIND_CHARGE)
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.winding_up = None;
        self.repath_delay = 0;
        mob.get_mob_entity().steered().navigator().stop();
        Self::stand(mob.get_entity());
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let state = mob.get_mob_entity();
        let entity = mob.get_entity();
        // A target can leave the world, die or switch game modes between selector passes.
        let Some(target) = state.get_target() else {
            self.stop(mob);
            return;
        };
        let shooter: &dyn EntityBase = mob;
        if !state.living_entity.is_alive()
            || state.is_no_ai()
            || shooter.is_allied_to(target.as_ref())
        {
            self.stop(mob);
            return;
        }
        let now = entity.tick_count.load(Relaxed);
        state
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_at_entity_with_range(&target, 30.0, 30.0);

        if let Some(fired) = self.fired_at {
            let elapsed = now.wrapping_sub(fired);
            if elapsed < Self::RECOVERY {
                return;
            }
            Self::stand(entity);
            if elapsed < Self::RECOVERY + Self::COOLDOWN {
                return;
            }
            self.fired_at = None;
        }
        let victim = target.get_entity();
        let location = entity.pos.load();
        let destination = victim.pos.load();
        let delta = destination - location;
        if delta.length_squared() > Self::RANGE * Self::RANGE || !mob.has_line_of_sight(victim) {
            self.cancel_charge(entity);
            if self.repath_delay == 0 {
                state.steered().navigator().set_progress(NavigatorGoal {
                    current_progress: location,
                    destination,
                    speed: 1.2,
                });
                self.repath_delay = 10;
            }
            self.repath_delay -= 1;
            return;
        }
        self.repath_delay = 0;
        state.steered().navigator().stop();
        let (sin, cos) = f64::from(entity.head_yaw.load()).to_radians().sin_cos();
        if delta.z.mul_add(cos, -delta.x * sin)
            < delta.horizontal_length() * std::f64::consts::FRAC_1_SQRT_2
        {
            self.cancel_charge(entity);
            return;
        }
        // The charge belongs to one target. A replacement starts from zero.
        if let Some((id, left)) = &mut self.winding_up
            && *id == victim.entity_id
        {
            *left -= 1;
            if *left == 0 {
                self.winding_up = None;
                self.fired_at = Some(now);
                Self::fire(mob, destination);
            }
        } else {
            self.winding_up = Some((victim.entity_id, Self::WINDUP));
            entity.set_pose(EntityPose::Shooting);
            mob.play_entity_sound(Sound::EntityBreezeCharge, 1.0, 1.0);
        }
    }
}

#[cfg(test)]
mod tests;

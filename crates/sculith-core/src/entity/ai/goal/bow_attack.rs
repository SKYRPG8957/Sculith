use rand::RngExt;
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_util::{Difficulty, Hand};
use std::sync::Arc;

use crate::entity::ai::goal::{Controls, Goal};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::mob::Mob;
use crate::entity::projectile::arrow::ArrowEntity;
use crate::entity::{Entity, EntityBase};
use crate::world::World;

/// Ranged bow attack used by skeletons and their variants.
/// Mirrors vanilla `RangedBowAttackGoal`: the mob keeps its distance, draws the bow
/// and releases an arrow once it has been drawn long enough.
pub struct BowAttackGoal {
    goal_control: Controls,
    speed: f64,
    fixed_interval: Option<i32>,
    squared_range: f64,
    attack_time: i32,
    see_time: i32,
    strafing_clockwise: bool,
    strafing_backwards: bool,
    strafing_time: i32,
    draw_ticks: i32,
    drawing: bool,
}

impl BowAttackGoal {
    /// Ticks the bow has to be drawn before the arrow is released.
    const DRAW_TIME: i32 = 20;
    /// Vanilla arrow speed for mob shots.
    const ARROW_SPEED: f64 = 1.6;

    #[must_use]
    pub fn new(speed: f64, attack_interval: i32, range: f32) -> Self {
        Self::with_interval(speed, Some(attack_interval), range)
    }

    #[must_use]
    pub(crate) fn skeleton() -> Self {
        Self::with_interval(1.0, None, 15.0)
    }

    fn with_interval(speed: f64, fixed_interval: Option<i32>, range: f32) -> Self {
        Self {
            goal_control: Controls::MOVE | Controls::LOOK,
            speed,
            fixed_interval,
            squared_range: f64::from(range * range),
            attack_time: -1,
            see_time: 0,
            strafing_clockwise: false,
            strafing_backwards: false,
            strafing_time: -1,
            draw_ticks: 0,
            drawing: false,
        }
    }

    fn reload_time(&self, mob: &dyn Mob) -> i32 {
        if let Some(interval) = self.fixed_interval {
            return interval;
        }
        let actor = mob.get_entity();
        let slow =
            actor.entity_type == &EntityType::BOGGED || actor.entity_type == &EntityType::PARCHED;
        let hard = actor.world.load().level_info.load().difficulty == Difficulty::Hard;
        match (slow, hard) {
            (false, false) => 40,
            (false, true) => 20,
            (true, false) => 70,
            (true, true) => 50,
        }
    }

    fn main_hand_item(mob: &dyn Mob) -> ItemStack {
        mob.get_mob_entity()
            .living_entity
            .entity_equipment
            .try_lock()
            .map_or_else(
                |_| ItemStack::EMPTY.clone(),
                |eq| eq.get(&EquipmentSlot::MAIN_HAND),
            )
    }

    #[must_use]
    pub fn is_holding_bow(mob: &dyn Mob) -> bool {
        let stack = Self::main_hand_item(mob);
        stack.item == &Item::BOW && !stack.is_empty()
    }

    fn stop_drawing(&mut self, mob: &dyn Mob) {
        if self.drawing {
            mob.get_mob_entity().living_entity.clear_active_hand();
            self.drawing = false;
            self.draw_ticks = 0;
        }
    }

    fn same_combatants(mob: &dyn Mob, target: &Arc<dyn EntityBase>, world: &Arc<World>) -> bool {
        let entity = mob.get_entity();
        let victim = target.get_entity();
        mob.get_mob_entity().living_entity.is_alive()
            && victim.is_alive()
            && Arc::ptr_eq(&entity.world.load(), world)
            && Arc::ptr_eq(&victim.world.load(), world)
            && mob
                .get_mob_entity()
                .get_target()
                .is_some_and(|selected| Arc::ptr_eq(&selected, target))
            && world
                .get_entity_by_id(entity.entity_id)
                .is_some_and(|live| std::ptr::eq(live.get_entity(), entity))
            && world
                .get_entity_by_id(victim.entity_id)
                .is_some_and(|live| std::ptr::eq(live.get_entity(), victim))
    }

    /// Spawns the arrow, matching vanilla `AbstractSkeleton::performRangedAttack`.
    fn shoot(mob: &dyn Mob, target: &Arc<dyn EntityBase>) {
        let entity = mob.get_entity();
        let world = entity.world.load_full();
        let bow_item = Self::main_hand_item(mob);
        if bow_item.is_empty()
            || bow_item.item != &Item::BOW
            || !Self::same_combatants(mob, target, &world)
        {
            return;
        }
        let server = world.server.upgrade();
        if server.as_ref().is_some_and(|server| {
            let content = &server.content;
            !content.entity(entity.entity_type)
                || !content.entity(&EntityType::ARROW)
                || !content.item(&Item::BOW)
                || !content.item(&Item::ARROW)
        }) {
            return;
        }
        let mob_pos = entity.pos.load();
        let arrow_entity = Entity::new(world.clone(), mob_pos, &EntityType::ARROW);
        let projectile = ItemStack::new(1, &Item::ARROW);
        let Some(arrow) =
            ArrowEntity::try_mob_bow_shot(arrow_entity, entity, &projectile, &bow_item)
        else {
            return;
        };
        if let Some(server) = server
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    crate::plugin::api::events::entity::entity_shoot_bow::EntityShootBowEvent::new(
                        entity.entity_id,
                        "minecraft:bow".to_owned(),
                        1.0,
                    )
                })
                .is_some_and(|event| event.cancelled)
        {
            return;
        }

        // Vanilla scales base damage with power and world difficulty
        let difficulty = world.level_info.load().difficulty as i32;
        arrow.set_base_damage_from_mob(Self::ARROW_SPEED, difficulty);
        let arrow = mob.get_arrow(arrow);

        arrow.set_base_damage(crate::enchantment::EnchantmentHelper::modify_damage(
            &bow_item,
            arrow.get_base_damage(),
        ));
        arrow.punch_level.store(
            crate::enchantment::EnchantmentHelper::modify_knockback(&bow_item, 0.0) as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        arrow.apply_on_projectile_spawned(&projectile);
        if entity.is_on_fire() {
            arrow.set_flame(true);
        }

        let target_entity = target.get_entity();
        let target_pos = target_entity.pos.load();

        let dx = target_pos.x - mob_pos.x;
        let dy = (target_pos.y + f64::from(target_entity.entity_dimension.load().height) / 3.0)
            - arrow.entity.pos.load().y;
        let dz = target_pos.z - mob_pos.z;
        let horizontal_distance = dx.hypot(dz);

        // Vanilla scales the spread with the world difficulty: 14 - difficulty * 4.
        let divergence = f64::from(14 - difficulty * 4);

        arrow.set_velocity(
            dx,
            horizontal_distance.mul_add(0.2, dy),
            dz,
            Self::ARROW_SPEED,
            divergence,
        );

        // Weapon, shooter, target or cover can change during a launch or spawn hook.
        let accepted = world.spawn_entity_with_init(
            Arc::new(arrow),
            || {
                let current = Self::main_hand_item(mob);
                current.uid == bow_item.uid
                    && current.are_equal(&bow_item)
                    && entity.pos.load() == mob_pos
                    && Self::same_combatants(mob, target, &world)
                    && entity.has_line_of_sight(target_entity)
            },
            EntityBase::init_data_tracker,
        );
        if accepted {
            world.play_sound(Sound::EntitySkeletonShoot, SoundCategory::Hostile, &mob_pos);
        }
    }
}

impl Goal for BowAttackGoal {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        mob.get_mob_entity().get_target().is_some() && Self::is_holding_bow(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let navigating = !mob.is_navigator_idle();
        (self.can_start(mob) || navigating) && Self::is_holding_bow(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().set_attacking(true);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        mob.get_mob_entity().set_attacking(false);
        self.see_time = 0;
        self.attack_time = -1;
        self.stop_drawing(mob);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        let target = mob.get_mob_entity().get_target().clone();
        let Some(target) = target else {
            self.stop_drawing(mob);
            return;
        };

        let mob_pos = mob.get_entity().pos.load();
        let target_pos = target.get_entity().pos.load();
        let distance_sq = mob_pos.squared_distance_to_vec(&target_pos);

        let has_line_of_sight = mob.has_line_of_sight(target.get_entity());
        if has_line_of_sight != (self.see_time > 0) {
            self.see_time = 0;
        }
        if has_line_of_sight {
            self.see_time += 1;
        } else {
            self.see_time -= 1;
        }

        {
            let steered = mob.get_mob_entity().steered();
            let mut navigator = steered.navigator();
            if distance_sq <= self.squared_range && self.see_time >= 20 {
                navigator.stop();
                self.strafing_time += 1;
            } else {
                navigator.set_progress(NavigatorGoal {
                    current_progress: mob_pos,
                    destination: target_pos,
                    speed: self.speed,
                });
                self.strafing_time = -1;
            }
        }

        if self.strafing_time >= 20 {
            if mob.get_random().random::<f32>() < 0.3 {
                self.strafing_clockwise = !self.strafing_clockwise;
            }
            if mob.get_random().random::<f32>() < 0.3 {
                self.strafing_backwards = !self.strafing_backwards;
            }
            self.strafing_time = 0;
        }

        if self.strafing_time > -1 {
            if distance_sq > self.squared_range * 0.75 {
                self.strafing_backwards = false;
            } else if distance_sq < self.squared_range * 0.25 {
                self.strafing_backwards = true;
            }
            mob.get_mob_entity().steered().move_control().strafe(
                if self.strafing_backwards { -0.5 } else { 0.5 },
                if self.strafing_clockwise { 0.5 } else { -0.5 },
            );
        }

        // Always through the look control, which smooths towards the same angle.
        mob.get_mob_entity()
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .look_at_entity_with_range(&target, 30.0, 30.0);

        if self.drawing {
            // A brief obstruction holds a drawn bow. It does not pause the pull.
            self.draw_ticks = (self.draw_ticks + 1).min(Self::DRAW_TIME);
            if !has_line_of_sight && self.see_time < -60 {
                self.stop_drawing(mob);
            } else if has_line_of_sight && self.draw_ticks >= Self::DRAW_TIME {
                self.stop_drawing(mob);
                Self::shoot(mob, &target);
                self.attack_time = self.reload_time(mob);
            }
        } else {
            self.attack_time -= 1;
            if self.attack_time <= 0 && self.see_time >= -60 {
                let stack = Self::main_hand_item(mob);
                mob.get_mob_entity()
                    .living_entity
                    .set_active_hand(Hand::Right, stack, i32::MAX);
                self.drawing = true;
                self.draw_ticks = 0;
            }
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn controls(&self) -> Controls {
        self.goal_control
    }
}

#[cfg(test)]
mod tests;

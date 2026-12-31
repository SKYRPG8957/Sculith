//! A fox carries one ground item. A cancelled pickup or rejected spit keeps both stacks intact.
use std::sync::{Arc, Weak, atomic::Ordering::Relaxed};

use rand::RngExt;
use sculith_data::{
    data_component_impl::{EquipmentSlot, FoodImpl, UseRemainderImpl},
    entity::EntityType,
    item_stack::ItemStack,
    sound::Sound,
};
use sculith_util::math::vector3::Vector3;

use super::{FoxEntity, as_fox};
use crate::entity::{
    Entity, EntityBase,
    ai::{
        goal::{Controls, Goal, GoalReach, to_goal_ticks},
        pathfinder::NavigatorGoal,
    },
    item::ItemEntity,
    mob::Mob,
};

const HAND: EquipmentSlot = EquipmentSlot::MAIN_HAND;
const SEARCH: f64 = 8.0;
const EAT_DELAY: u16 = 600;

fn food(stack: &ItemStack) -> bool {
    !stack.is_empty() && stack.get_data_component::<FoodImpl>().is_some()
}

impl FoxEntity {
    fn with_held<T>(&self, read: impl FnOnce(&ItemStack) -> T) -> T {
        let equipment = self
            .mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read(equipment.equipment.get(&HAND).unwrap_or(ItemStack::EMPTY))
    }

    fn held(&self) -> ItemStack {
        self.with_held(Clone::clone)
    }

    pub(super) fn free_to_roam(&self) -> bool {
        !self.is_sleeping()
            && !self.is_sitting()
            && !self.is_faceplanted()
            && !self.is_defending()
            && self.mob_entity.get_target().is_none()
    }

    pub(super) fn wants_item(&self, stack: &ItemStack) -> bool {
        if stack.is_empty() || self.is_sleeping() || self.is_faceplanted() {
            return false;
        }
        self.with_held(|held| held.is_empty() || (!food(held) && food(stack)))
    }

    pub(super) fn pick_up_one(&self, item: &ItemEntity) {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        let living = &self.mob_entity.living_entity;
        let ground = item.get_item_stack();
        let before = ground
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !self.wants_item(&before)
            || item.get_pickup_delay() != 0
            || item.get_entity().is_removed()
        {
            return;
        }
        let prior = self.held();
        if !living.authorize_pickup(|| item.get_entity().entity_type.id.to_string(), 1) {
            return;
        }
        let mut drops = Vec::new();
        if !prior.is_empty() {
            let facing = entity.rotation();
            let (x, z) = (f64::from(facing.x), f64::from(facing.z));
            let pos = entity.get_eye_pos() + Vector3::new(x, 0.0, z);
            let spit = Arc::new(ItemEntity::new_with_velocity(
                Entity::new(world.clone(), pos, &EntityType::ITEM),
                prior.clone(),
                Vector3::new(x * 0.2, 0.1, z * 0.2),
                40,
            ));
            spit.set_thrower(entity.entity_uuid);
            drops.push(spit);
        }
        let carried = before.copy_with_count(1);
        let mut empty = false;
        if !world.spawn_item_batch(drops, || {
            if item.get_entity().is_removed()
                || item.get_pickup_delay() != 0
                || !entity.is_alive()
                || !Arc::ptr_eq(&entity.world.load(), &world)
                || !Arc::ptr_eq(&item.get_entity().world.load(), &world)
            {
                return false;
            }
            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stack = ground
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !equipment.get(&HAND).are_equal(&prior) || !stack.are_equal(&before) {
                return false;
            }
            stack.decrement(1);
            empty = stack.is_empty();
            equipment.put(&HAND, carried.clone());
            true
        }) {
            return;
        }
        self.mob_entity.set_guaranteed_drop(&HAND);
        living.send_pickup(item.get_entity(), 1, empty);
        living.on_item_pickup(item);
        if empty {
            item.get_entity().remove();
        } else {
            item.init_data_tracker();
        }
        living.send_equipment_changes(&[(HAND, carried)]);
        if !prior.is_empty() {
            entity.play_sound(Sound::EntityFoxSpit);
        }
    }

    fn eat_one(&self) {
        let living = &self.mob_entity.living_entity;
        let mut extra = None;
        let (used, after) = {
            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stack = equipment.get(&HAND);
            if !food(&stack) {
                return;
            }
            let count = stack.item_count;
            let used = stack.split(1);
            if let Some(remainder) = used.get_data_component::<UseRemainderImpl>() {
                stack = remainder
                    .convert_into_remainder(stack, count, false, |item| extra = Some(item));
            }
            equipment.put(&HAND, stack.clone());
            (used, stack)
        };
        living.send_equipment_changes(&[(HAND, after)]);
        if let Some(stack) = extra {
            let entity = self.get_entity();
            entity
                .world
                .load()
                .drop_stack(&entity.block_pos.load(), stack);
        }
        living.apply_item_consumption(self, &used, true);
    }
}

#[derive(Default)]
pub(super) struct Eat {
    held_ticks: u16,
}

impl Goal for Eat {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        as_fox(mob).is_some_and(|fox| fox.with_held(food))
    }

    fn start(&mut self, _mob: &dyn Mob) {
        self.held_ticks = 0;
    }

    fn tick(&mut self, mob: &dyn Mob) {
        self.held_ticks = self.held_ticks.saturating_add(1);
        let Some(fox) = as_fox(mob) else { return };
        if self.held_ticks <= EAT_DELAY - 40
            || fox.is_sleeping()
            || fox.mob_entity.get_target().is_some()
            || !fox.get_entity().on_ground.load(Relaxed)
        {
            return;
        }
        if self.held_ticks > EAT_DELAY {
            self.held_ticks = 0;
            fox.eat_one();
        } else if mob.get_random().random_bool(0.1) {
            fox.get_entity().play_sound(Sound::EntityFoxEat);
        }
    }

    fn should_run_every_tick(&self) -> bool {
        true
    }

    fn tick_reach(&self, _mob: &dyn Mob, running: bool) -> Option<GoalReach> {
        // Food can apply effects or create a container. Run that step with the world.
        (!running || self.held_ticks < EAT_DELAY).then(GoalReach::default)
    }
}

#[derive(Default)]
pub(super) struct FindItem {
    target: Option<Weak<dyn EntityBase>>,
}

impl FindItem {
    fn searching(fox: &FoxEntity) -> bool {
        fox.free_to_roam()
            && fox.mob_entity.can_pick_up_loot()
            && fox
                .mob_entity
                .living_entity
                .get_last_hurt_by_mob()
                .is_none()
            && fox
                .get_entity()
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .mob_griefing
            && fox.with_held(ItemStack::is_empty)
    }

    fn reachable(fox: &FoxEntity, other: &dyn EntityBase) -> bool {
        let actor = other.get_entity();
        !actor.is_removed()
            && other
                .get_item_entity()
                .is_some_and(|item| item.get_pickup_delay() == 0)
            && Arc::ptr_eq(&actor.world.load(), &fox.get_entity().world.load())
            && fox
                .get_entity()
                .bounding_box
                .load()
                .expand(SEARCH, SEARCH, SEARCH)
                .intersects(&actor.bounding_box.load())
    }

    fn walk(&self, mob: &dyn Mob) {
        if let Some(item) = self.target.as_ref().and_then(Weak::upgrade) {
            mob.get_mob_entity()
                .steered()
                .navigator()
                .set_progress(NavigatorGoal::new(
                    mob.get_entity().pos.load(),
                    item.get_entity().pos.load(),
                    1.2,
                ));
        }
    }
}

impl Goal for FindItem {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(fox) = as_fox(mob) else { return false };
        if mob.get_random().random_range(0..to_goal_ticks(10)) != 0 || !Self::searching(fox) {
            return false;
        }
        let entity = fox.get_entity();
        let area = entity.bounding_box.load().expand(SEARCH, SEARCH, SEARCH);
        let world = entity.world.load();
        let item = world
            .get_entities_at_box(&area)
            .into_iter()
            .find(|e| Self::reachable(fox, e.as_ref()));
        self.target = item.as_ref().map(Arc::downgrade);
        self.target.is_some()
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let Some(fox) = as_fox(mob) else { return false };
        Self::searching(fox)
            && !mob.is_navigator_idle()
            && self
                .target
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|item| Self::reachable(fox, item.as_ref()))
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.walk(mob);
    }

    fn tick(&mut self, mob: &dyn Mob) {
        if mob.get_entity().tick_count.load(Relaxed) % 10 == 0 {
            self.walk(mob);
        }
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        mob.get_mob_entity().steered().navigator().stop();
    }

    fn controls(&self) -> Controls {
        Controls::MOVE
    }

    fn tick_reach(&self, mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        let target = self
            .target
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|e| e.get_entity().entity_id);
        let attacker = mob.get_mob_entity().living_entity.get_last_hurt_by_mob_id();
        Some(GoalReach {
            entities: SEARCH,
            speed: 1.2,
            links: target.into_iter().chain(attacker).collect(),
            ..GoalReach::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use sculith_data::item::Item;

    #[tokio::test]
    async fn a_fox_carries_one_item_and_finishes_food_only_when_safe()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = Vector3::new(2.5, 64.0, 2.5);
        let fox = FoxEntity::new(Entity::new(world.clone(), pos, &EntityType::FOX));
        let stack = |item: &'static Item| {
            ItemEntity::new_with_velocity(
                Entity::new(world.clone(), pos, &EntityType::ITEM),
                ItemStack::new(3, item),
                Vector3::default(),
                0,
            )
        };
        let stone = stack(&Item::STONE);
        let apple = stack(&Item::APPLE);
        fox.pick_up_one(&stone);
        assert_eq!(fox.held().item_count, 1);
        assert!(!fox.wants_item(&ItemStack::new(1, &Item::STICK)));
        fox.pick_up_one(&apple);
        assert_eq!(fox.held().item.id, Item::APPLE.id);
        assert_eq!(fox.held().item_count, 1);
        for source in [&apple, &stone] {
            assert_eq!(
                source
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .item_count,
                2
            );
        }
        let dropped = world.entities.load_full();
        assert_eq!(dropped.len(), 1);
        let spit = dropped[0]
            .get_item_entity()
            .ok_or("expected the previously carried item")?;
        assert_eq!(spit.get_pickup_delay(), 40);
        assert!(
            spit.get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .are_equal(&ItemStack::new(1, &Item::STONE))
        );
        let mut eat = Eat::default();
        assert!(eat.can_start(&*fox));
        eat.start(&*fox);
        fox.get_entity().on_ground.store(true, Relaxed);
        fox.set_sleeping(true);
        for _ in 0..=EAT_DELAY {
            eat.tick(&*fox);
        }
        assert_eq!(fox.held().item.id, Item::APPLE.id);
        fox.set_sleeping(false);
        eat.tick(&*fox);
        assert!(fox.held().is_empty());
        assert!(!eat.should_continue(&*fox));
        world.level.shutdown().await;
        Ok(())
    }
}

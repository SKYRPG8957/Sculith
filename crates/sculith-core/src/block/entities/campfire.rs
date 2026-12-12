use super::BlockEntity;
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use crate::plugin::api::events::block::{
    block_cook::BlockCookEvent, campfire_start::CampfireStartEvent,
};
use crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent;
use crate::server::Server;
use crate::world::World;
use rand::{RngExt, rng};
use sculith_data::block_properties::CampfireLikeProperties;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::recipes::{
    CookingRecipeKind, RecipeResultStruct, get_cooking_recipe_with_ingredient,
};
use sculith_data::{Block, BlockStateId};
use sculith_nbt::compound::NbtCompound;
use sculith_nbt::tag::NbtTag;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::chunk::io::Dirtiable;
use std::sync::{Arc, Mutex};

pub struct CampfireBlockEntity {
    pub position: BlockPos,
    pub items: [Arc<Mutex<ItemStack>>; Self::SLOT_COUNT],
    pub cooking_times: [Mutex<i32>; Self::SLOT_COUNT],
    pub cooking_total_times: [Mutex<i32>; Self::SLOT_COUNT],
    cooking_owner: Mutex<()>,
}

impl BlockEntity for CampfireBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut entity = Self::new(position);

        if let Some(list) = nbt.get_list("Items") {
            for tag in list {
                if let Some(compound) = tag.extract_compound() {
                    let slot = compound.get_byte("Slot").unwrap_or(0) as usize;
                    if slot < Self::SLOT_COUNT
                        && let Some(stack) = ItemStack::read_item_stack(compound)
                    {
                        entity.items[slot] = Arc::new(Mutex::new(stack));
                    }
                }
            }
        }

        if let Some(arr) = nbt.get_int_array("CookingTimes") {
            for (slot, &value) in arr.iter().enumerate().take(Self::SLOT_COUNT) {
                entity.cooking_times[slot] = Mutex::new(value);
            }
        }
        if let Some(arr) = nbt.get_int_array("CookingTotalTimes") {
            for (slot, &value) in arr.iter().enumerate().take(Self::SLOT_COUNT) {
                entity.cooking_total_times[slot] = Mutex::new(value);
            }
        }

        entity
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_cooking_nbt(nbt);
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let items: [ItemStack; Self::SLOT_COUNT] = std::array::from_fn(|i| {
            self.items[i]
                .lock()
                .map_or_else(|_| ItemStack::EMPTY.clone(), |g| g.clone())
        });
        Some(build_campfire_actor(self.position, &items))
    }

    fn tick(&self, world: &Arc<World>) {
        self.tick_cooking(world, true);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_cooking_nbt(&mut nbt);
        Some(nbt)
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        if let Some(container) =
            stack.get_data_component::<sculith_data::data_component_impl::ContainerImpl>()
        {
            for (slot, item) in &container.items {
                if let Some(cell) = self.items.get(*slot as usize) {
                    *cell
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = item.clone();
                }
            }
        }
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        let items: [ItemStack; Self::SLOT_COUNT] = std::array::from_fn(|i| {
            self.items[i]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        super::collect_container_items_from_slice(&items, stack);
    }

    fn on_block_replaced(self: Arc<Self>, world: &Arc<World>, _position: &BlockPos) {
        for item in &self.items {
            let stack = std::mem::replace(
                &mut *item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ItemStack::EMPTY.clone(),
            );
            if !stack.is_empty() {
                world.scatter_stack(
                    f64::from(self.position.0.x),
                    f64::from(self.position.0.y),
                    f64::from(self.position.0.z),
                    stack,
                );
            }
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CampfireBlockEntity {
    pub const ID: &'static str = "minecraft:campfire";
    pub const SLOT_COUNT: usize = 4;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: std::array::from_fn(|_| Arc::new(Mutex::new(ItemStack::EMPTY.clone()))),
            cooking_times: std::array::from_fn(|_| Mutex::new(0)),
            cooking_total_times: std::array::from_fn(|_| Mutex::new(0)),
            cooking_owner: Mutex::new(()),
        }
    }

    pub(crate) fn timers_unobserved(server: &Server) -> bool {
        !server.plugin_manager.has_handlers::<CampfireStartEvent>()
            && !server.plugin_manager.has_handlers::<BlockCookEvent>()
    }

    pub(crate) fn outputs_unobserved(server: &Server) -> bool {
        !server.plugin_manager.has_handlers::<EntitySpawnEvent>()
    }

    fn lit_in(state: BlockStateId) -> Option<bool> {
        let block = state.to_block();
        (block == &Block::CAMPFIRE || block == &Block::SOUL_CAMPFIRE)
            .then(|| CampfireLikeProperties::from_state_id(state).lit)
    }

    /// Advances against the pinned palette and reports ready recipes without consuming them.
    pub(crate) fn advance_regional_timers(
        &self,
        state: BlockStateId,
        mut ready: impl FnMut(usize, &'static Item, &'static RecipeResultStruct),
    ) -> bool {
        let Ok(_owner) = self.cooking_owner.try_lock() else {
            return false;
        };
        let Some(lit) = Self::lit_in(state) else {
            return false;
        };
        let mut changed = false;
        if !lit {
            for progress in &self.cooking_times {
                if let Ok(mut progress) = progress.try_lock() {
                    changed |= Self::cool_progress(&mut progress);
                }
            }
            return changed;
        }

        for slot in 0..Self::SLOT_COUNT {
            let Ok(stack) = self.items[slot].try_lock() else {
                continue;
            };
            if stack.is_empty() {
                continue;
            }
            let Some(recipe) =
                get_cooking_recipe_with_ingredient(stack.item, CookingRecipeKind::CampfireCooking)
            else {
                continue;
            };
            let Ok(mut total) = self.cooking_total_times[slot].try_lock() else {
                continue;
            };
            let Ok(mut progress) = self.cooking_times[slot].try_lock() else {
                continue;
            };
            if *total <= 0 {
                *total = recipe.cookingtime;
                changed = true;
            }
            if *progress < *total {
                *progress += 1;
                changed = true;
            }
            if *total > 0 && *progress >= *total {
                ready(slot, stack.item, &recipe.result);
            }
        }
        changed
    }

    /// Commits a prepared item only while this slot still holds a finished recipe.
    pub(crate) fn finish_regional_slot(
        &self,
        state: BlockStateId,
        slot: usize,
        ingredient: &'static Item,
        commit: impl FnOnce(),
    ) -> bool {
        if Self::lit_in(state) != Some(true) {
            return false;
        }
        let Ok(_owner) = self.cooking_owner.try_lock() else {
            return false;
        };
        let Ok(mut stack) = self.items[slot].try_lock() else {
            return false;
        };
        let Ok(mut total) = self.cooking_total_times[slot].try_lock() else {
            return false;
        };
        let Ok(mut progress) = self.cooking_times[slot].try_lock() else {
            return false;
        };
        if stack.is_empty() || stack.item.id != ingredient.id || *total <= 0 || *progress < *total {
            return false;
        }
        commit();
        *stack = ItemStack::EMPTY.clone();
        *total = 0;
        *progress = 0;
        true
    }

    pub(crate) fn finish_regional_cooking(&self, world: &Arc<World>) {
        self.tick_cooking(world, false);
    }

    fn tick_cooking(&self, world: &Arc<World>, advance_clock: bool) {
        let Ok(_owner) = self.cooking_owner.try_lock() else {
            return;
        };
        let Some(lit) = Self::lit_in(world.get_block_state(&self.position).id) else {
            return;
        };
        if !lit {
            if advance_clock && self.cool_down() {
                self.mark_chunk_dirty(world);
            }
            return;
        }

        let mut changed = false;
        let mut completed = false;

        for slot in 0..Self::SLOT_COUNT {
            let mut total = *self.cooking_total_times[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !advance_clock
                && (total <= 0
                    || *self.cooking_times[slot]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        < total)
            {
                continue;
            }
            let stack = self.items[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if stack.is_empty() {
                continue;
            }

            let Some(recipe) =
                get_cooking_recipe_with_ingredient(stack.item, CookingRecipeKind::CampfireCooking)
            else {
                continue;
            };

            if total <= 0 {
                let Some(started) = self.begin_cooking(world, slot, &stack, recipe.cookingtime)
                else {
                    continue;
                };
                total = started;
            }

            let finished = {
                let mut progress = self.cooking_times[slot]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if advance_clock {
                    *progress = progress.saturating_add(1);
                    changed = true;
                }
                *progress >= total
            };

            if !finished {
                continue;
            }

            let Some(result_item) = Item::from_registry_key(recipe.result.id) else {
                continue;
            };

            let Some(result) = self.cook_result(
                world,
                &stack,
                ItemStack::new(recipe.result.count, result_item),
            ) else {
                continue;
            };
            world.spawn_entity(Self::cooked_item(world, self.position, result));

            let mut stored = self.items[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut total = self.cooking_total_times[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut progress = self.cooking_times[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *stored = ItemStack::EMPTY.clone();
            *total = 0;
            *progress = 0;
            completed = true;
        }

        if completed {
            if let Some(block_entity) = world.get_block_entity(&self.position) {
                world.update_block_entity(&block_entity);
            }
        } else if changed {
            self.mark_chunk_dirty(world);
        }
    }

    fn cook_result(
        &self,
        world: &Arc<World>,
        stack: &ItemStack,
        result: ItemStack,
    ) -> Option<ItemStack> {
        let Some(server) = world.server.upgrade() else {
            return Some(result);
        };
        if !server.content.item(stack.item) || !server.content.item(result.item) {
            return None;
        }
        let mut event = BlockCookEvent::new(self.position, world.clone(), stack.clone(), result);
        server.plugin_manager.fire_blocking(&server, &mut event);
        (!event.cancelled && server.content.item(event.result.item)).then_some(event.result)
    }

    fn begin_cooking(
        &self,
        world: &Arc<World>,
        slot: usize,
        stack: &ItemStack,
        mut total: i32,
    ) -> Option<i32> {
        if let Some(server) = world.server.upgrade() {
            let mut event = CampfireStartEvent::new(
                self.position,
                world.clone(),
                stack.clone(),
                slot as u8,
                total,
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return None;
            }
            total = event.cooking_time;
        }
        *self.cooking_total_times[slot]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = total;
        Some(total)
    }

    fn write_cooking_nbt(&self, nbt: &mut NbtCompound) {
        let mut items = Vec::new();
        let mut cooking_times = Vec::with_capacity(Self::SLOT_COUNT);
        let mut cooking_total_times = Vec::with_capacity(Self::SLOT_COUNT);
        for (slot, item) in self.items.iter().enumerate() {
            let stack = item
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let total = self.cooking_total_times[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let progress = self.cooking_times[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cooking_times.push(*progress);
            cooking_total_times.push(*total);
            if !stack.is_empty() {
                let mut item_nbt = NbtCompound::new();
                item_nbt.put_byte("Slot", slot as i8);
                stack.write_item_stack(&mut item_nbt);
                items.push(NbtTag::Compound(item_nbt));
            }
        }
        nbt.put_list("Items", items);
        nbt.put("CookingTimes", NbtTag::IntArray(cooking_times));
        nbt.put("CookingTotalTimes", NbtTag::IntArray(cooking_total_times));
    }

    fn cool_progress(progress: &mut i32) -> bool {
        let cooled = progress.saturating_sub(2).max(0);
        let changed = cooled != *progress;
        *progress = cooled;
        changed
    }

    fn cool_down(&self) -> bool {
        let mut changed = false;
        for progress in &self.cooking_times {
            let mut progress = progress
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            changed |= Self::cool_progress(&mut progress);
        }
        changed
    }

    fn mark_chunk_dirty(&self, world: &Arc<World>) {
        let chunk_position = self.position.chunk_position();
        let _ = world.level.read_chunk_sync(&chunk_position, |chunk| {
            chunk.mark_dirty(true);
        });
    }

    pub(crate) fn cooked_item(
        world: &Arc<World>,
        position: BlockPos,
        stack: ItemStack,
    ) -> Arc<ItemEntity> {
        let spawn_position = Vector3::new(
            f64::from(position.0.x) + 0.5 + rng().random_range(-0.35..0.35),
            f64::from(position.0.y) + 1.01,
            f64::from(position.0.z) + 0.5 + rng().random_range(-0.35..0.35),
        );
        let entity = Entity::new(world.clone(), spawn_position, &EntityType::ITEM);
        Arc::new(ItemEntity::new(entity, stack))
    }
}

/// Builds the Bedrock block-actor NBT for campfires.
#[must_use]
pub fn build_campfire_actor(position: BlockPos, items: &[ItemStack; 4]) -> NbtCompound {
    let mut builder = super::bedrock::BedrockBlockActorBuilder::new("Campfire", position);
    for (i, item) in items.iter().enumerate() {
        if !item.is_empty() {
            let mut item_comp = NbtCompound::new();
            item_comp.put_string(
                "Name",
                super::bedrock::bedrock_item_name(item.item.registry_key),
            );
            item_comp.put_byte("Count", item.item_count as i8);
            item_comp.put_short("Damage", 0);
            item_comp.put_byte("Slot", i as i8);
            let key = match i {
                0 => "Item1",
                1 => "Item2",
                2 => "Item3",
                _ => "Item4",
            };
            builder = builder.put_compound(key, item_comp);
        }
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regional_campfire_revalidates_and_consumes_a_finished_slot_once() {
        let fire = CampfireBlockEntity::new(BlockPos::new(5, 65, 5));
        *fire.items[0].lock().unwrap() = ItemStack::new(1, &Item::BEEF);
        *fire.cooking_total_times[0].lock().unwrap() = 3;
        *fire.cooking_times[0].lock().unwrap() = 2;
        let mut settings = CampfireLikeProperties::from_state_id(Block::CAMPFIRE.default_state.id);
        settings.lit = true;
        let lit = settings.to_state_id(&Block::CAMPFIRE);

        let ready_count = std::cell::Cell::new(0);
        let ready = |slot, ingredient, result: &RecipeResultStruct| {
            assert_eq!(slot, 0);
            assert_eq!(ingredient, &Item::BEEF);
            assert_eq!(result.id, "minecraft:cooked_beef");
            ready_count.set(ready_count.get() + 1);
        };

        // A busy slot leaves its count unchanged.
        let held = fire.items[0].lock().unwrap();
        assert!(!fire.advance_regional_timers(lit, ready));
        assert_eq!(ready_count.get(), 0);
        drop(held);
        assert!(fire.advance_regional_timers(lit, ready));
        assert!(!fire.advance_regional_timers(lit, ready));
        assert!(!fire.advance_regional_timers(Block::STONE.default_state.id, ready));
        assert_eq!(ready_count.get(), 2);
        let saved = fire.chunk_data_nbt().unwrap();
        assert_eq!(saved.get_int_array("CookingTimes").unwrap(), &[3, 0, 0, 0]);
        assert_eq!(saved.get_list("Items").unwrap().len(), 1);

        settings.lit = false;
        let unlit = settings.to_state_id(&Block::CAMPFIRE);
        let commits = std::cell::Cell::new(0);
        let commit = || commits.set(commits.get() + 1);
        assert!(!fire.finish_regional_slot(unlit, 0, &Item::BEEF, commit));
        assert!(!fire.finish_regional_slot(lit, 0, &Item::PORKCHOP, commit));
        assert!(fire.finish_regional_slot(lit, 0, &Item::BEEF, commit));
        assert!(!fire.finish_regional_slot(lit, 0, &Item::BEEF, commit));
        assert_eq!(commits.get(), 1);
        let cooked = fire.chunk_data_nbt().unwrap();
        assert_eq!(cooked.get_int_array("CookingTimes").unwrap(), &[0, 0, 0, 0]);
        assert_eq!(
            cooked.get_int_array("CookingTotalTimes").unwrap(),
            &[0, 0, 0, 0]
        );
        assert!(cooked.get_list("Items").unwrap().is_empty());

        let reloaded = CampfireBlockEntity::from_nbt(&saved, fire.position);
        assert!(!reloaded.advance_regional_timers(lit, ready));
        assert!(reloaded.advance_regional_timers(unlit, ready));
        assert_eq!(ready_count.get(), 3);
        assert_eq!(*reloaded.cooking_times[0].lock().unwrap(), 1);
    }

    #[test]
    fn campfire_actor_builder() {
        let pos = BlockPos::new(5, 65, 5);
        let beef = ItemStack::new(1, &Item::BEEF);
        let pork = ItemStack::new(1, &Item::PORKCHOP);
        let items = [
            beef,
            ItemStack::EMPTY.clone(),
            pork,
            ItemStack::EMPTY.clone(),
        ];
        let nbt = build_campfire_actor(pos, &items);

        assert_eq!(nbt.get_string("id"), Some("Campfire"));
        let item1 = nbt.get_compound("Item1").expect("Item1 missing");
        assert_eq!(item1.get_string("Name"), Some("minecraft:beef"));
        assert_eq!(item1.get_byte("Count"), Some(1));
        assert_eq!(item1.get_byte("Slot"), Some(0));

        assert!(nbt.get_compound("Item2").is_none());

        let item3 = nbt.get_compound("Item3").expect("Item3 missing");
        assert_eq!(item3.get_string("Name"), Some("minecraft:porkchop"));
        assert_eq!(item3.get_byte("Count"), Some(1));
        assert_eq!(item3.get_byte("Slot"), Some(2));
    }
}

use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::recipes::RecipeIngredientTypes;
use sculith_inventory::crafting::crafting_inventory::CraftingInventory;
use sculith_inventory::crafting::recipes::RecipeMatcher;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_protocol::codec::recipe::OwnedRecipeIngredient;

#[derive(Clone, Copy)]
pub enum GenericIngredient<'a> {
    Vanilla(&'a RecipeIngredientTypes),
    Dynamic(&'a OwnedRecipeIngredient),
}

impl GenericIngredient<'_> {
    #[must_use]
    pub fn match_item(&self, item: &Item) -> bool {
        match self {
            Self::Vanilla(v) => v.match_item(item),
            Self::Dynamic(d) => d.match_item(item),
        }
    }
}

pub fn take_n_ingredient(
    inventory: &PlayerInventory,
    ingredient: &GenericIngredient<'_>,
    count: u8,
) -> ItemStack {
    let mut taken = 0u8;
    let mut result: Option<ItemStack> = None;

    let mut main_inventory = inventory
        .main_inventory
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for stack in main_inventory.iter_mut() {
        if !stack.is_empty() && ingredient.match_item(stack.item) {
            if let Some(existing) = &result
                && !existing.are_items_and_components_equal(stack)
            {
                continue;
            }
            let max_stack = result
                .as_ref()
                .map_or_else(|| stack.get_max_stack_size(), ItemStack::get_max_stack_size);
            let target_count = count.min(max_stack);
            if taken >= target_count {
                break;
            }
            let to_take = (target_count - taken).min(stack.item_count);
            let sub_stack = stack.split(to_take);
            taken += sub_stack.item_count;

            match &mut result {
                None => result = Some(sub_stack),
                Some(r) => r.item_count += sub_stack.item_count,
            }

            if taken >= target_count {
                break;
            }
        }
    }
    result.unwrap_or_else(|| ItemStack::EMPTY.clone())
}

pub fn compute_biggest_craftable(
    ingredients: &[GenericIngredient<'_>],
    inventory: &PlayerInventory,
) -> u8 {
    let main = inventory
        .main_inventory
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    plan(ingredients, main.as_slice(), 64).map_or(0, |(count, _)| count)
}

const SOURCES: usize = PlayerInventory::MAIN_SIZE + 9;

// Only stacks with equal components may supply the same grid cell. Each
// representative slot can supply several cells when enough items are present.
fn plan(
    ingredients: &[GenericIngredient<'_>],
    main: &[ItemStack],
    limit: u8,
) -> Option<(u8, [usize; 9])> {
    let mut masks = [0u64; 9];
    let choices = masks.get_mut(..ingredients.len())?;
    let mut totals = [0u16; SOURCES];
    let totals = totals.get_mut(..main.len())?;
    for (i, stack) in main.iter().enumerate().filter(|(_, s)| !s.is_empty()) {
        if let Some(other) =
            (0..i).find(|&j| totals[j] != 0 && stack.are_items_and_components_equal(&main[j]))
        {
            totals[other] += u16::from(stack.item_count);
            continue;
        }
        totals[i] = u16::from(stack.item_count);
        for (mask, ingredient) in choices.iter_mut().zip(ingredients) {
            if ingredient.match_item(stack.item) {
                *mask |= 1 << i;
            }
        }
    }
    if choices.contains(&0) {
        return None;
    }
    let mut best = None;
    let (mut low, mut high) = (1u8, limit.min(99));
    while low <= high {
        let count = low.midpoint(high);
        let mut capacity = [0u8; SOURCES];
        for (i, &total) in totals.iter().enumerate() {
            if total >= u16::from(count) && main[i].get_max_stack_size() >= count {
                capacity[i] = (total / u16::from(count)).min(9) as u8;
            }
        }
        if let Some(sources) = RecipeMatcher::assign(choices, &capacity) {
            best = Some((count, sources));
            low = count + 1;
        } else {
            high = count - 1;
        }
    }
    best
}

/// Plan and remove under one inventory lock. Never take only part of a recipe.
fn take_for_grid(
    ingredients: &[GenericIngredient<'_>],
    main: &mut [ItemStack],
    limit: u8,
) -> Vec<ItemStack> {
    let Some((count, sources)) = plan(ingredients, main, limit) else {
        return Vec::new();
    };
    let output: Vec<_> = sources[..ingredients.len()]
        .iter()
        .map(|&i| main[i].copy_with_count(count))
        .collect();
    for target in &output {
        let mut left = count;
        for stack in main.iter_mut() {
            if !stack.is_empty() && stack.are_items_and_components_equal(target) {
                let n = stack.item_count.min(left);
                stack.decrement(n);
                left -= n;
                if left == 0 {
                    break;
                }
            }
        }
    }
    output
}

fn return_inputs(leftovers: &mut [ItemStack], storage: &mut [ItemStack]) -> bool {
    for stack in leftovers.iter_mut().filter(|s| !s.is_empty()) {
        if stack.item_count > stack.get_max_stack_size() {
            return false;
        }
        for target in storage.iter_mut() {
            if !target.is_empty() && target.are_items_and_components_equal(stack) {
                let room = target
                    .get_max_stack_size()
                    .saturating_sub(target.item_count);
                let n = stack.item_count.min(room);
                target.increment(n);
                stack.decrement(n);
                if stack.is_empty() {
                    break;
                }
            }
        }
        if !stack.is_empty() {
            let Some(empty) = storage.iter_mut().find(|s| s.is_empty()) else {
                return false;
            };
            std::mem::swap(stack, empty);
        }
    }
    true
}

// After a failed return, prefer ingredient groups that can empty more
// storage slots. Identical items with different components cannot be merged.
fn retry_order(
    order: &mut [usize; PlayerInventory::MAIN_SIZE],
    main: &[ItemStack],
    ingredients: &[GenericIngredient<'_>],
    count: u8,
) {
    order.sort_unstable_by_key(|&i| (main[i].item_count, i));
    if ingredients.len() == 1 && count == 1 {
        return;
    }
    // This only ranks the bounded second attempt. The matcher still checks
    // which cells each group can actually supply, including alternatives.
    let mut freed = [0u8; PlayerInventory::MAIN_SIZE];
    for (pos, &i) in order.iter().enumerate() {
        if main[i].is_empty() {
            continue;
        }
        let cells = ingredients
            .iter()
            .filter(|ing| ing.match_item(main[i].item))
            .count();
        let mut remaining = cells * usize::from(count);
        for &j in &order[pos..] {
            let size = usize::from(main[j].item_count);
            if size > remaining {
                break;
            }
            if main[j].are_items_and_components_equal(&main[i]) {
                freed[i] += 1;
                remaining -= size;
            }
        }
    }
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(freed[i]), main[i].item_count, i));
}

// Take ingredients from the existing grid first. An input that no longer
// belongs there must fit back into storage after the new recipe has been paid.
pub(super) fn place_grid(
    inventory: &PlayerInventory,
    crafting: &CraftingInventory,
    ingredient_slots: &[Option<GenericIngredient<'_>>],
    shapeless: bool,
    use_max: bool,
) -> bool {
    // Same order as player saves. A busy grid is never partially cleared.
    let Ok(mut grid) = crafting.items.try_write() else {
        return false;
    };
    let Ok(mut main) = inventory.main_inventory.try_write() else {
        return false;
    };
    if grid.len() != ingredient_slots.len() || !matches!(grid.len(), 4 | 9) {
        return false;
    }
    let active: Vec<_> = ingredient_slots.iter().flatten().copied().collect();
    let limit = if use_max {
        64
    } else {
        let matches = if shapeless {
            RecipeMatcher::shapeless(&active, grid.iter(), |ingredient, stack| {
                ingredient.match_item(stack.item)
            })
        } else {
            ingredient_slots
                .iter()
                .zip(grid.iter())
                .all(|(ingredient, stack)| {
                    ingredient.map_or_else(
                        || stack.is_empty(),
                        |required| !stack.is_empty() && required.match_item(stack.item),
                    )
                })
        };
        if matches {
            grid.iter()
                .filter(|stack| !stack.is_empty())
                .map(|stack| stack.item_count)
                .min()
                .unwrap_or(0)
                .saturating_add(1)
        } else {
            1
        }
    };

    let placed = if grid.iter().all(ItemStack::is_empty) {
        let placed = take_for_grid(&active, main.as_mut_slice(), limit);
        if placed.is_empty() {
            return false;
        }
        placed
    } else {
        let mut order: [usize; PlayerInventory::MAIN_SIZE] = std::array::from_fn(|i| i);
        if main.iter().all(|stack| !stack.is_empty()) {
            order.sort_unstable_by_key(|&i| (main[i].item_count, i));
        }
        let mut staged = Vec::with_capacity(grid.len() + main.len());
        let mut retried = false;
        let placed = loop {
            staged.clear();
            staged.extend(grid.iter().chain(order.iter().map(|&i| &main[i])).cloned());
            let placed = take_for_grid(&active, &mut staged, limit);
            if placed.is_empty() {
                return false;
            }
            let (leftovers, storage) = staged.split_at_mut(grid.len());
            if return_inputs(leftovers, storage) {
                break placed;
            }
            if retried {
                return false;
            }
            let previous = order;
            retry_order(&mut order, main.as_slice(), &active, placed[0].item_count);
            if order == previous {
                return false;
            }
            retried = true;
        };
        for (i, item) in order.into_iter().zip(&mut staged[grid.len()..]) {
            std::mem::swap(&mut main[i], item);
        }
        placed
    };
    grid.fill_with(|| ItemStack::EMPTY.clone());
    let destinations = ingredient_slots
        .iter()
        .enumerate()
        .filter(|(_, ing)| ing.is_some());
    for ((idx, _), stack) in destinations.zip(placed) {
        grid[idx] = stack;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_grid_returns_inputs_only_when_the_whole_exchange_fits() {
        use sculith_inventory::Inventory;
        let ingredient = OwnedRecipeIngredient::Simple("minecraft:diamond".into());
        let named = |count| {
            let mut stack = ItemStack::new(count, &Item::EMERALD);
            stack.set_custom_name("Reserve".into());
            stack
        };
        for side in [2, 3] {
            let inventory =
                PlayerInventory::new(std::sync::Arc::default(), std::sync::Arc::default());
            let grid = CraftingInventory::new(side, side);
            let mut slots = vec![None; grid.size()];
            slots[0] = Some(GenericIngredient::Dynamic(&ingredient));
            let click = || place_grid(&inventory, &grid, &slots, true, false);
            assert!(!click());
            inventory.set_slot(0, ItemStack::new(2, &Item::DIAMOND));
            assert!(click());
            assert_eq!(grid.get_stack(0).item_count, 1);
            assert!(click());
            assert_eq!(grid.get_stack(0).item_count, 2);
            assert!(inventory.get_slot(0).is_empty());

            for i in 0..PlayerInventory::MAIN_SIZE {
                inventory.set_slot(i, ItemStack::new(64, &Item::DIRT));
            }
            let old = named(3);
            grid.set_stack(0, old.clone());
            inventory.set_slot(0, ItemStack::new(2, &Item::DIAMOND));
            inventory.set_slot(1, named(62));
            inventory.set_slot(2, ItemStack::new(1, &Item::EMERALD));
            let before = inventory.get_slot(0);
            assert!(!click());
            assert_eq!(grid.get_stack(0).uid, old.uid);
            assert!(grid.get_stack(0).are_equal(&old));
            assert!(inventory.get_slot(1).are_equal(&named(62)));
            assert_eq!(inventory.get_slot(0).uid, before.uid);
            assert!(inventory.get_slot(0).are_equal(&before));

            // One free slot after consumption plus two units of merge room.
            inventory.set_slot(3, ItemStack::new(1, &Item::DIAMOND));
            assert!(click());
            assert!(
                grid.get_stack(0)
                    .are_equal(&ItemStack::new(1, &Item::DIAMOND))
            );
            assert!(inventory.get_slot(0).are_equal(&before));
            assert!(inventory.get_slot(1).are_equal(&named(64)));
            assert!(inventory.get_slot(3).are_equal(&named(1)));
            assert_eq!(inventory.get_slot(3).uid, old.uid);
            assert!(
                inventory
                    .get_slot(2)
                    .are_equal(&ItemStack::new(1, &Item::EMERALD))
            );
        }
    }

    #[test]
    fn recipe_uses_the_stack_that_makes_space_for_all_old_inputs() {
        use sculith_inventory::Inventory;

        let ingredient = OwnedRecipeIngredient::Simple("minecraft:echo_shard".into());
        for side in [2, 3] {
            let grid = CraftingInventory::new(side, side);
            let mut slots = vec![None; grid.size()];
            slots[0] = Some(GenericIngredient::Dynamic(&ingredient));
            for (small, large) in [(0, 1), (1, 0)] {
                let inventory =
                    PlayerInventory::new(std::sync::Arc::default(), std::sync::Arc::default());
                let last = PlayerInventory::MAIN_SIZE - 1;
                for slot in 2..last {
                    inventory.set_slot(slot, ItemStack::new(64, &Item::DIRT));
                }
                inventory.set_slot(small, ItemStack::new(1, &Item::ECHO_SHARD));
                inventory.set_slot(large, ItemStack::new(2, &Item::ECHO_SHARD));
                grid.set_stack(0, ItemStack::new(1, &Item::NETHER_STAR));
                grid.set_stack(1, ItemStack::new(1, &Item::COAL));
                assert!(
                    place_grid(&inventory, &grid, &slots, true, false),
                    "side {side}, small {small}"
                );
                assert_eq!(grid.get_stack(0).item, &Item::ECHO_SHARD);
                assert_eq!(grid.get_stack(0).item_count, 1);
                assert!(grid.get_stack(1).is_empty());
                assert_eq!(inventory.get_slot(large).item_count, 2);
                assert_eq!(inventory.get_slot(large).item, &Item::ECHO_SHARD);
                let returned = [inventory.get_slot(small), inventory.get_slot(last)];
                for item in [&Item::NETHER_STAR, &Item::COAL] {
                    assert!(
                        returned
                            .iter()
                            .any(|stack| stack.item == item && stack.item_count == 1)
                    );
                }
                for slot in 2..last {
                    assert_eq!(inventory.get_slot(slot).item, &Item::DIRT);
                    assert_eq!(inventory.get_slot(slot).item_count, 64);
                }
            }
        }
    }

    #[test]
    fn displaced_inputs_need_space_for_each_distinct_stack() {
        use sculith_inventory::Inventory;

        let shard = OwnedRecipeIngredient::Simple("minecraft:echo_shard".into());
        let old = [
            &Item::COAL,
            &Item::NETHER_STAR,
            &Item::FLINT,
            &Item::GOLD_INGOT,
        ];
        let last = PlayerInventory::MAIN_SIZE - 1;
        for side in [2, 3] {
            for (cells, count, plain_slots) in [(1, 6, 3), (4, 1, 2)] {
                for named_first in [false, true] {
                    let grid = CraftingInventory::new(side, side);
                    let inventory =
                        PlayerInventory::new(std::sync::Arc::default(), std::sync::Arc::default());
                    let mut slots = vec![None; grid.size()];
                    slots[..cells].fill(Some(GenericIngredient::Dynamic(&shard)));
                    for (i, item) in old.iter().take(plain_slots + 1).enumerate() {
                        grid.set_stack(i, ItemStack::new(1, item));
                    }
                    // Both groups can pay. Only the plain shards empty enough
                    // slots for the old grid when one storage slot is free.
                    let mut named =
                        ItemStack::new(if cells == 1 { 5 } else { 4 }, &Item::ECHO_SHARD);
                    named.set_custom_name("Reserve".into());
                    let first = if named_first { 2 } else { 0 };
                    let reserved = if named_first { 0 } else { plain_slots };
                    for i in first..first + plain_slots {
                        inventory.set_slot(i, ItemStack::new(2, &Item::ECHO_SHARD));
                    }
                    inventory.set_slot(reserved, named.copy_with_count(1));
                    inventory.set_slot(reserved + 1, named);
                    for i in plain_slots + 2..=last {
                        inventory.set_slot(i, ItemStack::new(64, &Item::DIRT));
                    }
                    let place = || place_grid(&inventory, &grid, &slots, true, cells == 1);
                    let before = inventory
                        .main_inventory
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let displaced: Vec<_> = (0..grid.size()).map(|i| grid.get_stack(i)).collect();
                    let same = |a: &ItemStack, b: &ItemStack| a.are_equal(b) && a.uid == b.uid;
                    assert!(!place());
                    for (i, stack) in before.iter().enumerate() {
                        assert!(same(&inventory.get_slot(i), stack));
                    }
                    for (i, stack) in displaced.iter().enumerate() {
                        assert!(same(&grid.get_stack(i), stack));
                    }
                    inventory.set_slot(last, ItemStack::EMPTY.clone());
                    assert!(
                        place(),
                        "side={side}, cells={cells}, named_first={named_first}"
                    );
                    let expected = ItemStack::new(count, &Item::ECHO_SHARD);
                    assert!((0..cells).all(|i| grid.get_stack(i).are_equal(&expected)));
                    assert!((cells..grid.size()).all(|i| grid.get_stack(i).is_empty()));
                    for i in [reserved, reserved + 1] {
                        assert!(same(&inventory.get_slot(i), &before[i]));
                    }
                    for stack in displaced.iter().take(plain_slots + 1) {
                        assert!(
                            (first..first + plain_slots)
                                .chain([last])
                                .any(|i| same(&inventory.get_slot(i), stack))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn book_reserves_specific_inputs_for_single_and_max_placement() {
        let either = OwnedRecipeIngredient::OneOf(vec![
            "minecraft:emerald".into(),
            "minecraft:diamond".into(),
        ]);
        let emerald = OwnedRecipeIngredient::Simple("minecraft:emerald".into());
        let ingredients = [
            GenericIngredient::Dynamic(&either),
            GenericIngredient::Dynamic(&emerald),
        ];
        for (limit, count) in [(1, 1), (64, 3)] {
            let mut main: [ItemStack; PlayerInventory::MAIN_SIZE] =
                std::array::from_fn(|_| ItemStack::EMPTY.clone());
            main[0] = ItemStack::new(count, &Item::EMERALD);
            main[1] = ItemStack::new(1, &Item::DIAMOND);
            main[2] = ItemStack::new(2, &Item::DIAMOND);
            main[3] = ItemStack::new(1, &Item::DIAMOND);
            main[3].set_custom_name("Reserve".into());
            let placed = take_for_grid(&ingredients, &mut main, limit);
            assert_eq!(placed.len(), 2);
            assert!(placed[0].are_equal(&ItemStack::new(count, &Item::DIAMOND)));
            assert!(placed[1].are_equal(&ItemStack::new(count, &Item::EMERALD)));
            assert_eq!(main[3].item_count, 1);
            assert_eq!(
                main[..3].iter().map(|s| s.item_count).sum::<u8>(),
                3 - count
            );
            let before = main.clone();
            assert!(take_for_grid(&ingredients, &mut main, limit).is_empty());
            assert!(
                main.iter()
                    .zip(&before)
                    .all(|(a, b)| a.uid == b.uid && a.are_equal(b))
            );
        }
    }
}

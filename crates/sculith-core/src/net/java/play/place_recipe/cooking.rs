use crate::{
    block::entities::{
        blasting_furnace::BlastingFurnaceBlockEntity, furnace::FurnaceBlockEntity,
        smoker::SmokerBlockEntity,
    },
    net::java::recipe_helper::GenericIngredient,
};
use sculith_data::{item::Item, item_stack::ItemStack, screen::WindowType};
use sculith_inventory::{
    Inventory, player::player_inventory::PlayerInventory, screen_handler::SharedScreenHandler,
};

pub(super) fn clicked_input(screen: &SharedScreenHandler) -> Option<ItemStack> {
    let handler = screen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match handler.window_type()? {
        WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker => Some(
            handler
                .get_behaviour()
                .slots
                .first()?
                .get_inventory()
                .get_stack(0),
        ),
        _ => None,
    }
}

// The caller pins the active menu. Hold the player's main inventory through the
// compare-and-swap of the real appliance input. Neither step may spawn a drop
// or call a listener. In particular, arbitrary Inventory implementations do
// not get a remove_stack/set_stack fallback.
pub(super) fn place(
    window: WindowType,
    appliance: &dyn Inventory,
    expected: &ItemStack,
    main: &mut [ItemStack; PlayerInventory::MAIN_SIZE],
    ingredient: GenericIngredient<'_>,
    use_max: bool,
    enabled: impl Fn(&Item) -> bool,
) -> bool {
    let mut after = (*main).clone();
    let Some(next) = stage(&mut after, expected, ingredient, use_max, enabled) else {
        return false;
    };
    let entity = appliance.as_any();
    let replaced = match window {
        WindowType::Furnace => entity
            .downcast_ref::<FurnaceBlockEntity>()
            .is_some_and(|block| block.try_replace_recipe_input(expected, next)),
        WindowType::BlastFurnace => entity
            .downcast_ref::<BlastingFurnaceBlockEntity>()
            .is_some_and(|block| block.try_replace_recipe_input(expected, next)),
        WindowType::Smoker => entity
            .downcast_ref::<SmokerBlockEntity>()
            .is_some_and(|block| block.try_replace_recipe_input(expected, next)),
        _ => false,
    };
    if replaced {
        *main = after;
    }
    replaced
}

fn stage(
    main: &mut [ItemStack],
    old: &ItemStack,
    ingredient: GenericIngredient<'_>,
    use_max: bool,
    enabled: impl Fn(&Item) -> bool,
) -> Option<ItemStack> {
    let accepts = |stack: &ItemStack| {
        !stack.is_empty() && enabled(stack.item) && ingredient.match_item(stack.item)
    };
    let topping_up = accepts(old);
    let mut input = if topping_up {
        old.clone()
    } else {
        // Taking the last ingredient in a slot can free room for the old input.
        let source = main
            .iter_mut()
            .filter(|s| accepts(s))
            .min_by_key(|s| s.item_count)?;
        source.split(1)
    };
    let capacity = input.get_max_stack_size().min(99);
    if input.item_count > capacity {
        return None;
    }
    let target = if use_max {
        capacity
    } else if topping_up {
        capacity.min(input.item_count.saturating_add(1))
    } else {
        1
    };
    for stack in &mut *main {
        if input.item_count >= target {
            break;
        }
        if !stack.is_empty() && stack.are_items_and_components_equal(&input) {
            let amount = stack.item_count.min(target - input.item_count);
            stack.decrement(amount);
            input.increment(amount);
        }
    }
    if topping_up && input.item_count == old.item_count {
        return None;
    }
    if !topping_up && !old.is_empty() {
        let mut remaining = old.clone();
        for stack in &mut *main {
            if stack.is_empty() || !stack.are_items_and_components_equal(old) {
                continue;
            }
            let room = stack.get_max_stack_size().saturating_sub(stack.item_count);
            let amount = remaining.item_count.min(room);
            stack.increment(amount);
            remaining.decrement(amount);
            if remaining.is_empty() {
                break;
            }
        }
        if !remaining.is_empty() {
            *main.iter_mut().find(|s| s.is_empty())? = remaining;
        }
    }
    Some(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::entities::furnace_like_block_entity::CookingBlockEntityBase;
    use sculith_data::recipes::{CookingRecipeKind, get_cooking_recipe_with_ingredient};
    use sculith_protocol::codec::recipe::OwnedRecipeIngredient;
    use sculith_util::math::position::BlockPos;

    fn named(count: u8, item: &'static Item) -> ItemStack {
        let mut stack = ItemStack::new(count, item);
        stack.set_custom_name("Keep this".to_owned());
        stack
    }

    fn assert_same(a: &ItemStack, b: &ItemStack) {
        assert_eq!(a.uid, b.uid);
        assert!(a.are_equal(b));
    }

    #[test]
    fn full_inventory_returns_every_item_or_changes_nothing_on_all_stoves() {
        let pos = BlockPos::new(1, 64, 1);
        let machines: [(WindowType, Box<dyn Inventory>); 3] = [
            (WindowType::Furnace, Box::new(FurnaceBlockEntity::new(pos))),
            (
                WindowType::BlastFurnace,
                Box::new(BlastingFurnaceBlockEntity::new(pos)),
            ),
            (WindowType::Smoker, Box::new(SmokerBlockEntity::new(pos))),
        ];
        let iron = OwnedRecipeIngredient::Simple("minecraft:raw_iron".to_owned());
        for (window, machine) in machines {
            let old = named(4, &Item::RAW_GOLD);
            let fuel = ItemStack::new(3, &Item::COAL);
            let output = named(2, &Item::DIAMOND);
            machine.set_stack(0, old.clone());
            machine.set_stack(1, fuel.clone());
            machine.set_stack(2, output.clone());
            let mut main = std::array::from_fn(|_| ItemStack::new(64, &Item::DIRT));
            main[0] = ItemStack::new(2, &Item::RAW_IRON);
            main[1] = named(62, &Item::RAW_GOLD);
            main[2] = ItemStack::new(1, &Item::RAW_GOLD);
            let before = main.clone();
            let attempt = |main: &mut [ItemStack; PlayerInventory::MAIN_SIZE]| {
                place(
                    window,
                    machine.as_ref(),
                    &old,
                    main,
                    GenericIngredient::Dynamic(&iron),
                    false,
                    |_| true,
                )
            };
            // Two can merge, two have nowhere to go. Plain raw gold is not a match.
            assert!(!attempt(&mut main));
            assert_same(&machine.get_stack(0), &old);
            for (a, b) in main.iter().zip(&before) {
                assert_same(a, b);
            }

            // A single iron now frees a slot in this same transaction.
            main[3] = ItemStack::new(1, &Item::RAW_IRON);
            assert!(attempt(&mut main));
            assert_same(&main[0], &before[0]);
            assert!(main[1].are_equal(&named(64, &Item::RAW_GOLD)));
            assert_same(&main[2], &before[2]);
            assert!(main[3].are_equal(&named(2, &Item::RAW_GOLD)));
            assert_eq!(main[3].uid, old.uid);
            assert!(
                machine
                    .get_stack(0)
                    .are_equal(&ItemStack::new(1, &Item::RAW_IRON))
            );
            assert_same(&machine.get_stack(1), &fuel);
            assert_same(&machine.get_stack(2), &output);
        }
    }

    #[test]
    fn rejected_placements_preserve_the_source_and_callback_replacement() -> Result<(), &'static str>
    {
        let machine = FurnaceBlockEntity::new(BlockPos::new(1, 64, 1));
        let old = named(3, &Item::RAW_GOLD);
        machine.set_stack(0, old.clone());
        let iron = OwnedRecipeIngredient::Simple("minecraft:raw_iron".to_owned());
        let mut main = std::array::from_fn(|_| ItemStack::EMPTY.clone());
        let attempt = |main: &mut [ItemStack; PlayerInventory::MAIN_SIZE], enabled: bool| {
            place(
                WindowType::Furnace,
                &machine,
                &old,
                main,
                GenericIngredient::Dynamic(&iron),
                true,
                |_| enabled,
            )
        };
        assert!(!attempt(&mut main, true));
        let source = named(2, &Item::RAW_IRON);
        main[4] = source.clone();
        assert!(!attempt(&mut main, false));
        let busy = machine.items.read().map_err(|_| "items")?;
        assert!(!attempt(&mut main, true));
        drop(busy);
        assert_same(&machine.get_stack(0), &old);
        // Identical components with another stack ID still belong to the callback.
        let replacement = old.copy_with_count(old.item_count);
        machine.set_stack(0, replacement.clone());
        assert!(!attempt(&mut main, true));
        assert_same(&machine.get_stack(0), &replacement);
        assert_same(&main[4], &source);
        assert_eq!(main.iter().filter(|s| !s.is_empty()).count(), 1);
        Ok(())
    }

    #[test]
    fn vanilla_top_up_preserves_progress_components_and_stack_limit() -> Result<(), &'static str> {
        let machine = FurnaceBlockEntity::new(BlockPos::new(1, 64, 1));
        let recipe =
            get_cooking_recipe_with_ingredient(&Item::RAW_IRON, CookingRecipeKind::Smelting)
                .ok_or("raw iron recipe")?;
        let old = named(60, &Item::RAW_IRON);
        machine.set_stack(0, old.clone());
        machine.set_cooking_time_spent(11);
        let mut main = std::array::from_fn(|_| ItemStack::EMPTY.clone());
        main[0] = ItemStack::new(40, &Item::RAW_IRON);
        main[1] = named(8, &Item::RAW_IRON);
        for (use_max, count) in [(false, 61), (true, 64)] {
            assert!(place(
                WindowType::Furnace,
                &machine,
                &machine.get_stack(0),
                &mut main,
                GenericIngredient::Vanilla(&recipe.ingredient),
                use_max,
                |_| true
            ));
            assert!(
                machine
                    .get_stack(0)
                    .are_equal(&named(count, &Item::RAW_IRON))
            );
            assert_eq!(machine.get_stack(0).uid, old.uid);
            assert_eq!(machine.get_cooking_time_spent(), 11);
            assert_eq!(main[0].item_count, 40);
            assert_eq!(main[1].item_count, 68 - count);
        }
        Ok(())
    }
}

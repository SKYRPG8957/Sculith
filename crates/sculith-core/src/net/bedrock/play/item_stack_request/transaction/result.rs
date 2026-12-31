use std::sync::Arc;

use super::super::super::player_inventory::{craft_count, craft_grid_slots};
use super::super::{
    AnvilScreenHandler, GrindstoneScreenHandler, LoomScreenHandler, StonecutterScreenHandler,
    recipe,
};
use super::{
    Action, BedrockClient, Check, ItemStack, ItemStackRequest, Name, Player, ScreenHandler,
    SlotUpdate, WindowType, record_specialized_container_input_updates, report,
};
use sculith_data::item::{Item, JavaToBedrockItemMapping};
use sculith_inventory::{Inventory, SimpleInventory, screen_handler::InventoryPlayer};

pub(super) fn already_paid(screen: &dyn ScreenHandler) -> bool {
    matches!(
        screen.window_type(),
        Some(
            WindowType::Furnace
                | WindowType::BlastFurnace
                | WindowType::Smoker
                | WindowType::BrewingStand
        )
    )
}

// Selections affect previews and, in the anvil's case, the cost of taking
// the result. Do not change the live menu until every destination is valid.
pub(super) enum Selection<'a> {
    Stone {
        index: u8,
        output: ItemStack,
        repeats: u8,
    },
    Grid {
        output: ItemStack,
        repeats: u8,
    },
    Rename(&'a str),
    Grind,
    Weave(&'a str),
}

impl<'a> Selection<'a> {
    pub(super) const fn requires_delivery(&self) -> bool {
        matches!(self, Self::Stone { .. } | Self::Grid { .. })
    }

    pub(super) fn prepare(
        client: &BedrockClient,
        player: &Player,
        screen: &dyn ScreenHandler,
        request: &'a ItemStackRequest,
        action: &'a Action,
    ) -> Check<Self> {
        match action {
            Action::CraftRecipe {
                recipe_id,
                repetitions,
            }
            | Action::CraftRecipeAuto {
                recipe_id,
                repetitions,
            } => {
                let legacy = !client.uses_26_70_layout();
                screen
                    .as_any()
                    .downcast_ref::<StonecutterScreenHandler>()
                    .map_or_else(
                        || Self::grid(player, screen, recipe_id.0, *repetitions, legacy),
                        |stone| {
                            Self::stone(player, stone, recipe_id.0, (*repetitions).max(1), legacy)
                        },
                    )
            }
            Action::Optional {
                filter_string_index,
                ..
            } if screen.as_any().is::<AnvilScreenHandler>() => {
                let name = request
                    .filter_strings
                    .get(*filter_string_index as usize)
                    .or_else(|| request.filter_strings.first())
                    .map_or("", String::as_str);
                Ok(Self::Rename(name))
            }
            Action::Grindstone { .. } if screen.as_any().is::<GrindstoneScreenHandler>() => {
                Ok(Self::Grind)
            }
            Action::Loom { pattern_id, .. } if screen.as_any().is::<LoomScreenHandler>() => {
                Ok(Self::Weave(pattern_id))
            }
            _ => Err(()),
        }
    }

    fn stone(
        player: &Player,
        stone: &StonecutterScreenHandler,
        id: u32,
        repeats: u8,
        legacy: bool,
    ) -> Check<Self> {
        let input = stone.input_inventory.get_stack(0);
        if input.is_empty() || input.item_count < repeats {
            return Err(());
        }
        let available = stone.get_available_recipes(&input);
        let server = player.world().server.upgrade();
        let index = recipe::stonecutter_output_for_recipe_id(
            server.as_deref().map(|s| s.recipe_manager.as_ref()),
            id,
            legacy,
        )
        .and_then(|(out_id, aux)| {
            available.iter().position(|entry| {
                let key = entry
                    .result_id
                    .strip_prefix("minecraft:")
                    .unwrap_or(&entry.result_id);
                Item::from_registry_key(key)
                    .and_then(|item| JavaToBedrockItemMapping::from_java_item_id(item.id))
                    .is_some_and(|m| m.bedrock_item.id == out_id && m.bedrock_data == aux)
            })
        })
        .unwrap_or(id as usize);
        let output = available.get(index).ok_or(())?.assemble();
        let index = u8::try_from(index).map_err(|_| ())?;
        if index == u8::MAX {
            return Err(());
        }
        Ok(Self::Stone {
            index,
            output,
            repeats,
        })
    }

    // Only recipes with crafting remainders reach this fallback. Reserve the full
    // number of inputs before allowing any remainder or crafted stat to escape.
    fn grid(
        player: &Player,
        screen: &dyn ScreenHandler,
        id: u32,
        repeats: u8,
        legacy: bool,
    ) -> Check<Self> {
        let (size, _) = craft_grid_slots(screen).ok_or(())?;
        let slots = &screen.get_behaviour().slots;
        let result = slots.first().ok_or(())?;
        let output = result.get_cloned_stack();
        let inputs: Vec<_> = slots
            .get(1..=size)
            .ok_or(())?
            .iter()
            .map(|slot| slot.get_cloned_stack())
            .collect();
        if repeats == 0
            || repeats > result.get_max_item_count()
            || inputs
                .iter()
                .filter(|s| !s.is_empty())
                .any(|s| s.item_count < repeats)
        {
            return Err(());
        }
        let server = player.world().server.upgrade().ok_or(())?;
        if !server.content.item(output.item)
            || (id >= recipe::FIRST_DYNAMIC
                && !recipe::matches_dynamic_grid(
                    &server.recipe_manager,
                    id,
                    legacy,
                    &inputs,
                    &output,
                    1,
                ))
        {
            return Err(());
        }
        Ok(Self::Grid { output, repeats })
    }

    pub(super) fn apply(&self, player: &Player, screen: &mut dyn ScreenHandler) -> Check {
        match self {
            Self::Stone { index, .. } => {
                screen
                    .as_any()
                    .downcast_ref::<StonecutterScreenHandler>()
                    .ok_or(())?
                    .set_selected_recipe(*index);
            }
            Self::Rename(name) => {
                screen
                    .as_any_mut()
                    .downcast_mut::<AnvilScreenHandler>()
                    .ok_or(())?
                    .set_item_name(name, player.has_infinite_materials());
            }
            Self::Grind => screen
                .as_any_mut()
                .downcast_mut::<GrindstoneScreenHandler>()
                .ok_or(())?
                .create_result(),
            Self::Weave(pattern) => screen
                .as_any_mut()
                .downcast_mut::<LoomScreenHandler>()
                .ok_or(())?
                .select_pattern(pattern),
            Self::Grid { .. } => {}
        }
        Ok(())
    }
}

pub(super) struct Delivery {
    index: usize,
    unit: ItemStack,
    repeats: u8,
    left: u8,
}

impl Delivery {
    pub(super) fn new(
        player: &Player,
        screen: &dyn ScreenHandler,
        index: usize,
        selection: Option<&Selection<'_>>,
    ) -> Check<Self> {
        let slot = screen.get_behaviour().slots.get(index).ok_or(())?;
        if !matches!(selection, Some(Selection::Rename(_))) && !slot.can_take_items(player) {
            return Err(());
        }
        let (unit, repeats) = match selection {
            Some(
                Selection::Stone {
                    output, repeats, ..
                }
                | Selection::Grid { output, repeats },
            ) => (output.clone(), *repeats),
            Some(Selection::Grind) => {
                let inputs = &screen
                    .as_any()
                    .downcast_ref::<GrindstoneScreenHandler>()
                    .ok_or(())?
                    .inventory;
                (
                    GrindstoneScreenHandler::compute_result(
                        &inputs.get_stack(0),
                        &inputs.get_stack(1),
                    ),
                    1,
                )
            }
            Some(Selection::Rename(name)) => {
                let anvil = screen
                    .as_any()
                    .downcast_ref::<AnvilScreenHandler>()
                    .ok_or(())?;
                let inputs = Arc::new(SimpleInventory::new(3));
                for i in 0..2 {
                    inputs.set_stack(i, anvil.inventory.get_stack(i));
                }
                let mut preview = AnvilScreenHandler::new(0, player.inventory(), inputs);
                if !preview.set_item_name(name, player.has_infinite_materials())
                    || !preview
                        .get_behaviour()
                        .slots
                        .get(index)
                        .is_some_and(|s| s.can_take_items(player))
                {
                    return Err(());
                }
                (preview.inventory.get_stack(index), 1)
            }
            Some(Selection::Weave(pattern)) => {
                let loom = screen
                    .as_any()
                    .downcast_ref::<LoomScreenHandler>()
                    .ok_or(())?;
                let mut preview = LoomScreenHandler::new(0, player.inventory());
                for i in 0..3 {
                    preview
                        .input_inventory
                        .set_stack(i, loom.input_inventory.get_stack(i));
                }
                preview.select_pattern(pattern);
                (preview.output_inventory.get_stack(0), 1)
            }
            None => (slot.get_cloned_stack(), 1),
        };
        let left = craft_count(&unit, repeats).ok_or(())?;
        Ok(Self {
            index,
            unit,
            repeats,
            left,
        })
    }

    pub(super) fn take(&mut self, index: usize, count: u8) -> Check<ItemStack> {
        if index != self.index {
            return Err(());
        }
        self.left = self.left.checked_sub(count).ok_or(())?;
        Ok(self.unit.copy_with_count(count))
    }

    pub(super) const fn complete(&self) -> bool {
        self.left == 0
    }

    pub(super) fn settle(
        self,
        player: &Player,
        screen: &dyn ScreenHandler,
        updates: &mut Vec<SlotUpdate>,
    ) {
        let slots = &screen.get_behaviour().slots;
        // The screen stays locked and cannot change shape between new and settle.
        let result = &slots[self.index];
        for _ in 0..self.repeats {
            result.on_take_item(player, &self.unit);
        }
        if let Some((size, start)) = craft_grid_slots(screen) {
            for (i, slot) in slots.iter().skip(1).take(size).enumerate() {
                report(
                    updates,
                    Name::CraftingInput,
                    (start + i) as u8,
                    &slot.get_cloned_stack(),
                );
            }
        } else {
            record_specialized_container_input_updates(screen, updates);
        }
    }
}

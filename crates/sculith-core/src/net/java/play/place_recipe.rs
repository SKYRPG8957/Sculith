mod cooking;

#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[allow(clippy::too_many_lines)]
    pub fn handle_place_recipe(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        packet: &SPlaceRecipe,
    ) {
        use crate::net::java::recipe_helper::{GenericIngredient, place_grid};
        use crate::server::recipe::DynamicRecipe;
        use sculith_data::recipes::{
            CookingRecipeType, CraftingRecipeTypes, RECIPES_COOKING, RECIPES_CRAFTING,
        };
        use sculith_data::screen::WindowType;
        use sculith_inventory::crafting::crafting_inventory::CraftingInventory;
        use sculith_protocol::{
            codec::recipe::OwnedCookingRecipeType, java::client::play::CRecipeBookAdd,
        };

        let target_id = packet.recipe_display_id.0 as usize;
        let use_max = packet.use_max_items;
        let clicked_screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let clicked_input = cooking::clicked_input(&clicked_screen);
        let mut click_event = crate::plugin::api::events::player::player_recipe_book_click::PlayerRecipeBookClickEvent::new(
            player.clone(),
            format!("display_{}", packet.recipe_display_id.0),
            use_max,
        );
        server
            .plugin_manager
            .fire_blocking(server, &mut click_event);
        if click_event.cancelled {
            return;
        }

        let crafting_display_count = CRecipeBookAdd::crafting_display_count();
        let dynamic_start = CRecipeBookAdd::first_dynamic_id() as usize;
        let book = server.recipe_manager.java_book();

        let (window_type, grid_width, crafting_inv) = {
            let screen_handler_arc = player
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if !Arc::ptr_eq(&clicked_screen, &screen_handler_arc) {
                return;
            }
            let handler = screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if i32::from(handler.sync_id()) != i32::from(packet.container_id)
                || !player.can_use_screen(&*handler)
            {
                return;
            }
            let win_type = handler.window_type();
            match win_type {
                Some(WindowType::Crafting) => (
                    win_type,
                    3usize,
                    handler.get_behaviour().slots[1].get_inventory(),
                ),
                None => (
                    win_type,
                    2usize,
                    handler.get_behaviour().slots[1].get_inventory(),
                ),
                Some(WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker) => (
                    win_type,
                    1usize,
                    handler.get_behaviour().slots[0].get_inventory(),
                ),
                _ => return,
            }
        };

        if let Some(
            window @ (WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker),
        ) = window_type
        {
            let ingredient = if target_id >= dynamic_start {
                let Some(DynamicRecipe::Cooking(cooking)) = book.get(packet.recipe_display_id.0)
                else {
                    return;
                };
                let ingredient = match (window_type, cooking) {
                    (Some(WindowType::Furnace), OwnedCookingRecipeType::Smelting(r))
                    | (Some(WindowType::BlastFurnace), OwnedCookingRecipeType::Blasting(r))
                    | (Some(WindowType::Smoker), OwnedCookingRecipeType::Smoking(r)) => {
                        &r.ingredient
                    }
                    _ => return,
                };
                GenericIngredient::Dynamic(ingredient)
            } else {
                let Some(index) = target_id.checked_sub(crafting_display_count) else {
                    return;
                };
                let ingredient = match (window_type, &RECIPES_COOKING[index]) {
                    (Some(WindowType::Furnace), CookingRecipeType::Smelting(r))
                    | (Some(WindowType::BlastFurnace), CookingRecipeType::Blasting(r))
                    | (Some(WindowType::Smoker), CookingRecipeType::Smoking(r)) => &r.ingredient,
                    _ => return,
                };
                GenericIngredient::Vanilla(ingredient)
            };

            // The click listener can close the menu or replace its block or input.
            let (Some(expected), Some(pos)) = (clicked_input, player.open_container_pos.load())
            else {
                return;
            };
            let Some(live) = player
                .world()
                .get_block_entity(&pos)
                .and_then(crate::block::entities::BlockEntity::get_inventory)
            else {
                return;
            };
            if !Arc::ptr_eq(&live, &crafting_inv)
                || !player.can_interact_with_block_at(&pos, 4.0)
                || (target_id >= dynamic_start
                    && !Arc::ptr_eq(&book, &server.recipe_manager.java_book()))
            {
                return;
            }
            {
                let current = player
                    .current_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !Arc::ptr_eq(&clicked_screen, &current) {
                    return;
                }
                let Ok(mut main) = player.inventory.main_inventory.try_write() else {
                    return;
                };
                if !cooking::place(
                    window,
                    crafting_inv.as_ref(),
                    &expected,
                    &mut main,
                    ingredient,
                    use_max,
                    |item| server.content.item(item),
                ) {
                    return;
                }
            }
            clicked_screen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
            return;
        }

        let grid_size = grid_width * grid_width;
        let mut shapeless = false;
        let mut ingredient_slots: Vec<Option<GenericIngredient<'_>>> = vec![None; grid_size];
        if target_id < crafting_display_count {
            // Crafting recipe
            let mut counter = 0usize;
            let recipe = RECIPES_CRAFTING.iter().find(|r| {
                if matches!(
                    r,
                    CraftingRecipeTypes::CraftingSpecial(_)
                        | CraftingRecipeTypes::CraftingDecoratedPot { .. }
                ) {
                    return false;
                }
                let found = counter == target_id;
                counter += 1;
                found
            });
            let Some(recipe) = recipe else { return };

            match recipe {
                CraftingRecipeTypes::CraftingShaped { pattern, key, .. } => {
                    if pattern.len() > grid_width
                        || pattern.iter().any(|row| row.chars().count() > grid_width)
                    {
                        return;
                    }
                    for (row, row_str) in pattern.iter().enumerate() {
                        for (col, ch) in row_str.chars().enumerate() {
                            if ch != ' '
                                && let Some(ing) =
                                    key.iter().find_map(|(k, v)| (*k == ch).then_some(v))
                                && row * grid_width + col < grid_size
                            {
                                ingredient_slots[row * grid_width + col] =
                                    Some(GenericIngredient::Vanilla(ing));
                            }
                        }
                    }
                }
                CraftingRecipeTypes::CraftingShapeless { ingredients, .. } => {
                    if ingredients.len() > grid_size {
                        return;
                    }
                    shapeless = true;
                    for (i, ing) in ingredients.iter().enumerate() {
                        ingredient_slots[i] = Some(GenericIngredient::Vanilla(ing));
                    }
                }
                CraftingRecipeTypes::CraftingTransmute {
                    input,
                    material,
                    material_count,
                    ..
                } => {
                    let needed_materials = usize::from(material_count.0.max(1));
                    if grid_size <= needed_materials {
                        return;
                    }
                    ingredient_slots[0] = Some(GenericIngredient::Vanilla(input));
                    for slot in ingredient_slots.iter_mut().skip(1).take(needed_materials) {
                        *slot = Some(GenericIngredient::Vanilla(material));
                    }
                }
                _ => return,
            }
        } else {
            let Some(DynamicRecipe::Crafting(crafting)) = book.get(packet.recipe_display_id.0)
            else {
                return;
            };

            if !crafting.fits_grid(grid_width) {
                return;
            }
            match crafting {
                sculith_protocol::codec::recipe::OwnedCraftingRecipe::Shaped {
                    pattern,
                    key,
                    ..
                } => {
                    for (row, row_str) in pattern.iter().enumerate() {
                        for (col, ch) in row_str.chars().enumerate() {
                            if ch != ' '
                                && let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch)
                                && row * grid_width + col < grid_size
                            {
                                ingredient_slots[row * grid_width + col] =
                                    Some(GenericIngredient::Dynamic(ing));
                            }
                        }
                    }
                }

                sculith_protocol::codec::recipe::OwnedCraftingRecipe::Shapeless {
                    ingredients,
                    ..
                } => {
                    shapeless = true;
                    for (i, ing) in ingredients.iter().enumerate().take(grid_size) {
                        ingredient_slots[i] = Some(GenericIngredient::Dynamic(ing));
                    }
                }
            }
        }

        let Some(grid) = crafting_inv.as_any().downcast_ref::<CraftingInventory>() else {
            return;
        };
        if target_id >= dynamic_start && !Arc::ptr_eq(&book, &server.recipe_manager.java_book()) {
            return;
        }
        // Pin only the active menu pointer during the edit. Neither inventory
        // can call a plugin, drop an item or send a packet under these locks.
        {
            let current = player
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !Arc::ptr_eq(&clicked_screen, &current)
                || !place_grid(
                    &player.inventory,
                    grid,
                    &ingredient_slots,
                    shapeless,
                    use_max,
                )
            {
                return;
            }
        }
        clicked_screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_content_updates();
    }
}

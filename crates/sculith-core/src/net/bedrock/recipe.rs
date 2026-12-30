mod winter;

use sculith_data::{
    item::{Item, JavaToBedrockItemMapping},
    item_stack::ItemStack,
    tag::Taggable,
};
use sculith_inventory::crafting::recipes::RecipeMatcher;
use sculith_protocol::{
    bedrock::{
        client::{
            BedrockRecipe, BedrockShapedRecipe, BedrockShapelessRecipe, CCraftingData,
            ItemDescriptorCount, RecipeItemDescriptor, RecipeUnlockRequirement,
        },
        network_item::NetworkItemDescriptor,
    },
    codec::{
        recipe::{
            DynamicRecipe, OwnedCookingRecipe, OwnedCookingRecipeType, OwnedCraftingRecipe,
            OwnedRecipeIngredient, OwnedRecipeResult, OwnedStonecutterRecipe,
        },
        var_int::VarInt,
        var_uint::VarUInt,
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering::Relaxed},
};
use uuid::Uuid;

pub const FIRST_DYNAMIC: u32 = winter::FIRST_DYNAMIC;

// A single cross product must not consume the entire dynamic catalogue.
const MAX_VARIANTS: usize = 4096;
const MAX_DYNAMIC_ROWS: usize = 16_384;

// Item tags present natively in Bedrock 1.26.60. Java-only tags are expanded into item descriptors.
const NATIVE_BEDROCK_TAGS: &[&str] = &[
    "minecraft:coals",
    "minecraft:crimson_stems",
    "minecraft:egg",
    "minecraft:logs",
    "minecraft:logs_that_burn",
    "minecraft:mangrove_logs",
    "minecraft:metal_nuggets",
    "minecraft:mushrooms_for_stew",
    "minecraft:planks",
    "minecraft:soul_fire_base_blocks",
    "minecraft:stone_crafting_materials",
    "minecraft:stone_tool_materials",
    "minecraft:trim_materials",
    "minecraft:trim_templates",
    "minecraft:trimmable_armors",
    "minecraft:warped_stems",
    "minecraft:wooden_slabs",
    "minecraft:wool",
];

/// Shared static entries are pre-encoded. Add the enabled content for this
/// client and the server's runtime recipes without reassigning their IDs.
pub fn crafting_data(manager: &crate::server::RecipeManager, legacy: bool) -> CCraftingData {
    let mut recipes = Vec::new();
    let potion_mixes = if legacy {
        Vec::new()
    } else {
        winter::append(manager, &mut recipes);
        winter::potions(manager)
    };
    let dynamic = manager.bedrock_recipes(legacy);
    let selection = manager.bedrock_selection(legacy);
    if let Some(active) = &selection {
        // Assign IDs before selection so requests keep their original meaning.
        recipes.retain(|recipe| active.allows(recipe));
        recipes.extend(dynamic.iter().filter(|row| active.allows(row)).cloned());
    } else {
        recipes.extend_from_slice(&dynamic);
    }
    CCraftingData {
        selection,
        legacy,
        recipes,
        potion_mixes,
        clean_recipes: true,
    }
}

/// Build once per catalogue revision and protocol layout, before filtering.
pub fn dynamic_rows<'a>(
    recipes: impl Iterator<Item = &'a DynamicRecipe>,
    legacy: bool,
    next_id: &AtomicU32,
) -> Arc<[BedrockRecipe]> {
    let mut rows = Vec::new();
    for recipe in recipes {
        if rows.len() == MAX_DYNAMIC_ROWS {
            tracing::warn!("Bedrock dynamic recipe limit reached");
            break;
        }
        match recipe {
            DynamicRecipe::Crafting(crafting) => {
                append_dynamic_crafting_recipe(&mut rows, crafting, next_id, legacy);
            }
            DynamicRecipe::Stonecutting(stonecutting) => {
                append_dynamic_stonecutter_recipe(&mut rows, stonecutting, next_id, legacy);
            }
            DynamicRecipe::Cooking(cooking) => {
                append_dynamic_cooking_recipe(&mut rows, cooking, next_id, legacy);
            }
            DynamicRecipe::Brewing(_)
            | DynamicRecipe::SmithingTransform(_)
            | DynamicRecipe::SmithingTrim(_)
            | DynamicRecipe::SpecialCrafting(_) => {}
        }
    }
    rows.into()
}

/// Reserve only emitted rows, including both campfire stations. Never reuse a
/// retired ID: a previous catalogue's request may still be in flight.
fn row_ids(next_id: &AtomicU32, used: usize, count: usize) -> std::ops::Range<u32> {
    if count == 0 {
        return 0..0;
    }
    if count > MAX_DYNAMIC_ROWS.saturating_sub(used) {
        tracing::warn!(
            used,
            count,
            "Skipping Bedrock recipe exceeding the dynamic row limit"
        );
        return 0..0;
    }
    let count = count as u32;
    next_id
        .try_update(Relaxed, Relaxed, |id| id.checked_add(count))
        .map_or_else(
            |_| {
                tracing::error!("Bedrock recipe network IDs exhausted");
                0..0
            },
            |first| first..first + count,
        )
}

fn active_row<'a>(
    manager: &crate::server::RecipeManager,
    rows: &'a [BedrockRecipe],
    id: u32,
    legacy: bool,
) -> Option<&'a BedrockRecipe> {
    let index = rows
        .binary_search_by_key(&id, |recipe| match recipe {
            BedrockRecipe::Shaped(row) => row.recipe_network_id.0,
            BedrockRecipe::Shapeless(row) => row.recipe_network_id.0,
        })
        .ok()?;
    let row = &rows[index];
    manager
        .bedrock_selection(legacy)
        .is_none_or(|active| active.allows(row))
        .then_some(row)
}

fn matches_cell(cell: &ItemDescriptorCount, stack: &ItemStack) -> bool {
    if stack.is_empty() {
        return matches!(cell.descriptor, RecipeItemDescriptor::Empty);
    }
    match &cell.descriptor {
        RecipeItemDescriptor::Item {
            identifier,
            metadata_value,
        } => JavaToBedrockItemMapping::from_java_item_id(stack.item.id).is_some_and(|m| {
            identifier.as_str() == m.bedrock_item.registry_key
                && *metadata_value == m.bedrock_data.cast_signed()
        }),
        RecipeItemDescriptor::Tag(tag) => stack.item.is_tagged_with(tag).unwrap_or(false),
        RecipeItemDescriptor::Empty | RecipeItemDescriptor::Molang(_) => false,
    }
}

fn shaped_grid(row: &BedrockShapedRecipe, grid: &[ItemStack], side: usize) -> bool {
    let (w, h) = (row.width.0 as usize, row.height.0 as usize);
    if !(1..=side).contains(&w)
        || !(1..=side).contains(&h)
        || row.input.len() != w * h
        || grid.iter().filter(|s| !s.is_empty()).count()
            != row.input.iter().filter(|cell| cell.count > 0).count()
    {
        return false;
    }
    (0..=side - h).any(|y| {
        (0..=side - w).any(|x| {
            row.input
                .iter()
                .enumerate()
                .all(|(i, cell)| matches_cell(cell, &grid[(y + i / w) * side + x + i % w]))
        })
    })
}

/// The server computes the result. A dynamic ID must still describe that
/// result and the precise variant of the recipe in the player's grid.
pub(super) fn matches_dynamic_grid(
    manager: &crate::server::RecipeManager,
    id: u32,
    legacy: bool,
    grid: &[ItemStack],
    result: &ItemStack,
    repetitions: u8,
) -> bool {
    let side = match grid.len() {
        4 => 2,
        9 => 3,
        _ => return false,
    };
    let rows = manager.bedrock_recipes(legacy);
    let output = match active_row(manager, &rows, id, legacy) {
        Some(BedrockRecipe::Shaped(row))
            if row.block == "crafting_table" && shaped_grid(row, grid, side) =>
        {
            &row.output
        }
        Some(BedrockRecipe::Shapeless(row))
            if row.block == "crafting_table"
                && RecipeMatcher::shapeless(&row.input, grid, matches_cell) =>
        {
            &row.output
        }
        _ => return false,
    };
    let [expected] = output.as_slice() else {
        return false;
    };
    let actual = NetworkItemDescriptor::for_protocol(result, legacy);
    expected.id.0 == actual.id.0
        && expected.stack_size.checked_mul(u16::from(repetitions)) == Some(actual.stack_size)
        && expected.aux_value.0 == actual.aux_value.0
        && expected.block_runtime_id.0 == actual.block_runtime_id.0
        && expected.nbt_data == actual.nbt_data
}

/// Resolves a Bedrock stonecutter `recipe_network_id` to `(bedrock_item_id, bedrock_aux_value)`.
pub fn stonecutter_output_for_recipe_id(
    recipe_manager: Option<&crate::server::RecipeManager>,
    recipe_id: u32,
    legacy: bool,
) -> Option<(i16, u32)> {
    let static_recipes = sculith_data::bedrock_recipe::STONECUTTER_RECIPES;
    if let Ok(index) = static_recipes.binary_search_by_key(&recipe_id, |entry| entry.network_id) {
        if let Some(active) = recipe_manager.and_then(|manager| manager.bedrock_selection(legacy))
            && !active.allows_stonecutter(recipe_id)
        {
            return None;
        }
        let entry = static_recipes[index];
        return Some((entry.output_item_id, entry.output_aux_value));
    }

    if recipe_id >= sculith_data::bedrock_recipe::NEXT_RECIPE_NETWORK_ID
        && let Some(manager) = recipe_manager
    {
        if recipe_id < FIRST_DYNAMIC {
            return if legacy {
                None
            } else {
                winter::stonecutter_output(manager, recipe_id)
            };
        }
        let recipes = manager.bedrock_recipes(legacy);
        if let BedrockRecipe::Shapeless(row) = active_row(manager, &recipes, recipe_id, legacy)?
            && row.block == "stonecutter"
            && let Some(out) = row.output.first()
            && let Ok(item_id) = i16::try_from(out.id.0)
        {
            return Some((item_id, out.aux_value.0));
        }
    }

    None
}

fn item_descriptor(identifier: &str) -> Option<ItemDescriptorCount> {
    let item = Item::from_registry_key(identifier)?;
    let mapping = JavaToBedrockItemMapping::from_java_item_id(item.id)?;
    Some(ItemDescriptorCount::item(
        mapping.bedrock_item.registry_key.to_string(),
        mapping.bedrock_data.cast_signed(),
    ))
}

fn push_unique(
    mut options: Vec<ItemDescriptorCount>,
    option: ItemDescriptorCount,
) -> Vec<ItemDescriptorCount> {
    if !options.contains(&option) {
        options.push(option);
    }
    options
}

/// Expands the per-slot option lists of a recipe into the variants Bedrock
/// needs, one entry per variant holding the chosen descriptor of every slot.
///
/// Slots sharing an identical option list must resolve to the same choice (the
/// two planks of a stick recipe, for example), so identical lists collapse into
/// a single dimension. Slots with different lists are independent, so every
/// combination of their choices is a valid variant.
fn ingredient_variants(
    options: &[Vec<ItemDescriptorCount>],
) -> impl ExactSizeIterator<Item = Vec<ItemDescriptorCount>> {
    let mut dimensions: Vec<(&[ItemDescriptorCount], Vec<usize>)> = Vec::new();
    for (slot, list) in options.iter().enumerate() {
        let list = list.as_slice();
        match dimensions.iter_mut().find(|(options, _)| *options == list) {
            Some((_, slots)) => slots.push(slot),
            None => dimensions.push((list, vec![slot])),
        }
    }

    let count = dimensions
        .iter()
        .try_fold(1usize, |n, (list, _)| {
            n.checked_mul(list.len())
                .filter(|&size| size <= MAX_VARIANTS)
        })
        .unwrap_or_else(|| {
            tracing::warn!(
                "Skipping Bedrock recipe with more than {MAX_VARIANTS} ingredient variants"
            );
            0
        });
    // Keep the last dimension varying fastest, without storing the cross product.
    (0..count).map(move |mut index| {
        let mut variant = vec![ItemDescriptorCount::empty(); options.len()];
        for (list, slots) in dimensions.iter().rev() {
            let choice = &list[index % list.len()];
            index /= list.len();
            for &slot in slots {
                variant[slot] = choice.clone();
            }
        }
        variant
    })
}

fn owned_ingredient_options(ingredient: &OwnedRecipeIngredient) -> Vec<ItemDescriptorCount> {
    match ingredient {
        OwnedRecipeIngredient::Simple(identifier) => {
            item_descriptor(identifier).into_iter().collect()
        }
        OwnedRecipeIngredient::Tagged(tag) => {
            let full_tag = OwnedRecipeIngredient::item_tag(tag);
            let tag = full_tag.as_ref();
            if NATIVE_BEDROCK_TAGS.contains(&tag) {
                return vec![ItemDescriptorCount::tag(tag.to_string())];
            }

            sculith_data::tag::get_tag_ids(sculith_data::tag::RegistryKey::Item, tag)
                .into_iter()
                .flatten()
                .filter_map(|&id| Item::from_id(id))
                .filter_map(|item| item_descriptor(item.registry_key))
                .fold(Vec::new(), push_unique)
        }
        OwnedRecipeIngredient::OneOf(identifiers) => identifiers
            .iter()
            .filter_map(|identifier| item_descriptor(identifier))
            .fold(Vec::new(), push_unique),
    }
}

fn owned_output_descriptor(
    result: &OwnedRecipeResult,
    legacy: bool,
) -> Option<NetworkItemDescriptor> {
    let stack = result.to_item_stack()?;
    let descriptor = NetworkItemDescriptor::for_protocol(&stack, legacy);
    (descriptor.id.0 != 0).then_some(descriptor)
}

fn output_descriptor(item: &Item, count: u8) -> Option<NetworkItemDescriptor> {
    let mapping = JavaToBedrockItemMapping::from_java_item_id(item.id)?;
    Some(NetworkItemDescriptor {
        id: VarInt::from(mapping.bedrock_item.id),
        stack_size: u16::from(count),
        aux_value: VarUInt(mapping.bedrock_data),
        block_runtime_id: VarInt::from(mapping.bedrock_block_state),
        nbt_data: sculith_nbt::Nbt::default(),
        place_on_blocks: Vec::new(),
        destroy_blocks: Vec::new(),
        shield_blocking_tick: 0,
    })
}

fn append_dynamic_crafting_recipe(
    recipes: &mut Vec<BedrockRecipe>,
    recipe: &OwnedCraftingRecipe,
    next_id: &AtomicU32,
    legacy: bool,
) {
    match recipe {
        OwnedCraftingRecipe::Shaped {
            recipe_id,
            key,
            pattern,
            result,
            ..
        } => {
            let Ok(height) = i32::try_from(pattern.len()) else {
                return;
            };
            let width_usize = pattern
                .iter()
                .map(|row| row.chars().count())
                .max()
                .unwrap_or(0);
            if !(1..=3).contains(&height) || !(1..=3).contains(&width_usize) {
                return;
            }
            let width = width_usize as i32;
            let mut options = Vec::new();
            for row in pattern {
                for column in 0..width_usize {
                    let symbol = row.chars().nth(column).unwrap_or(' ');
                    options.push(if symbol == ' ' {
                        vec![ItemDescriptorCount::empty()]
                    } else {
                        key.iter()
                            .find(|(k, _)| *k == symbol)
                            .map_or_else(Vec::new, |(_, ingredient)| {
                                owned_ingredient_options(ingredient)
                            })
                    });
                }
            }

            let Some(output) = owned_output_descriptor(result, legacy) else {
                return;
            };
            let variants = ingredient_variants(&options);
            for (network_id, input) in row_ids(next_id, recipes.len(), variants.len()).zip(variants)
            {
                let id_str = recipe_id
                    .clone()
                    .unwrap_or_else(|| format!("sculith:dynamic_{network_id}"));
                recipes.push(BedrockRecipe::Shaped(BedrockShapedRecipe {
                    recipe_id: id_str,
                    width: VarInt(width),
                    height: VarInt(height),
                    input,
                    output: vec![output.clone()],
                    uuid: Uuid::from_u128(u128::from(network_id)),
                    block: "crafting_table".to_string(),
                    priority: VarInt(1),
                    assume_symmetry: true,
                    unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
                    recipe_network_id: VarUInt(network_id),
                }));
            }
        }
        OwnedCraftingRecipe::Shapeless {
            recipe_id,
            ingredients,
            result,
            ..
        } => {
            if !(1..=9).contains(&ingredients.len()) {
                return;
            }
            let options = ingredients
                .iter()
                .map(owned_ingredient_options)
                .collect::<Vec<_>>();
            let Some(output) = owned_output_descriptor(result, legacy) else {
                return;
            };
            let variants = ingredient_variants(&options);
            for (network_id, input) in row_ids(next_id, recipes.len(), variants.len()).zip(variants)
            {
                let id_str = recipe_id
                    .clone()
                    .unwrap_or_else(|| format!("sculith:dynamic_{network_id}"));
                recipes.push(BedrockRecipe::Shapeless(BedrockShapelessRecipe {
                    recipe_id: id_str,
                    input,
                    output: vec![output.clone()],
                    uuid: Uuid::from_u128(u128::from(network_id)),
                    block: "crafting_table".to_string(),
                    priority: VarInt(1),
                    unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
                    recipe_network_id: VarUInt(network_id),
                }));
            }
        }
    }
}

fn append_dynamic_stonecutter_recipe(
    recipes: &mut Vec<BedrockRecipe>,
    recipe: &OwnedStonecutterRecipe,
    next_id: &AtomicU32,
    legacy: bool,
) {
    let options = owned_ingredient_options(&recipe.ingredient);
    let Some(output) = owned_output_descriptor(&recipe.result, legacy) else {
        return;
    };
    for (network_id, input) in row_ids(next_id, recipes.len(), options.len()).zip(options) {
        recipes.push(BedrockRecipe::Shapeless(BedrockShapelessRecipe {
            recipe_id: recipe.recipe_id.clone(),
            input: vec![input],
            output: vec![output.clone()],
            uuid: Uuid::from_u128(u128::from(network_id)),
            block: "stonecutter".to_string(),
            priority: VarInt(1),
            unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
            recipe_network_id: VarUInt(network_id),
        }));
    }
}

fn append_dynamic_cooking_recipe(
    recipes: &mut Vec<BedrockRecipe>,
    recipe: &OwnedCookingRecipeType,
    next_id: &AtomicU32,
    legacy: bool,
) {
    let (inner, blocks): (&OwnedCookingRecipe, &[&str]) = match recipe {
        OwnedCookingRecipeType::Blasting(inner) => (inner, &["blast_furnace"]),
        OwnedCookingRecipeType::Smelting(inner) => (inner, &["furnace"]),
        OwnedCookingRecipeType::Smoking(inner) => (inner, &["smoker"]),
        OwnedCookingRecipeType::CampfireCooking(inner) => (inner, &["campfire", "soul_campfire"]),
    };
    let options = owned_ingredient_options(&inner.ingredient);
    let Some(output) = owned_output_descriptor(&inner.result, legacy) else {
        return;
    };
    let mut ids = row_ids(
        next_id,
        recipes.len(),
        options.len().saturating_mul(blocks.len()),
    );
    for &block in blocks {
        for input in &options {
            let Some(network_id) = ids.next() else {
                return;
            };
            recipes.push(BedrockRecipe::Shapeless(BedrockShapelessRecipe {
                recipe_id: inner.recipe_id.clone(),
                input: vec![input.clone()],
                output: vec![output.clone()],
                uuid: Uuid::from_u128(u128::from(network_id)),
                block: block.to_string(),
                priority: VarInt(0),
                unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
                recipe_network_id: VarUInt(network_id),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use sculith_protocol::{
        bedrock::client::{ItemDescriptorCount, RecipeItemDescriptor},
        codec::recipe::OwnedRecipeIngredient,
    };

    use super::{
        AtomicU32, BedrockRecipe, DynamicRecipe, FIRST_DYNAMIC, OwnedCraftingRecipe,
        OwnedRecipeResult, OwnedStonecutterRecipe, Relaxed, Uuid, crafting_data, dynamic_rows,
        ingredient_variants, owned_ingredient_options, stonecutter_output_for_recipe_id,
    };

    fn item(identifier: &str) -> ItemDescriptorCount {
        ItemDescriptorCount::item(identifier.to_string(), 0)
    }

    fn identifiers(variant: &[ItemDescriptorCount]) -> Vec<&str> {
        variant
            .iter()
            .map(|option| match &option.descriptor {
                RecipeItemDescriptor::Item { identifier, .. } => identifier.as_str(),
                other => panic!("expected an item descriptor, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn native_planks_tag_is_preserved() {
        let options =
            owned_ingredient_options(&OwnedRecipeIngredient::Tagged("#minecraft:planks".into()));

        assert_eq!(options.len(), 1);
        assert!(matches!(
            options.first().map(|option| &option.descriptor),
            Some(RecipeItemDescriptor::Tag(tag)) if tag == "minecraft:planks"
        ));
    }

    #[test]
    fn java_only_log_tag_is_expanded() {
        let options =
            owned_ingredient_options(&OwnedRecipeIngredient::Tagged("#minecraft:oak_logs".into()));
        let identifiers = options
            .iter()
            .filter_map(|option| match &option.descriptor {
                RecipeItemDescriptor::Item { identifier, .. } => Some(identifier.as_str()),
                RecipeItemDescriptor::Empty
                | RecipeItemDescriptor::Tag(_)
                | RecipeItemDescriptor::Molang(_) => None,
            })
            .collect::<Vec<_>>();

        assert!(identifiers.contains(&"minecraft:oak_log"));
        assert!(identifiers.contains(&"minecraft:stripped_oak_log"));
        assert!(identifiers.contains(&"minecraft:oak_wood"));
        assert!(identifiers.contains(&"minecraft:stripped_oak_wood"));
    }

    #[test]
    fn repeated_wood_type_stays_aligned_across_variants() {
        let options =
            owned_ingredient_options(&OwnedRecipeIngredient::Tagged("#minecraft:oak_logs".into()));
        let variants = ingredient_variants(&[options.clone(), options]).collect::<Vec<_>>();

        assert!(variants.len() > 1);
        assert!(
            variants
                .iter()
                .all(|variant| variant.first() == variant.get(1))
        );
    }

    #[test]
    fn distinct_ingredients_produce_every_combination() {
        let logs = vec![
            item("minecraft:oak_log"),
            item("minecraft:birch_log"),
            item("minecraft:spruce_log"),
        ];
        let planks = vec![item("minecraft:oak_planks"), item("minecraft:birch_planks")];

        let variants = ingredient_variants(&[logs, planks]).collect::<Vec<_>>();

        let combinations = variants
            .iter()
            .map(|variant| identifiers(variant))
            .collect::<Vec<_>>();
        assert_eq!(combinations.len(), 6);
        for log in [
            "minecraft:oak_log",
            "minecraft:birch_log",
            "minecraft:spruce_log",
        ] {
            for planks in ["minecraft:oak_planks", "minecraft:birch_planks"] {
                assert!(
                    combinations.contains(&vec![log, planks]),
                    "missing combination of {log} with {planks}"
                );
            }
        }
    }

    fn two_variants() -> DynamicRecipe {
        DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: None,
            category: sculith_data::recipes::RecipeCategoryTypes::Misc,
            group: None,
            ingredients: vec![OwnedRecipeIngredient::OneOf(vec![
                "minecraft:stick".into(),
                "minecraft:diamond".into(),
            ])],
            result: OwnedRecipeResult::new("minecraft:emerald".into(), 1),
        })
    }

    #[test]
    fn shaped_variant_requires_the_advertised_offset_pattern() {
        use super::{Item, ItemStack, matches_dynamic_grid};

        let manager = crate::server::RecipeManager::new();
        manager.set_recipes(vec![DynamicRecipe::Crafting(OwnedCraftingRecipe::Shaped {
            recipe_id: Some("test:two_cells".into()),
            category: sculith_data::recipes::RecipeCategoryTypes::Misc,
            group: None,
            show_notification: false,
            key: vec![
                ('a', OwnedRecipeIngredient::Simple("minecraft:stick".into())),
                (
                    'b',
                    OwnedRecipeIngredient::Simple("minecraft:diamond".into()),
                ),
            ],
            pattern: vec!["ab".into()],
            result: OwnedRecipeResult::new("minecraft:emerald".into(), 1),
        })]);
        let output = ItemStack::new(1, &Item::EMERALD);
        let matches = |grid: &[ItemStack]| {
            matches_dynamic_grid(&manager, FIRST_DYNAMIC, false, grid, &output, 1)
        };
        let mut grid = vec![ItemStack::EMPTY.clone(); 9];
        grid[4] = ItemStack::new(1, &Item::STICK);
        grid[5] = ItemStack::new(1, &Item::DIAMOND);
        assert!(matches(&grid));
        grid.swap(5, 7);
        assert!(!matches(&grid));
    }

    #[test]
    fn grid_rejects_retired_ids_and_other_variants_with_the_same_output() {
        use super::{Item, ItemStack, matches_dynamic_grid};

        let manager = crate::server::RecipeManager::new();
        manager.set_recipes(vec![two_variants()]);
        let mut grid = vec![ItemStack::EMPTY.clone(); 4];
        grid[2] = ItemStack::new(2, &Item::STICK);
        let output = ItemStack::new(2, &Item::EMERALD);
        let matches = |id, legacy| matches_dynamic_grid(&manager, id, legacy, &grid, &output, 2);
        for legacy in [false, true] {
            assert!(matches(FIRST_DYNAMIC, legacy));
            assert!(!matches(FIRST_DYNAMIC + 1, legacy));
        }
        manager.set_recipes(vec![two_variants()]);
        for legacy in [false, true] {
            assert!(!matches(FIRST_DYNAMIC, legacy));
            assert!(matches(FIRST_DYNAMIC + 2, legacy));
        }
        let mut renamed = output.clone();
        renamed.set_custom_name("Different output".to_owned());
        assert!(!matches_dynamic_grid(
            &manager,
            FIRST_DYNAMIC + 2,
            false,
            &grid,
            &renamed,
            2,
        ));
    }

    #[test]
    fn catalogue_refresh_retires_previous_stonecutter_ids() {
        let cut = || {
            DynamicRecipe::Stonecutting(OwnedStonecutterRecipe {
                recipe_id: "test:cut".into(),
                group: None,
                ingredient: OwnedRecipeIngredient::Simple("minecraft:stone".into()),
                result: OwnedRecipeResult::new("minecraft:diamond".into(), 1),
            })
        };
        let manager = crate::server::RecipeManager::new();
        manager.set_recipes(vec![two_variants(), cut()]);
        let old = FIRST_DYNAMIC + 2;
        for legacy in [false, true] {
            let rows = manager.bedrock_recipes(legacy);
            assert_eq!(rows.len(), 3);
            assert!(matches!(&rows[0], BedrockRecipe::Shapeless(r)
                if r.recipe_network_id.0 == FIRST_DYNAMIC
                    && r.uuid == Uuid::from_u128(u128::from(FIRST_DYNAMIC))
                    && r.recipe_id == format!("sculith:dynamic_{FIRST_DYNAMIC}")));
            let packet = crafting_data(&manager, legacy);
            assert!(
                matches!(packet.recipes.last(), Some(BedrockRecipe::Shapeless(r))
                if r.recipe_network_id.0 == old)
            );
            assert!(stonecutter_output_for_recipe_id(Some(&manager), old, legacy).is_some());
        }

        manager.set_recipes(vec![cut()]);
        for legacy in [false, true] {
            assert_eq!(
                stonecutter_output_for_recipe_id(Some(&manager), old, legacy),
                None
            );
            assert!(stonecutter_output_for_recipe_id(Some(&manager), old + 1, legacy).is_some());
        }
    }

    #[test]
    fn exhausted_ids_do_not_publish_partial_recipes_or_wrap() {
        let next = AtomicU32::new(u32::MAX - 1);
        let recipes = [two_variants()];
        assert!(dynamic_rows(recipes.iter(), false, &next).is_empty());
        assert_eq!(next.load(Relaxed), u32::MAX - 1);
    }

    #[test]
    fn oversized_cross_product_is_omitted_as_a_unit() {
        let options = [
            vec![item("minecraft:stick"); 65],
            vec![item("minecraft:diamond"); 65],
        ];
        assert_eq!(ingredient_variants(&options).len(), 0);
        assert_eq!(ingredient_variants(&[Vec::new()]).next(), None);
    }

    #[test]
    fn static_stonecutter_recipe_id_resolves_to_bedrock_output() {
        let first = sculith_data::bedrock_recipe::STONECUTTER_RECIPES[0];
        let resolved = stonecutter_output_for_recipe_id(None, first.network_id, false);
        assert_eq!(
            resolved,
            Some((first.output_item_id, first.output_aux_value))
        );
        assert_eq!(stonecutter_output_for_recipe_id(None, 0, false), None);
    }
}

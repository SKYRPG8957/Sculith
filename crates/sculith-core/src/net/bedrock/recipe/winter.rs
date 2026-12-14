//! The base recipe packet is shared by both supported Bedrock versions.
//! Reserve the supplementary IDs even for a partial pack so later selections
//! cannot change what an existing stonecutter request means.
use sculith_data::{
    bedrock_recipe::NEXT_RECIPE_NETWORK_ID,
    item::{Item, JavaToBedrockItemMapping},
    item_stack::bedrock::potion_aux,
    potion::Potion,
    potion_brewing::BREWING_RECIPES,
    recipes::{
        CraftingRecipeTypes, RECIPES_CRAFTING, RECIPES_STONECUTTING, RecipeIngredientTypes,
        WINTER_CRAFTING_START, WINTER_STONECUTTING_START,
    },
};
use sculith_inventory::crafting::recipe_provider::RecipeProvider;
use sculith_protocol::{
    bedrock::client::{
        BedrockPotionRecipe, BedrockRecipe, BedrockShapedRecipe, BedrockShapelessRecipe,
        ItemDescriptorCount, RecipeUnlockRequirement,
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
};
use uuid::Uuid;

const SHAPED: usize = RECIPES_CRAFTING.len() - WINTER_CRAFTING_START;
const CUTS: usize = RECIPES_STONECUTTING.len() - WINTER_STONECUTTING_START;
const FIRST_CUT: u32 = NEXT_RECIPE_NETWORK_ID + SHAPED as u32;
pub(super) const FIRST_DYNAMIC: u32 = FIRST_CUT + CUTS as u32;

fn enabled(
    provider: &dyn RecipeProvider,
    ingredient: &RecipeIngredientTypes,
    result: &str,
) -> Option<(&'static str, &'static Item)> {
    let RecipeIngredientTypes::Simple(source) = *ingredient else {
        return None;
    };
    let input = Item::from_registry_key(source)?;
    let output = Item::from_registry_key(result)?;
    if !provider.item_enabled(input) || !provider.item_enabled(output) {
        return None;
    }
    // Bedrock calls the full Java snow_block "snow". Use the registered
    // ingredient name on the wire, just as we do for its result.
    let mapping = JavaToBedrockItemMapping::from_java_item_id(input.id)?;
    Some((mapping.bedrock_item.registry_key, output))
}

pub(super) fn append(provider: &dyn RecipeProvider, recipes: &mut Vec<BedrockRecipe>) {
    for (net_id, shaped) in
        (NEXT_RECIPE_NETWORK_ID..).zip(&RECIPES_CRAFTING[WINTER_CRAFTING_START..])
    {
        let CraftingRecipeTypes::CraftingShaped {
            key,
            pattern,
            result,
            ..
        } = shaped
        else {
            continue;
        };
        let [(symbol, ingredient)] = *key else {
            continue;
        };
        let Some((name, item)) = enabled(provider, ingredient, result.id) else {
            continue;
        };
        let Some(output) = super::output_descriptor(item, result.count) else {
            continue;
        };
        let input = pattern
            .iter()
            .flat_map(|row| row.chars())
            .map(|ch| {
                if ch == *symbol {
                    ItemDescriptorCount::item(name.to_owned(), 32767)
                } else {
                    ItemDescriptorCount::empty()
                }
            })
            .collect();
        recipes.push(BedrockRecipe::Shaped(BedrockShapedRecipe {
            recipe_id: result.id.to_owned(),
            width: VarInt(pattern.first().map_or(0, |row| row.len() as i32)),
            height: VarInt(pattern.len() as i32),
            input,
            output: vec![output],
            uuid: Uuid::from_u128(u128::from(net_id)),
            block: "crafting_table".to_owned(),
            priority: VarInt(0),
            assume_symmetry: true,
            unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
            recipe_network_id: VarUInt(net_id),
        }));
    }

    for (net_id, cut) in (FIRST_CUT..).zip(&RECIPES_STONECUTTING[WINTER_STONECUTTING_START..]) {
        let Some((name, item)) = enabled(provider, &cut.ingredient, cut.result.id) else {
            continue;
        };
        let Some(output) = super::output_descriptor(item, cut.result.count) else {
            continue;
        };
        let source = name.trim_start_matches("minecraft:");
        recipes.push(BedrockRecipe::Shapeless(BedrockShapelessRecipe {
            recipe_id: format!("minecraft:stonecutter_{}_from_{source}", item.registry_key),
            input: vec![ItemDescriptorCount::item(name.to_owned(), 32767)],
            output: vec![output],
            uuid: Uuid::from_u128(u128::from(net_id)),
            block: "stonecutter".to_owned(),
            priority: VarInt(0),
            unlock_requirement: Some(RecipeUnlockRequirement::always_unlocked()),
            recipe_network_id: VarUInt(net_id),
        }));
    }
}

pub(super) fn stonecutter_output(provider: &dyn RecipeProvider, id: u32) -> Option<(i16, u32)> {
    let index = id.checked_sub(FIRST_CUT)? as usize;
    let cut = RECIPES_STONECUTTING[WINTER_STONECUTTING_START..].get(index)?;
    let (_, output) = enabled(provider, &cut.ingredient, cut.result.id)?;
    let mapping = JavaToBedrockItemMapping::from_java_item_id(output.id)?;
    Some((mapping.bedrock_item.id, mapping.bedrock_data))
}

pub(super) fn potions(provider: &dyn RecipeProvider) -> Vec<BedrockPotionRecipe> {
    // BDS advertises the two freezing mixes per bottle, including splash and
    // lingering bottles. The water-to-mundane rule stays server-side.
    BREWING_RECIPES
        .iter()
        .filter_map(|recipe| {
            if ![Potion::FREEZING.id, Potion::LONG_FREEZING.id].contains(&recipe.to_potion.id)
                || recipe.from_item != recipe.to_item
                || !provider.item_enabled(recipe.from_item)
                || !provider.item_enabled(recipe.ingredient)
            {
                return None;
            }
            let bottle = JavaToBedrockItemMapping::from_java_item_id(recipe.from_item.id)?;
            let reagent = JavaToBedrockItemMapping::from_java_item_id(recipe.ingredient.id)?;
            let aux = |id| i32::try_from(potion_aux(i32::from(id))?).ok().map(VarInt);
            Some(BedrockPotionRecipe {
                input_potion_id: VarInt::from(bottle.bedrock_item.id),
                input_potion_metadata: aux(recipe.from_potion.id)?,
                reagent_item_id: VarInt::from(reagent.bedrock_item.id),
                reagent_item_metadata: VarInt(reagent.bedrock_data.cast_signed()),
                output_potion_id: VarInt::from(bottle.bedrock_item.id),
                output_potion_metadata: aux(recipe.to_potion.id)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::RecipeManager;
    use sculith_protocol::codec::recipe::DynamicRecipe;

    struct CalciteOnly;
    impl RecipeProvider for CalciteOnly {
        fn item_enabled(&self, item: &Item) -> bool {
            item == &Item::CALCITE || item == &Item::CALCITE_SLAB
        }
        fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe> {
            Vec::new()
        }
    }

    #[test]
    fn snow_bricks_require_full_blocks_in_the_bedrock_registry() {
        let manager = RecipeManager::new();
        let current = super::super::crafting_data(&manager, false);
        let snow = current.recipes.iter().find_map(|recipe| match recipe {
            BedrockRecipe::Shaped(recipe) if recipe.recipe_id == "minecraft:snow_bricks" => {
                Some(recipe.input.clone())
            }
            _ => None,
        });
        assert_eq!(
            snow,
            Some(vec![
                ItemDescriptorCount::item(
                    "minecraft:snow".into(),
                    32767
                );
                4
            ])
        );
    }

    #[test]
    fn protocol_and_module_selection_keep_recipe_ids_stable() -> Result<(), &'static str> {
        let manager = RecipeManager::new();
        let legacy = super::super::crafting_data(&manager, true);
        assert!(legacy.recipes.is_empty() && legacy.potion_mixes.is_empty());
        let current = super::super::crafting_data(&manager, false);
        assert_eq!(
            (
                SHAPED,
                CUTS,
                current.recipes.len(),
                current.potion_mixes.len()
            ),
            (21, 31, 52, 6)
        );
        let mut subset = Vec::new();
        append(&CalciteOnly, &mut subset);
        assert!(potions(&CalciteOnly).is_empty());
        let [BedrockRecipe::Shaped(table), BedrockRecipe::Shapeless(cut)] = subset.as_slice()
        else {
            return Err("expected the calcite slab at both stations");
        };
        assert_eq!(table.recipe_id, "minecraft:calcite_slab");
        assert_eq!(table.output.first().map(|v| v.stack_size), Some(6));
        assert_eq!(cut.output.first().map(|v| v.stack_size), Some(2));
        let id = cut.recipe_network_id.0;
        let expected = stonecutter_output(&CalciteOnly, id).ok_or("missing cut")?;
        assert_eq!(stonecutter_output(&manager, id), Some(expected));
        assert_eq!(
            super::super::stonecutter_output_for_recipe_id(Some(&manager), id, true),
            None
        );
        assert_eq!(stonecutter_output(&CalciteOnly, FIRST_CUT), None);
        assert_eq!(stonecutter_output(&manager, FIRST_DYNAMIC), None);
        Ok(())
    }
}

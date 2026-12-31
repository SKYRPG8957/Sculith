use super::{DynamicRecipe, RecipeManager};
use sculith_data::{
    data_component_impl::PotionContentsImpl, item::Item, item_stack::ItemStack, potion::Potion,
    potion_brewing::BREWING_RECIPES,
};
use sculith_inventory::crafting::recipe_provider::RecipeProvider;
use std::sync::Arc;

pub struct RegisteredBrew {
    pub(crate) input: u16,
    pub(crate) reagent: u16,
    required_potion: Option<i32>,
    output: BrewOutput,
}

#[derive(Clone, Copy)]
pub struct BrewOutput {
    item: &'static Item,
    potion: Option<i32>,
}

fn potion_id(key: &str) -> Option<i32> {
    Potion::from_name(key.strip_prefix("minecraft:").unwrap_or(key)).map(|p| i32::from(p.id))
}

impl RecipeManager {
    // Resolve keys once per data pack / plugin revision. The tick never
    // clones recipes or holds the registry lock while editing an inventory.
    pub(crate) fn brewing_recipes(&self) -> Arc<[RegisteredBrew]> {
        let recipes = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes
            .brewing
            .get_or_init(|| {
                let item = |key: &str| {
                    Item::from_registry_key(key.strip_prefix("minecraft:").unwrap_or(key))
                        .filter(|item| self.item_enabled(item))
                };
                recipes
                    .iter()
                    .filter_map(|entry| {
                        let DynamicRecipe::Brewing(row) = entry else {
                            return None;
                        };
                        let input = item(&row.input_item)?.id;
                        let reagent = item(&row.reagent)?.id;
                        let required_potion = match &row.input_potion {
                            Some(name) => Some(potion_id(name)?),
                            None => None,
                        };
                        Some(RegisteredBrew {
                            input,
                            reagent,
                            required_potion,
                            output: BrewOutput {
                                item: item(&row.output_item)?,
                                potion: row.output_potion.as_deref().and_then(potion_id),
                            },
                        })
                    })
                    .collect()
            })
            .clone()
    }
}

impl BrewOutput {
    pub(crate) fn find(
        ingredient: &Item,
        slot: &ItemStack,
        recipes: &[RegisteredBrew],
    ) -> Option<Self> {
        if slot.is_empty() {
            return None;
        }
        let input = slot.item.id;
        let potion = slot
            .get_data_component::<PotionContentsImpl>()
            .and_then(|contents| contents.potion_id);
        // Built-ins have priority, then the data pack and plugins in registration order.
        for recipe in &BREWING_RECIPES {
            if input == recipe.from_item().id
                && ingredient.id == recipe.ingredient().id
                && potion == Some(i32::from(recipe.from_potion().id))
            {
                return Some(Self {
                    item: recipe.to_item(),
                    potion: Some(i32::from(recipe.to_potion().id)),
                });
            }
        }
        recipes
            .iter()
            .find(|row| {
                row.input == input
                    && row.reagent == ingredient.id
                    && (row.required_potion.is_none() || row.required_potion == potion)
            })
            .map(|row| row.output)
    }

    pub(crate) fn assemble(self, input: &ItemStack) -> ItemStack {
        let mut result = ItemStack::new(1, self.item);
        let mut contents = input
            .get_data_component::<PotionContentsImpl>()
            .cloned()
            .unwrap_or_else(|| PotionContentsImpl {
                potion_id: None,
                custom_color: None,
                custom_effects: Vec::new(),
                custom_name: None,
            });
        if self.potion.is_some() {
            contents.potion_id = self.potion;
        }
        result.set_data_component(contents);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_protocol::codec::recipe::OwnedBrewingRecipe;

    fn brew(output: &str) -> DynamicRecipe {
        DynamicRecipe::Brewing(OwnedBrewingRecipe {
            recipe_id: "test:drink".into(),
            input_item: "minecraft:potion".into(),
            input_potion: Some("minecraft:water".into()),
            reagent: "minecraft:quartz".into(),
            output_item: output.into(),
            output_potion: None,
        })
    }

    fn water() -> ItemStack {
        let mut input = ItemStack::new(1, &Item::POTION);
        input.set_data_component(PotionContentsImpl {
            potion_id: potion_id("water"),
            custom_color: Some(5),
            custom_effects: Vec::new(),
            custom_name: None,
        });
        input
    }

    #[test]
    fn brewing_snapshot_tracks_recipe_reload_and_plugin_removal() -> Result<(), &'static str> {
        let manager = RecipeManager::new();
        let input = water();
        let mix = |book: &[RegisteredBrew]| {
            BrewOutput::find(&Item::QUARTZ, &input, book).map(|output| output.assemble(&input))
        };
        manager.register_plugin_recipes("drinks", [brew("minecraft:splash_potion")]);
        let first = manager.brewing_recipes();
        assert!(Arc::ptr_eq(&first, &manager.brewing_recipes()));
        let potion = mix(&first).ok_or("plugin")?;
        assert_eq!(potion.item.id, Item::SPLASH_POTION.id);
        let contents = potion
            .get_data_component::<PotionContentsImpl>()
            .ok_or("potion contents")?;
        assert_eq!(contents.potion_id, potion_id("water"));
        assert_eq!(contents.custom_color, Some(5));
        assert!(
            BrewOutput::find(&Item::QUARTZ, &ItemStack::new(1, &Item::POTION), &first).is_none()
        );

        manager.set_recipes(vec![brew("minecraft:lingering_potion")]);
        let next = manager.brewing_recipes();
        assert!(!Arc::ptr_eq(&first, &next));
        assert_eq!(
            mix(&next).ok_or("data pack")?.item.id,
            Item::LINGERING_POTION.id
        );
        manager.set_recipes(Vec::new());
        assert!(manager.remove_plugin_recipes("drinks"));
        assert!(manager.brewing_recipes().is_empty());
        assert_eq!(
            mix(&first).ok_or("pinned snapshot")?.item.id,
            Item::SPLASH_POTION.id
        );
        Ok(())
    }

    #[test]
    fn built_in_recipe_keeps_precedence_and_potion_components() -> Result<(), &'static str> {
        let input = water();
        let row = RegisteredBrew {
            input: Item::POTION.id,
            reagent: Item::NETHER_WART.id,
            required_potion: None,
            output: BrewOutput {
                item: &Item::SPLASH_POTION,
                potion: None,
            },
        };
        let result = BrewOutput::find(&Item::NETHER_WART, &input, &[row])
            .ok_or("water to awkward")?
            .assemble(&input);
        assert_eq!(result.item.id, Item::POTION.id);
        let contents = result
            .get_data_component::<PotionContentsImpl>()
            .ok_or("potion contents")?;
        assert_eq!(contents.potion_id, potion_id("awkward"));
        assert_eq!(contents.custom_color, Some(5));
        Ok(())
    }
}

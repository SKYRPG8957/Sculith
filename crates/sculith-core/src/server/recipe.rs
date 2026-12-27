use sculith_protocol::bedrock::client::RecipeSelection;
use std::sync::{Arc, OnceLock, RwLock};

use sculith_inventory::crafting::recipe_provider::RecipeProvider;
pub use sculith_protocol::codec::recipe::DynamicRecipe;

pub(crate) fn command_recipe_id(recipe: &DynamicRecipe) -> Option<&str> {
    recipe.recipe_id().or(match recipe {
        DynamicRecipe::Crafting(
            sculith_protocol::codec::recipe::OwnedCraftingRecipe::Shaped { result, .. }
            | sculith_protocol::codec::recipe::OwnedCraftingRecipe::Shapeless { result, .. },
        ) => Some(result.item_id.as_str()),
        _ => None,
    })
}

pub struct RecipeManager {
    content: Option<Arc<crate::content::Content>>,
    bedrock: [OnceLock<Option<Arc<RecipeSelection>>>; 2],
    dynamic_recipes: RwLock<Vec<DynamicRecipe>>,
}

impl Default for RecipeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecipeManager {
    #[must_use]
    pub(super) fn with_content(content: Arc<crate::content::Content>) -> Self {
        Self {
            content: Some(content),
            ..Self::new()
        }
    }

    #[must_use]
    pub const fn new() -> Self {
        Self {
            content: None,
            bedrock: [const { OnceLock::new() }; 2],
            dynamic_recipes: RwLock::new(Vec::new()),
        }
    }

    pub(crate) fn bedrock_selection(&self, legacy: bool) -> Option<Arc<RecipeSelection>> {
        let profile = self.content.as_ref()?;
        self.bedrock[usize::from(legacy)]
            .get_or_init(|| {
                match RecipeSelection::for_items(legacy, |item| profile.item(item)) {
                    Ok(active) => active.map(Arc::new),
                    Err(error) => {
                        // Never fall back to the unrestricted catalogue on a decode error.
                        tracing::error!(%error,legacy,"Could not read bundled Bedrock recipes");
                        Some(Arc::new(RecipeSelection::default()))
                    }
                }
            })
            .clone()
    }

    pub fn add_recipe(&self, recipe: DynamicRecipe) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.push(recipe);
    }

    pub fn add_recipes(&self, new_recipes: impl IntoIterator<Item = DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.extend(new_recipes);
    }

    pub fn set_recipes(&self, new_recipes: Vec<DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *recipes = new_recipes;
    }

    pub fn clear(&self) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes.clear();
    }

    pub fn get_dynamic_recipes_internal(&self) -> Vec<DynamicRecipe> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn command_recipe_ids(&self) -> Vec<String> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(command_recipe_id)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

impl RecipeProvider for RecipeManager {
    fn item_enabled(&self, item: &sculith_data::item::Item) -> bool {
        self.content
            .as_ref()
            .is_none_or(|content| content.item(item))
    }

    fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod bedrock_tests;

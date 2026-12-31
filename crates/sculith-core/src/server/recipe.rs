mod brewing;
pub(crate) use brewing::{BrewOutput, RegisteredBrew};
mod java;
mod publish;
mod visibility;
pub(crate) use java::JavaBook;
pub(crate) use visibility::{BookUpdate, RecipeView};

use crate::block::entities::furnace_like_block_entity::{CookingIndex, RegisteredCooking};
use sculith_data::recipes::CookingRecipeKind;
use sculith_protocol::bedrock::client::{BedrockRecipe, RecipeSelection};
use std::sync::{
    Arc, OnceLock, RwLock,
    atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering},
};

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

#[derive(Default)]
struct Recipes {
    base: Vec<DynamicRecipe>,
    // Keep registration order for two recipes that accept the same inputs.
    // Recipe namespaces belong to the recipe author, not necessarily the plugin.
    plugins: Vec<(Box<str>, DynamicRecipe)>,
    cooking: OnceLock<CookingIndex>,
    brewing: OnceLock<Arc<[RegisteredBrew]>>,
    java: OnceLock<Arc<JavaBook>>,
    bedrock: [OnceLock<Arc<[BedrockRecipe]>>; 2],
}

impl Recipes {
    fn iter(&self) -> impl Iterator<Item = &DynamicRecipe> {
        self.base
            .iter()
            .chain(self.plugins.iter().map(|(_, recipe)| recipe))
    }
}

pub struct RecipeManager {
    content: Option<Arc<crate::content::Content>>,
    bedrock: [OnceLock<Option<Arc<RecipeSelection>>>; 2],
    table_keys: [OnceLock<Vec<String>>; 2],
    dynamic_recipes: RwLock<Recipes>,
    revision: AtomicU64,
    changed: AtomicBool,
    publishing: AtomicBool,
    next_java_id: AtomicI32,
    next_bedrock_id: [AtomicU32; 2],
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
            table_keys: [const { OnceLock::new() }; 2],
            bedrock: [const { OnceLock::new() }; 2],
            dynamic_recipes: RwLock::new(Recipes {
                base: Vec::new(),
                plugins: Vec::new(),
                cooking: OnceLock::new(),
                brewing: OnceLock::new(),
                java: OnceLock::new(),
                bedrock: [const { OnceLock::new() }; 2],
            }),
            revision: AtomicU64::new(0),
            changed: AtomicBool::new(false),
            publishing: AtomicBool::new(false),
            next_java_id: AtomicI32::new(0),
            next_bedrock_id: [const { AtomicU32::new(crate::net::bedrock::recipe::FIRST_DYNAMIC) };
                2],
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

    pub(crate) fn furnace_recipe(
        &self,
        station: &CookingRecipeKind,
        input: u16,
    ) -> Option<Arc<RegisteredCooking>> {
        let recipes = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cooking_index(&recipes).get(station, input)
    }

    fn cooking_index<'a>(&self, recipes: &'a Recipes) -> &'a CookingIndex {
        recipes
            .cooking
            .get_or_init(|| CookingIndex::build(recipes.iter(), |item| self.item_enabled(item)))
    }

    fn book_recipes<'a>(
        &'a self,
        recipes: &'a Recipes,
    ) -> impl Iterator<Item = &'a DynamicRecipe> + 'a {
        let cooking = self.cooking_index(recipes);
        recipes
            .iter()
            .enumerate()
            .filter_map(move |(row, recipe)| cooking.book_row(row, recipe))
            .filter(|recipe| {
                use sculith_protocol::codec::recipe::{
                    OwnedCookingRecipeType, OwnedCraftingRecipe,
                };
                // Refuse invalid outputs before assigning either edition an ID.
                // A knowledge book must never consume itself for an empty result.
                let result = match recipe {
                    DynamicRecipe::Crafting(
                        OwnedCraftingRecipe::Shaped { result, .. }
                        | OwnedCraftingRecipe::Shapeless { result, .. },
                    ) => result,
                    DynamicRecipe::Cooking(OwnedCookingRecipeType::CampfireCooking(row)) => {
                        &row.result
                    }
                    _ => return true,
                };
                result
                    .to_item_stack()
                    .is_some_and(|stack| self.item_enabled(stack.item))
            })
    }
    pub(crate) fn bedrock_recipes(&self, legacy: bool) -> Arc<[BedrockRecipe]> {
        let recipes = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = usize::from(legacy);
        recipes.bedrock[index]
            .get_or_init(|| {
                crate::net::bedrock::recipe::dynamic_rows(
                    self.book_recipes(&recipes),
                    legacy,
                    &self.next_bedrock_id[index],
                )
            })
            .clone()
    }

    fn update(&self, apply: impl FnOnce(&mut Recipes) -> bool) -> bool {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !apply(&mut recipes) {
            return false;
        }
        // Clear only cached views. Display/network counters belong to the
        // server and must survive a reload, including a full clear().
        let _ = recipes.cooking.take();
        let _ = recipes.brewing.take();
        let _ = recipes.java.take();
        for book in &mut recipes.bedrock {
            let _ = book.take();
        }
        self.revision.fetch_add(1, Ordering::Release);
        self.changed.store(true, Ordering::Release);
        true
    }

    pub fn add_recipe(&self, recipe: DynamicRecipe) {
        self.add_recipes([recipe]);
    }

    pub fn add_recipes(&self, new_recipes: impl IntoIterator<Item = DynamicRecipe>) {
        self.update(|recipes| {
            let before = recipes.base.len();
            recipes.base.extend(new_recipes);
            recipes.base.len() != before
        });
    }

    /// A data pack reload replaces the base recipes, leaving live plugins intact.
    pub fn set_recipes(&self, new_recipes: Vec<DynamicRecipe>) {
        self.update(|recipes| {
            recipes.base = new_recipes;
            true
        });
    }

    pub(crate) fn register_plugin_recipes(
        &self,
        owner: &str,
        batch: impl IntoIterator<Item = DynamicRecipe>,
    ) {
        self.update(|recipes| {
            let mut changed = false;
            for recipe in batch {
                if let Some(id) = recipe.recipe_id()
                    && let Some((_, old)) = recipes
                        .plugins
                        .iter_mut()
                        .find(|(name, r)| name.as_ref() == owner && r.recipe_id() == Some(id))
                {
                    *old = recipe;
                } else {
                    recipes.plugins.push((owner.into(), recipe));
                }
                changed = true;
            }
            changed
        });
    }

    pub(crate) fn remove_plugin_recipes(&self, owner: &str) -> bool {
        self.update(|recipes| {
            let before = recipes.plugins.len();
            recipes.plugins.retain(|(name, _)| name.as_ref() != owner);
            recipes.plugins.len() != before
        })
    }

    pub fn clear(&self) {
        self.update(|recipes| {
            *recipes = Recipes::default();
            true
        });
    }

    pub fn get_dynamic_recipes_internal(&self) -> Vec<DynamicRecipe> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub(crate) fn command_recipe_ids(&self) -> Vec<String> {
        // /recipe give and take can address only rows with a live display ID.
        self.java_book()
            .recipes()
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

    fn recipe_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe> {
        self.get_dynamic_recipes_internal()
    }
}

#[cfg(test)]
mod bedrock_tests;

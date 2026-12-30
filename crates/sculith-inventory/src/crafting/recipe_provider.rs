use sculith_protocol::codec::recipe::DynamicRecipe;

pub trait RecipeProvider: Send + Sync {
    /// Changes whenever an open crafting grid needs to re-evaluate its result.
    fn recipe_revision(&self) -> u64 {
        0
    }

    fn item_enabled(&self, _item: &sculith_data::item::Item) -> bool {
        true
    }

    fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe>;
}

#[derive(Clone, Copy)]
pub enum GenericRecipe<'a> {
    Vanilla(&'a sculith_data::recipes::CraftingRecipeTypes),
    Dynamic(&'a sculith_protocol::codec::recipe::OwnedCraftingRecipe),
}

#[derive(Clone, Copy)]
pub enum IngredientRef<'a> {
    Vanilla(&'a sculith_data::recipes::RecipeIngredientTypes),
    Dynamic(&'a sculith_protocol::codec::recipe::OwnedRecipeIngredient),
}

impl IngredientRef<'_> {
    #[must_use]
    pub fn match_item(&self, item: &sculith_data::item::Item) -> bool {
        match self {
            Self::Vanilla(v) => v.match_item(item),
            Self::Dynamic(d) => d.match_item(item),
        }
    }
}

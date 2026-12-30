use sculith_data::recipes::RecipeCategoryTypes;

use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::Taggable;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum OwnedRecipeIngredient {
    Simple(String),
    Tagged(String),
    OneOf(Vec<String>),
}

impl OwnedRecipeIngredient {
    /// Treat short tag names just like the item registry does during matching.
    #[must_use]
    pub fn item_tag(tag: &str) -> std::borrow::Cow<'_, str> {
        let tag = tag.strip_prefix('#').unwrap_or(tag);
        if tag.contains(':') {
            std::borrow::Cow::Borrowed(tag)
        } else {
            std::borrow::Cow::Owned(format!("minecraft:{tag}"))
        }
    }

    #[must_use]
    pub fn match_item(&self, item: &Item) -> bool {
        match self {
            Self::Simple(id) => {
                let name = format!("minecraft:{}", item.registry_key);
                name == *id
            }
            Self::Tagged(tag) => item.is_tagged_with(tag).unwrap_or(false),
            Self::OneOf(ids) => {
                let name = format!("minecraft:{}", item.registry_key);
                ids.contains(&name)
            }
        }
    }
}

/// A recipe owns a frozen copy of its output, never a live inventory stack.
/// Cloning the catalogue shares component data until a matching output is built.
#[derive(Clone)]
pub struct OwnedRecipeResult {
    pub item_id: String,
    pub count: u8,
    template: Option<Arc<ItemStack>>,
}

impl std::fmt::Debug for OwnedRecipeResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedRecipeResult")
            .field("item_id", &self.item_id)
            .field("count", &self.count)
            .field(
                "template",
                &self.template.as_ref().map(|stack| stack.patch.len()),
            )
            .finish()
    }
}

impl From<&ItemStack> for OwnedRecipeResult {
    fn from(stack: &ItemStack) -> Self {
        Self {
            item_id: stack.item.registry_key.to_owned(),
            count: stack.item_count,
            template: (!stack.patch.is_empty()).then(|| Arc::new(stack.clone())),
        }
    }
}

impl OwnedRecipeResult {
    #[must_use]
    pub const fn new(item_id: String, count: u8) -> Self {
        Self {
            item_id,
            count,
            template: None,
        }
    }

    /// Materialize a separate stack for each preview or craft. In particular,
    /// never reuse the template's Bedrock stack network ID.
    #[must_use]
    pub fn to_item_stack(&self) -> Option<ItemStack> {
        let item = Item::from_registry_key(&self.item_id)?;
        let stack = match &self.template {
            Some(template) if template.item.id != item.id => return None,
            Some(template) => template.copy_with_count(self.count),
            None => ItemStack::new(self.count, item),
        };
        (!stack.is_empty() && stack.item_count <= stack.get_max_stack_size()).then_some(stack)
    }
}

#[derive(Clone, Debug)]
pub enum OwnedCraftingRecipe {
    Shaped {
        recipe_id: Option<String>,
        category: RecipeCategoryTypes,
        group: Option<String>,
        show_notification: bool,
        key: Vec<(char, OwnedRecipeIngredient)>,
        pattern: Vec<String>,
        result: OwnedRecipeResult,
    },
    Shapeless {
        recipe_id: Option<String>,
        category: RecipeCategoryTypes,
        group: Option<String>,
        ingredients: Vec<OwnedRecipeIngredient>,
        result: OwnedRecipeResult,
    },
}

impl OwnedCraftingRecipe {
    /// Recipe symbols occupy grid cells, independent of their UTF-8 byte count.
    #[must_use]
    pub fn fits_grid(&self, side: usize) -> bool {
        match self {
            Self::Shapeless { ingredients, .. } => {
                (1..=side.saturating_mul(side)).contains(&ingredients.len())
            }
            Self::Shaped { pattern, key, .. } => {
                let width = pattern.first().map_or(0, |row| row.chars().count());
                (1..=side).contains(&width)
                    && (1..=side).contains(&pattern.len())
                    && pattern.iter().any(|row| row.chars().any(|c| c != ' '))
                    && pattern.iter().all(|row| {
                        row.chars().count() == width
                            && row
                                .chars()
                                .all(|c| c == ' ' || key.iter().any(|(k, _)| *k == c))
                    })
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct OwnedCookingRecipe {
    pub recipe_id: String,
    pub category: RecipeCategoryTypes,
    pub group: Option<String>,
    pub ingredient: OwnedRecipeIngredient,
    pub cooking_time: i32,
    pub experience: f32,
    pub result: OwnedRecipeResult,
}

#[derive(Clone, Debug)]
pub enum OwnedCookingRecipeType {
    Blasting(OwnedCookingRecipe),
    Smelting(OwnedCookingRecipe),
    Smoking(OwnedCookingRecipe),
    CampfireCooking(OwnedCookingRecipe),
}

#[derive(Clone, Debug)]
pub struct OwnedBrewingRecipe {
    pub recipe_id: String,
    pub input_item: String,
    pub input_potion: Option<String>,
    pub reagent: String,
    pub output_item: String,
    pub output_potion: Option<String>,
}

#[derive(Clone, Debug)]
pub struct OwnedStonecutterRecipe {
    pub recipe_id: String,
    pub group: Option<String>,
    pub ingredient: OwnedRecipeIngredient,
    pub result: OwnedRecipeResult,
}

#[derive(Clone, Debug)]
pub struct OwnedSmithingTransformRecipe {
    pub recipe_id: String,
    pub template: OwnedRecipeIngredient,
    pub base: OwnedRecipeIngredient,
    pub addition: OwnedRecipeIngredient,
    pub result: OwnedRecipeResult,
}

#[derive(Clone, Debug)]
pub struct OwnedSmithingTrimRecipe {
    pub recipe_id: String,
    pub template: OwnedRecipeIngredient,
    pub base: OwnedRecipeIngredient,
    pub addition: OwnedRecipeIngredient,
    pub pattern: String,
}

#[derive(Clone, Debug)]
pub struct OwnedSpecialCraftingRecipe {
    pub recipe_id: String,
    pub category: RecipeCategoryTypes,
}

#[derive(Clone, Debug)]
pub enum DynamicRecipe {
    Crafting(OwnedCraftingRecipe),
    Cooking(OwnedCookingRecipeType),
    Brewing(OwnedBrewingRecipe),
    Stonecutting(OwnedStonecutterRecipe),
    SmithingTransform(OwnedSmithingTransformRecipe),
    SmithingTrim(OwnedSmithingTrimRecipe),
    SpecialCrafting(OwnedSpecialCraftingRecipe),
}

impl DynamicRecipe {
    #[must_use]
    pub fn has_java_display(&self) -> bool {
        match self {
            Self::Crafting(crafting) => crafting.fits_grid(3),
            Self::Cooking(_) => true,
            _ => false,
        }
    }

    #[must_use]
    pub fn recipe_id(&self) -> Option<&str> {
        match self {
            Self::Crafting(
                OwnedCraftingRecipe::Shaped { recipe_id, .. }
                | OwnedCraftingRecipe::Shapeless { recipe_id, .. },
            ) => recipe_id.as_deref(),
            Self::Cooking(
                OwnedCookingRecipeType::Blasting(r)
                | OwnedCookingRecipeType::Smelting(r)
                | OwnedCookingRecipeType::Smoking(r)
                | OwnedCookingRecipeType::CampfireCooking(r),
            ) => Some(&r.recipe_id),
            Self::Brewing(r) => Some(&r.recipe_id),
            Self::Stonecutting(r) => Some(&r.recipe_id),
            Self::SmithingTransform(r) => Some(&r.recipe_id),
            Self::SmithingTrim(r) => Some(&r.recipe_id),
            Self::SpecialCrafting(r) => Some(&r.recipe_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::data_component::DataComponent;
    use sculith_nbt::tag::NbtTag;

    #[test]
    fn recipe_snapshots_components_and_issues_independent_stacks() -> Result<(), &'static str> {
        let mut output = ItemStack::new(2, &Item::DIAMOND);
        output.set_custom_name("Festival token".to_owned());
        output.set_custom_data("festival", "round", NbtTag::Int(7));
        output.remove_data_component(DataComponent::Rarity);
        let recipe = OwnedRecipeResult::from(&output);
        let mut other = recipe.clone();
        let mut first = recipe.to_item_stack().ok_or("first output")?;
        assert!(first.are_equal(&output));
        assert_ne!(first.uid, output.uid);
        output.remove_custom_name();
        first.set_custom_name("Changed".to_owned());
        let second = other.to_item_stack().ok_or("second output")?;
        assert!(second.has_custom_name());
        assert!(!second.are_items_and_components_equal(&first));
        assert_ne!(first.uid, second.uid);
        other.item_id = "minecraft:emerald".to_owned();
        assert!(other.to_item_stack().is_none());
        assert_eq!(
            second.get_custom_data("festival", "round"),
            Some(NbtTag::Int(7))
        );
        assert!(
            second
                .patch
                .iter()
                .any(|(id, value)| *id == DataComponent::Rarity && value.is_none())
        );
        Ok(())
    }

    #[test]
    fn rejects_empty_unknown_and_overstacked_recipe_results() {
        for (name, count) in [
            ("air", 1),
            ("diamond", 0),
            ("diamond", 65),
            ("unknown:token", 1),
        ] {
            assert!(
                OwnedRecipeResult::new(name.into(), count)
                    .to_item_stack()
                    .is_none()
            );
        }
    }
}

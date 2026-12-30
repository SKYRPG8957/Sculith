use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering},
};

use sculith_protocol::{
    codec::{recipe::DynamicRecipe, var_int::VarInt},
    java::client::play::{CRecipeBookAdd, RecipeDisplayIds},
};

use super::RecipeManager;

/// One snapshot serves initial sync, recipe commands, knowledge books and
/// placement. Each list gets a fresh ID range so a delayed click cannot select
/// a different recipe after a reload.
#[derive(Default)]
pub struct JavaBook {
    recipes: Vec<DynamicRecipe>,
    ids: Vec<RecipeDisplayIds>,
}

impl JavaBook {
    fn build<'a>(rows: impl Iterator<Item = &'a DynamicRecipe>, next: &AtomicI32) -> Self {
        let recipes: Vec<_> = rows.filter(|r| r.has_java_display()).cloned().collect();
        let base = CRecipeBookAdd::first_dynamic_id();
        let Ok(count) = i32::try_from(recipes.len()) else {
            tracing::error!("Too many Java recipe displays");
            return Self::default();
        };
        let Ok(start) = next.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.max(base).checked_add(count)
        }) else {
            tracing::error!("Java recipe display IDs exhausted");
            return Self::default();
        };
        let first = start.max(base);
        // Built-in groups are dense and below base. The first dynamic display
        // in each group supplies its ID, even for a grant of another member.
        let mut groups = std::collections::HashMap::new();
        let ids = (first..first + count)
            .zip(&recipes)
            .map(|(id, row)| RecipeDisplayIds {
                display: VarInt(id),
                group: group_name(row).map(|name| *groups.entry(name).or_insert(id)),
            })
            .collect();
        Self { recipes, ids }
    }

    pub(crate) fn get(&self, display_id: i32) -> Option<&DynamicRecipe> {
        let index = self
            .ids
            .binary_search_by_key(&display_id, |ids| ids.display.0)
            .ok()?;
        self.recipes.get(index)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (RecipeDisplayIds, &DynamicRecipe)> {
        self.ids.iter().copied().zip(&self.recipes)
    }

    pub(crate) fn ids(&self) -> &[RecipeDisplayIds] {
        &self.ids
    }

    pub(crate) fn recipes(&self) -> &[DynamicRecipe] {
        &self.recipes
    }
}

fn group_name(recipe: &DynamicRecipe) -> Option<&str> {
    use sculith_protocol::codec::recipe::{OwnedCookingRecipeType, OwnedCraftingRecipe};
    match recipe {
        DynamicRecipe::Crafting(
            OwnedCraftingRecipe::Shaped { group, .. }
            | OwnedCraftingRecipe::Shapeless { group, .. },
        ) => group.as_deref(),
        DynamicRecipe::Cooking(
            OwnedCookingRecipeType::Smelting(row)
            | OwnedCookingRecipeType::Blasting(row)
            | OwnedCookingRecipeType::Smoking(row)
            | OwnedCookingRecipeType::CampfireCooking(row),
        ) => row.group.as_deref(),
        _ => None,
    }
}

impl RecipeManager {
    pub(crate) fn java_book(&self) -> Arc<JavaBook> {
        let recipes = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recipes
            .java
            .get_or_init(|| {
                Arc::new(JavaBook::build(
                    self.book_recipes(&recipes),
                    &self.next_java_id,
                ))
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::{item::Item, item_stack::ItemStack, recipes::RecipeCategoryTypes};
    use sculith_protocol::codec::recipe::{
        OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult, OwnedStonecutterRecipe,
    };

    fn token(id: &str, count: u8) -> DynamicRecipe {
        DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: Some(id.to_owned()),
            category: RecipeCategoryTypes::Misc,
            group: None,
            ingredients: vec![OwnedRecipeIngredient::Simple(
                "minecraft:nether_star".into(),
            )],
            result: OwnedRecipeResult::from(&ItemStack::new(count, &Item::DIAMOND)),
        })
    }

    #[test]
    fn book_omits_results_that_cannot_be_crafted() {
        let manager = RecipeManager::new();
        manager.set_recipes(vec![
            token("pack:too_many", 65),
            token("pack:one_stack", 64),
        ]);
        assert_eq!(manager.command_recipe_ids(), ["pack:one_stack"]);
        for legacy in [true, false] {
            assert_eq!(manager.bedrock_recipes(legacy).len(), 1);
        }
    }

    #[test]
    fn filtering_keeps_the_first_group_members_display_id() {
        let grouped = |name: &str, group: &str| {
            let mut row = token(name, 1);
            if let DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless { group: key, .. }) =
                &mut row
            {
                *key = Some(group.to_owned());
            }
            row
        };
        let manager = RecipeManager::new();
        manager.set_recipes(vec![
            grouped("pack:one", "boat"),
            grouped("pack:two", "other"),
            grouped("pack:three", "boat"),
            token("pack:four", 1),
        ]);
        let book = manager.java_book();
        let first = book.ids[0].display.0;
        assert!(first >= CRecipeBookAdd::first_dynamic_id());
        assert_eq!(book.ids[0].group, Some(first));
        assert_eq!(book.ids[1].group, Some(first + 1));
        assert_eq!(book.ids[2].group, Some(first));
        assert_eq!(book.ids[3].group, None);
    }

    #[test]
    fn book_ids_survive_filtering_and_never_point_to_a_replacement() -> Result<(), &'static str> {
        let manager = RecipeManager::new();
        let stone = DynamicRecipe::Stonecutting(OwnedStonecutterRecipe {
            recipe_id: "maps:slab".into(),
            group: None,
            ingredient: OwnedRecipeIngredient::Simple("minecraft:stone".into()),
            result: OwnedRecipeResult::from(&ItemStack::new(2, &Item::STONE_SLAB)),
        });
        manager.set_recipes(vec![stone, token("pack:gift", 1)]);
        manager.register_plugin_recipes("games", [token("festival:pass", 2)]);
        manager.register_plugin_recipes("shop", [token("festival:coin", 3)]);
        let book = manager.java_book();
        assert!(Arc::ptr_eq(&book, &manager.java_book()));
        assert_eq!(book.ids.len(), 3);
        assert_eq!(
            manager.command_recipe_ids(),
            ["pack:gift", "festival:pass", "festival:coin"]
        );
        let id = book.ids[1].display.0;
        assert_eq!(
            book.get(id).and_then(DynamicRecipe::recipe_id),
            Some("festival:pass")
        );
        assert!(!manager.remove_plugin_recipes("festival"));
        assert!(Arc::ptr_eq(&book, &manager.java_book()));

        manager.set_recipes(vec![token("pack:other", 4)]);
        let refreshed = manager.java_book();
        assert_eq!(refreshed.ids.len(), 3);
        assert!(refreshed.get(id).is_none());
        assert!(manager.remove_plugin_recipes("games"));
        let unloaded = manager.java_book();
        assert_eq!(unloaded.ids.len(), 2);
        assert_eq!(unloaded.recipes[1].recipe_id(), Some("festival:coin"));
        manager.register_plugin_recipes(
            "games",
            [token("festival:pass", 5), token("festival:pass", 6)],
        );
        let reloaded = manager.java_book();
        assert!(reloaded.get(id).is_none());
        assert_eq!(reloaded.ids.len(), 3);
        let row = reloaded.recipes.last().ok_or("missing replacement")?;
        assert!(
            matches!(row, DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {result,..}) if result.count == 6)
        );
        manager.clear();
        manager.add_recipe(token("server:token", 1));
        assert!(manager.java_book().get(id).is_none());
        Ok(())
    }
}

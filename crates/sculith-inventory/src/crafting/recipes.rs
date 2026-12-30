//! Recipe-related types and traits.
//!
//! This module defines the interfaces for recipe handling in crafting systems.
//! It provides traits for screen handlers that can find recipes and inventories
//! that can serve as recipe input.
//!
//! # Recipe System
//!
//! The recipe system involves:
//! - [`RecipeFinderScreenHandler`] - Screen handlers that can find matching recipes
//! - [`RecipeInputInventory`] - Inventories that provide crafting input
//! - [`RecipeMatcher`] - Helper for matching items to recipes
//! - [`RecipeFinder`] - Helper for finding recipes

use crate::inventory::Inventory;
use sculith_data::item_stack::ItemStack;
use std::borrow::Borrow;

/// Helper struct for matching recipe ingredients.
// RecipeMatcher.java
pub struct RecipeMatcher;

impl RecipeMatcher {
    /// Assign up to nine requests to sources. Each bit in a request names one
    /// accepted source. A grid slot has capacity one, a stack can fill several
    /// recipe-book slots. Move an earlier choice only if a later one needs it.
    #[must_use]
    pub fn assign(choices: &[u64], capacity: &[u8]) -> Option<[usize; 9]> {
        fn place(
            index: usize,
            choices: &[u64],
            left: &mut [u8; 64],
            assigned: &mut [usize; 9],
            seen: &mut u64,
        ) -> bool {
            while choices[index] & !*seen != 0 {
                let source = (choices[index] & !*seen).trailing_zeros() as usize;
                *seen |= 1 << source;
                if left[source] > 0 {
                    left[source] -= 1;
                } else if !(0..choices.len()).any(|other| {
                    assigned[other] == source && place(other, choices, left, assigned, seen)
                }) {
                    continue;
                }
                assigned[index] = source;
                return true;
            }
            false
        }

        let mut assigned = [usize::MAX; 9];
        let mut left = [0; 64];
        left.get_mut(..capacity.len())?.copy_from_slice(capacity);
        if choices.is_empty() || choices.len() > assigned.len() {
            return None;
        }
        (0..choices.len())
            .all(|i| place(i, choices, &mut left, &mut assigned, &mut 0))
            .then_some(assigned)
    }

    /// Each occupied slot supplies exactly one ingredient, regardless of stack size.
    pub fn shapeless<T, S: Borrow<ItemStack>>(
        ingredients: &[T],
        slots: impl IntoIterator<Item = S>,
        accepts: impl Fn(&T, &ItemStack) -> bool,
    ) -> bool {
        let mut masks = [0u64; 9];
        if ingredients.len() > masks.len() {
            return false;
        }
        let mut count = 0;
        for slot in slots {
            let stack = slot.borrow();
            if stack.is_empty() {
                continue;
            }
            if count == ingredients.len() {
                return false;
            }
            for (i, ingredient) in ingredients.iter().enumerate() {
                if accepts(ingredient, stack) {
                    masks[count] |= 1 << i;
                }
            }
            if masks[count] == 0 {
                return false;
            }
            count += 1;
        }
        count == ingredients.len() && Self::assign(&masks[..count], &[1; 9]).is_some()
    }
}

/// Helper struct for finding recipes.
// RecipeFinder.java
pub struct RecipeFinder;

/// Trait for screen handlers that can find crafting recipes.
///
/// Screen handlers implementing this trait can search for recipes
/// that match the current input inventory state.
// AbstractRecipeScreenHandle.java
pub trait RecipeFinderScreenHandler {}

/// Trait for inventories that serve as recipe input.
///
/// Crafting grids implement this trait to provide their dimensions
/// and item access for recipe matching.
pub trait RecipeInputInventory: Inventory {
    /// Gets the width of the crafting grid.
    fn get_width(&self) -> usize;

    /// Gets the height of the crafting grid.
    fn get_height(&self) -> usize;

    // TODO: Additional methods for recipe input handling
    // fn get_held_stacks(), Get a lock on the inventory instead
    // createRecipeInput
    // createPositionedRecipeInput
}

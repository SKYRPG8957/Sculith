use crate::packet::MultiVersionJavaPacket;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::packet::clientbound::play::RECIPE_BOOK_ADD;
use sculith_data::recipes::{
    CRAFTING_RECIPE_IDS, CookingRecipeType, CraftingRecipeTypes, RECIPES_COOKING, RECIPES_CRAFTING,
    RecipeCategoryTypes, RecipeIngredientTypes, RecipeResultStruct, WINTER_CRAFTING_START,
};
use sculith_macros::java_packet;
use sculith_util::version::JavaMinecraftVersion;
use std::borrow::Cow;
use std::{collections::HashMap, io::Write};

use crate::codec::item_stack_seralizer::ItemStackTemplateSerializer;
use crate::{ClientPacket, VarInt, WritingError, ser::NetworkWriteExt};

// Recipe Display type IDs
const RECIPE_DISPLAY_SHAPELESS: i32 = 0;
const RECIPE_DISPLAY_SHAPED: i32 = 1;
const RECIPE_DISPLAY_FURNACE: i32 = 2;

// Slot Display base type IDs (26.2)
const SLOT_DISPLAY_EMPTY: u32 = 0;
const SLOT_DISPLAY_ANY_FUEL: u32 = 1;
const SLOT_DISPLAY_ITEM: u32 = 4;
const SLOT_DISPLAY_ITEM_STACK: u32 = 5;
const SLOT_DISPLAY_COMPOSITE: u32 = 10;

const ENTRY_FLAG_NOTIFICATION: u8 = 0x01;
const ENTRY_FLAG_HIGHLIGHT: u8 = 0x02;

// RecipeBookCategory IDs
const CATEGORY_CRAFTING_BUILDING: i32 = 0;
const CATEGORY_CRAFTING_REDSTONE: i32 = 1;
const CATEGORY_CRAFTING_EQUIPMENT: i32 = 2;
const CATEGORY_CRAFTING_MISC: i32 = 3;
const CATEGORY_FURNACE_FOOD: i32 = 4;
const CATEGORY_FURNACE_BLOCKS: i32 = 5;
const CATEGORY_FURNACE_MISC: i32 = 6;
const CATEGORY_BLAST_FURNACE_BLOCKS: i32 = 7;
const CATEGORY_BLAST_FURNACE_MISC: i32 = 8;
const CATEGORY_SMOKER_FOOD: i32 = 9;
const CATEGORY_CAMPFIRE: i32 = 12;

use crate::codec::recipe::DynamicRecipe;

/// Clientbound packet that adds recipes to the client's recipe book.
/// `replace = true` means the client replaces its current recipe list.
#[java_packet(RECIPE_BOOK_ADD)]
pub struct CRecipeBookAdd<'a> {
    pub replace: bool,
    pub dynamic_recipes: &'a [DynamicRecipe],
}

impl<'a> CRecipeBookAdd<'a> {
    #[must_use]
    pub const fn new(replace: bool, dynamic_recipes: &'a [DynamicRecipe]) -> Self {
        Self {
            replace,
            dynamic_recipes,
        }
    }
}

fn write_item_slot_display(
    write: &mut impl Write,
    item: &Item,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(SLOT_DISPLAY_ITEM as i32))?;
    write.write_var_int(&VarInt(i32::from(item.java_id(version))))?;
    Ok(())
}

fn write_item_stack_slot_display(
    write: &mut impl Write,
    item: &Item,
    count: u8,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let static_item = Item::from_id(item.id)
        .ok_or_else(|| WritingError::Message(format!("item id {} must exist", item.id)))?;
    write_stack_slot_display(write, ItemStack::new(count, static_item), version)
}

fn write_stack_slot_display(
    write: &mut impl Write,
    stack: ItemStack,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    // A result without an `id` lowers to air, which vanilla rejects as an item stack
    if stack.is_empty() {
        return write_empty_slot_display(write, version);
    }
    write.write_var_int(&VarInt(SLOT_DISPLAY_ITEM_STACK as i32))?;
    ItemStackTemplateSerializer::from(stack).write_with_version(write, &version)
}

fn write_empty_slot_display(
    write: &mut impl Write,
    _version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(SLOT_DISPLAY_EMPTY as i32))?;
    Ok(())
}

fn write_any_fuel_slot_display(
    write: &mut impl Write,
    _version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(SLOT_DISPLAY_ANY_FUEL as i32))?;
    Ok(())
}

fn resolve_item_tag(tag: &str, version: JavaMinecraftVersion) -> Option<Vec<&'static Item>> {
    let full_tag = crate::codec::recipe::OwnedRecipeIngredient::item_tag(tag);

    let item_names =
        sculith_data::tag::get_registry_key_tags(version, sculith_data::tag::RegistryKey::Item)
            .and_then(|map| map.get(full_tag.as_ref()))
            .map(|t| t.0)
            .or_else(|| {
                sculith_data::tag::get_tag_values(
                    sculith_data::tag::RegistryKey::Item,
                    full_tag.as_ref(),
                )
            })?;

    let mut items = Vec::new();
    for name in item_names {
        let key = name.strip_prefix("minecraft:").unwrap_or(name);
        if let Some(item) = Item::from_registry_key(key) {
            items.push(item);
        }
    }
    if items.is_empty() { None } else { Some(items) }
}

fn write_ingredient_slot_display(
    write: &mut impl Write,
    ingredient: &RecipeIngredientTypes,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        RecipeIngredientTypes::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            if let Some(item) = Item::from_registry_key(key) {
                write_item_slot_display(write, item, version)?;
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        RecipeIngredientTypes::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                if items.len() == 1 {
                    write_item_slot_display(write, items[0], version)?;
                } else {
                    write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                    write.write_var_int(&VarInt(items.len() as i32))?;
                    for item in &items {
                        write_item_slot_display(write, item, version)?;
                    }
                }
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        RecipeIngredientTypes::OneOf(ids) => {
            let mut items: Vec<&Item> = Vec::new();
            for id in *ids {
                let key = id.strip_prefix("minecraft:").unwrap_or(id);
                if let Some(item) = Item::from_registry_key(key) {
                    items.push(item);
                }
            }
            if items.is_empty() {
                write_empty_slot_display(write, version)?;
            } else if items.len() == 1 {
                write_item_slot_display(write, items[0], version)?;
            } else {
                write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                write.write_var_int(&VarInt(items.len() as i32))?;
                for item in &items {
                    write_item_slot_display(write, item, version)?;
                }
            }
        }
    }
    Ok(())
}

/// Write a single Ingredient as a `HolderSet`<Item> for craftingRequirements.
///
/// Vanilla wire format for `ByteBufCodecs.holderSet(Registries.ITEM)`:
///   VarInt(0)     -> named tag reference (followed by `ResourceLocation`)
///   VarInt(n + 1) -> direct list of n item IDs
fn write_ingredient_holderset(
    write: &mut impl Write,
    ingredient: &RecipeIngredientTypes,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        RecipeIngredientTypes::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            // 1 item -> VarInt(1 + 1) = VarInt(2)
            write.write_var_int(&VarInt(2))?;
            if let Some(item) = Item::from_registry_key(key) {
                write.write_var_int(&VarInt(i32::from(item.java_id(version))))?;
            } else {
                // Non-empty fallback item to prevent client UnsupportedOperationException
                write.write_var_int(&VarInt(0))?;
            }
        }
        RecipeIngredientTypes::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                write.write_var_int(&VarInt(items.len() as i32 + 1))?;
                for item in &items {
                    write.write_var_int(&VarInt(i32::from(item.java_id(version))))?;
                }
            } else {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                let full_tag = if tag.contains(':') {
                    tag.to_string()
                } else {
                    format!("minecraft:{tag}")
                };
                write.write_var_int(&VarInt(0))?;
                write.write_string(&full_tag)?;
            }
        }
        RecipeIngredientTypes::OneOf(ids) => {
            let items: Vec<i32> = ids
                .iter()
                .filter_map(|id| {
                    let key = id.strip_prefix("minecraft:").unwrap_or(id);
                    Item::from_registry_key(key).map(|item| i32::from(item.java_id(version)))
                })
                .collect();
            if items.is_empty() {
                write.write_var_int(&VarInt(2))?;
                write.write_var_int(&VarInt(0))?;
            } else {
                write.write_var_int(&VarInt(items.len() as i32 + 1))?;
                for id in &items {
                    write.write_var_int(&VarInt(*id))?;
                }
            }
        }
    }
    Ok(())
}

/// Write the `craftingRequirements: Option<List<Ingredient>>` field (present).
fn write_crafting_requirements(
    write: &mut impl Write,
    slots: &[&RecipeIngredientTypes],
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_bool(true)?; // present
    write.write_var_int(&VarInt(slots.len() as i32))?;
    for slot in slots {
        write_ingredient_holderset(write, slot, version)?;
    }
    Ok(())
}

fn write_result_slot_display(
    write: &mut impl Write,
    result: &RecipeResultStruct,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let key = result.id.strip_prefix("minecraft:").unwrap_or(result.id);
    if let Some(item) = Item::from_registry_key(key) {
        write_item_stack_slot_display(write, item, result.count, version)?;
    } else {
        write_empty_slot_display(write, version)?;
    }
    Ok(())
}

fn write_optional_var_int(write: &mut impl Write, value: Option<i32>) -> Result<(), WritingError> {
    let encoded = value.map_or(Ok(0), |v| {
        v.checked_add(1)
            .ok_or_else(|| WritingError::Message(format!("group id {v} overflow")))
    })?;
    write.write_var_int(&VarInt(encoded))?;
    Ok(())
}
const fn entry_flags(replace: bool, notification: bool, highlight: bool) -> u8 {
    if replace {
        return 0;
    }

    (if notification {
        ENTRY_FLAG_NOTIFICATION
    } else {
        0
    }) | (if highlight { ENTRY_FLAG_HIGHLIGHT } else { 0 })
}

const fn crafting_category(cat: &RecipeCategoryTypes) -> i32 {
    match cat {
        RecipeCategoryTypes::Equipment => CATEGORY_CRAFTING_EQUIPMENT,
        RecipeCategoryTypes::Building | RecipeCategoryTypes::Blocks => CATEGORY_CRAFTING_BUILDING,
        RecipeCategoryTypes::Restone => CATEGORY_CRAFTING_REDSTONE,
        RecipeCategoryTypes::Food | RecipeCategoryTypes::Misc => CATEGORY_CRAFTING_MISC,
    }
}

/// Write a single `RecipeDisplayEntry` + flags byte.
/// Returns `Ok(true)` if written, `Ok(false)` if skipped (special recipe).
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn write_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    crafting_table: &Item,
    furnace: &Item,
    blast_furnace: &Item,
    smoker: &Item,
    campfire: &Item,
    crafting_recipe: Option<&CraftingRecipeTypes>,
    cooking_recipe: Option<(&CookingRecipeType, i32)>,
) -> Result<bool, WritingError> {
    if let Some(recipe) = crafting_recipe {
        match recipe {
            CraftingRecipeTypes::CraftingShaped {
                category,
                pattern,
                key,
                result,
                ..
            } => {
                // Compute width and height from pattern
                let height = pattern.len() as i32;
                let width = pattern.first().map_or(0, |r| r.len()) as i32;

                // RecipeDisplayId
                write.write_var_int(&VarInt(display_id))?;
                // RecipeDisplay type = shaped (1)
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPED))?;
                // width, height
                write.write_var_int(&VarInt(width))?;
                write.write_var_int(&VarInt(height))?;
                // ingredients: flat list, row by row
                write.write_var_int(&VarInt(width * height))?;
                for row in *pattern {
                    for ch in row.chars() {
                        if ch == ' ' {
                            write_empty_slot_display(write, version)?;
                        } else if let Some((_, ingredient)) = key.iter().find(|(k, _)| *k == ch) {
                            write_ingredient_slot_display(write, ingredient, version)?;
                        } else {
                            write_empty_slot_display(write, version)?;
                        }
                    }
                }
                // result
                write_result_slot_display(write, result, version)?;
                // craftingStation
                write_item_slot_display(write, crafting_table, version)?;
                // group: OptionalVarInt
                write_optional_var_int(write, group_id)?;
                // category
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: one HolderSet per non-empty grid slot
                // (Ingredient cannot be empty, so empty slots must be excluded)
                {
                    let mut slots: Vec<&RecipeIngredientTypes> = Vec::new();
                    for row in *pattern {
                        for ch in row.chars() {
                            if ch != ' '
                                && let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch)
                            {
                                slots.push(ing);
                            }
                        }
                    }
                    write_crafting_requirements(write, &slots, version)?;
                };
                write.write_u8(flags)?;
            }
            CraftingRecipeTypes::CraftingShapeless {
                category,
                ingredients,
                result,
                ..
            } => {
                // RecipeDisplayId
                write.write_var_int(&VarInt(display_id))?;
                // RecipeDisplay type = shapeless (0)
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
                // ingredients list
                write.write_var_int(&VarInt(ingredients.len() as i32))?;
                for ing in *ingredients {
                    write_ingredient_slot_display(write, ing, version)?;
                }
                // result
                write_result_slot_display(write, result, version)?;
                // craftingStation
                write_item_slot_display(write, crafting_table, version)?;
                // group: OptionalVarInt
                write_optional_var_int(write, group_id)?;
                // category
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: one HolderSet per ingredient
                {
                    let slots: Vec<&RecipeIngredientTypes> = ingredients.iter().collect();
                    write_crafting_requirements(write, &slots, version)?;
                };
                write.write_u8(flags)?;
            }
            CraftingRecipeTypes::CraftingTransmute {
                category,
                input,
                material,
                result,
                ..
            } => {
                // Transmute shown as shapeless with 2 ingredients
                write.write_var_int(&VarInt(display_id))?;
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
                // 2 ingredients
                write.write_var_int(&VarInt(2))?;
                write_ingredient_slot_display(write, input, version)?;
                write_ingredient_slot_display(write, material, version)?;
                write_result_slot_display(write, result, version)?;
                write_item_slot_display(write, crafting_table, version)?;
                write_optional_var_int(write, group_id)?;
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: input + material
                write_crafting_requirements(write, &[input, material], version)?;
                write.write_u8(flags)?;
            }
            // Skip special/decorated_pot recipes as they have no useful display
            CraftingRecipeTypes::CraftingDecoratedPot { .. }
            | CraftingRecipeTypes::CraftingSpecial(_) => {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    if let Some((recipe, book_category)) = cooking_recipe {
        let (cooking, station) = match recipe {
            CookingRecipeType::Smelting(r) => (r, furnace),
            CookingRecipeType::Blasting(r) => (r, blast_furnace),
            CookingRecipeType::Smoking(r) => (r, smoker),
            CookingRecipeType::CampfireCooking(r) => (r, campfire),
        };

        write.write_var_int(&VarInt(display_id))?;
        // RecipeDisplay type = furnace (2)
        write.write_var_int(&VarInt(RECIPE_DISPLAY_FURNACE))?;
        // ingredient
        write_ingredient_slot_display(write, &cooking.ingredient, version)?;
        // fuel: AnyFuel
        write_any_fuel_slot_display(write, version)?;
        // result
        write_result_slot_display(write, &cooking.result, version)?;
        // craftingStation
        write_item_slot_display(write, station, version)?;
        // duration
        write.write_var_int(&VarInt(cooking.cookingtime))?;
        // experience
        write.write_f32_be(cooking.experience)?;
        // group: OptionalVarInt
        write_optional_var_int(write, group_id)?;
        // category
        write.write_var_int(&VarInt(book_category))?;
        // craftingRequirements: the single ingredient
        write_crafting_requirements(write, &[&cooking.ingredient], version)?;
        write.write_u8(flags)?;
        return Ok(true);
    }

    Ok(false)
}

const WINTER_COUNT: usize = RECIPES_CRAFTING.len() - WINTER_CRAFTING_START;
const _: () = assert!(CRAFTING_RECIPE_IDS.len() == RECIPES_CRAFTING.len());

// Zip before filtering: special recipes have data keys but no Java display IDs.
// Keep all winter keys here so older clients retain the same cooking offsets.
static BUILTIN_KEYS: std::sync::LazyLock<Vec<&str>> = std::sync::LazyLock::new(|| {
    RECIPES_CRAFTING
        .iter()
        .zip(CRAFTING_RECIPE_IDS)
        .filter_map(|(row, &key)| match row {
            CraftingRecipeTypes::CraftingSpecial(_)
            | CraftingRecipeTypes::CraftingDecoratedPot { .. } => None,
            _ => Some(key),
        })
        .chain(RECIPES_COOKING.iter().map(|row| match row {
            CookingRecipeType::Smelting(r)
            | CookingRecipeType::Blasting(r)
            | CookingRecipeType::Smoking(r)
            | CookingRecipeType::CampfireCooking(r) => r.recipe_id,
        }))
        .collect()
});

/// IDs assigned together in the complete server book. A partial unlock may
/// contain only a later member of a group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecipeDisplayIds {
    pub display: VarInt,
    pub group: Option<i32>,
}

// Keep the public packet used by plugins unchanged. Server-generated books
// additionally know which items are enabled in this world's content profile.
struct SelectedBook<'a> {
    packet: CRecipeBookAdd<'a>,
    winter: [bool; WINTER_COUNT],
    dynamic_ids: Option<&'a [RecipeDisplayIds]>,
    // None includes all visible built-ins. Some(&[]) sends only dynamic rows.
    builtin: Option<&'a [VarInt]>,
}

impl MultiVersionJavaPacket for SelectedBook<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CRecipeBookAdd::to_id(version)
    }
}

impl ClientPacket for SelectedBook<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.packet.write_book(
            write,
            *version,
            &self.winter,
            self.dynamic_ids,
            self.builtin,
        )
    }
}

impl ClientPacket for CRecipeBookAdd<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.write_book(write, *version, &[true; WINTER_COUNT], None, None)
    }
}

impl<'a> CRecipeBookAdd<'a> {
    #[must_use]
    pub fn with_items(self, enabled: impl Fn(&Item) -> bool) -> impl ClientPacket + Sync + 'a {
        self.select(enabled, None, None)
    }

    /// Contract shared with recipe placement and removal. Hidden winter entries
    /// keep their display IDs, including when the client uses the older registry.
    #[must_use]
    pub fn crafting_display_count() -> usize {
        BUILTIN_KEYS.len() - RECIPES_COOKING.len()
    }

    #[must_use]
    pub fn first_dynamic_id() -> i32 {
        BUILTIN_KEYS.len() as i32
    }

    /// Iterate over built-ins visible on this connection in display order.
    pub fn builtin_recipes(
        version: JavaMinecraftVersion,
        enabled: impl Fn(&Item) -> bool,
    ) -> impl Iterator<Item = (VarInt, &'static str)> {
        Self::builtin_display_ids(version, enabled).map(|id| (id, BUILTIN_KEYS[id.0 as usize]))
    }

    /// Wildcard commands use the same holes as the encoded book. Winter recipes
    /// occupy the last crafting IDs; cooking IDs do not shift on older clients.
    pub fn builtin_display_ids(
        version: JavaMinecraftVersion,
        enabled: impl Fn(&Item) -> bool,
    ) -> impl Iterator<Item = VarInt> {
        let winter = if version.uses_26_4_layout() {
            Self::new(true, &[]).select(enabled, None, None).winter
        } else {
            [false; WINTER_COUNT]
        };
        Self::visible_ids(winter)
    }

    fn visible_ids(winter: [bool; WINTER_COUNT]) -> impl Iterator<Item = VarInt> {
        let end = Self::crafting_display_count();
        let start = end - WINTER_COUNT;
        (0..Self::first_dynamic_id()).filter_map(move |id| {
            let index = id as usize;
            (index < start || index >= end || winter[index - start]).then_some(VarInt(id))
        })
    }

    /// A subset (knowledge book or /recipe give) uses the same IDs as a full
    /// snapshot. It must not unlock unrelated built-in recipes.
    #[must_use]
    pub fn with_display_ids(
        self,
        enabled: impl Fn(&Item) -> bool,
        ids: &'a [RecipeDisplayIds],
        include_builtin: bool,
    ) -> impl ClientPacket + Sync + 'a {
        let builtin: Option<&'a [VarInt]> = if include_builtin { None } else { Some(&[]) };
        self.select(enabled, Some(ids), builtin)
    }

    /// Send an ascending subset of visible built-in IDs alongside dynamic rows.
    #[must_use]
    pub fn with_selected_ids(
        self,
        enabled: impl Fn(&Item) -> bool,
        ids: &'a [RecipeDisplayIds],
        builtin: &'a [VarInt],
    ) -> impl ClientPacket + Sync + 'a {
        self.select(enabled, Some(ids), Some(builtin))
    }

    fn select(
        self,
        enabled: impl Fn(&Item) -> bool,
        dynamic_ids: Option<&'a [RecipeDisplayIds]>,
        builtin: Option<&'a [VarInt]>,
    ) -> SelectedBook<'a> {
        let winter = std::array::from_fn(|index| {
            let CraftingRecipeTypes::CraftingShaped { key, result, .. } =
                &RECIPES_CRAFTING[WINTER_CRAFTING_START + index]
            else {
                return false;
            };
            Item::from_registry_key(result.id).is_some_and(&enabled)
                && key.iter().all(|(_, value)| {
                    matches!(value, RecipeIngredientTypes::Simple(id)
                        if Item::from_registry_key(id).is_some_and(&enabled))
                })
        });
        SelectedBook {
            packet: self,
            winter,
            dynamic_ids,
            builtin,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn write_book(
        &self,
        write: impl Write,
        version: JavaMinecraftVersion,
        winter: &[bool; WINTER_COUNT],
        dynamic_ids: Option<&[RecipeDisplayIds]>,
        builtin: Option<&[VarInt]>,
    ) -> Result<(), WritingError> {
        let winter = if version.uses_26_4_layout() {
            winter
        } else {
            &[false; WINTER_COUNT]
        };
        let mut write = write;

        // Station items (these IDs are stable across all versions we support)
        let crafting_table = Item::from_registry_key("crafting_table")
            .ok_or_else(|| WritingError::Message("crafting_table item must exist".into()))?;
        let furnace = Item::from_registry_key("furnace")
            .ok_or_else(|| WritingError::Message("furnace item must exist".into()))?;
        let blast_furnace = Item::from_registry_key("blast_furnace")
            .ok_or_else(|| WritingError::Message("blast_furnace item must exist".into()))?;
        let smoker = Item::from_registry_key("smoker")
            .ok_or_else(|| WritingError::Message("smoker item must exist".into()))?;
        let campfire = Item::from_registry_key("campfire")
            .ok_or_else(|| WritingError::Message("campfire item must exist".into()))?;

        let builtin_count = if let Some(ids) = builtin {
            // Consume one iterator across the selection. Duplicates, gaps for
            // hidden entries and out-of-order IDs all fail before the header.
            let mut visible = Self::visible_ids(*winter);
            if !ids.iter().all(|wanted| visible.any(|id| id == *wanted)) {
                return Err(WritingError::Message(
                    "Invalid built-in recipe selection".into(),
                ));
            }
            ids.len()
        } else {
            Self::first_dynamic_id() as usize - winter.iter().filter(|enabled| !**enabled).count()
        };
        let include_builtin = builtin_count != 0;
        let mut remaining = builtin.unwrap_or_default().iter().peekable();
        let mut selected =
            |id: i32| builtin.is_none() || remaining.next_if(|wanted| wanted.0 == id).is_some();
        if dynamic_ids.is_some_and(|ids| ids.len() != self.dynamic_recipes.len()) {
            return Err(WritingError::Message(
                "Recipe display ID count mismatch".into(),
            ));
        }
        let dynamic_count = self
            .dynamic_recipes
            .iter()
            .filter(|r| r.has_java_display())
            .count();
        let total = builtin_count + dynamic_count;

        // Entry count (VarInt)
        write.write_var_int(&VarInt(total as i32))?;

        let mut display_id: i32 = 0;
        let mut group_ids: HashMap<Cow<'_, str>, i32> = HashMap::new();
        let mut next_group_id: i32 = 0;
        let highlight = !self.replace;

        // Write crafting recipes
        let crafting = if include_builtin {
            RECIPES_CRAFTING
        } else {
            &[]
        };
        for (index, recipe) in crafting.iter().enumerate() {
            // The shared display IDs are also used for placement, furnace
            // recipes and plugin recipes. Omit hidden rows without renumbering.
            if index >= WINTER_CRAFTING_START && !winter[index - WINTER_CRAFTING_START] {
                display_id += 1;
                continue;
            }
            let (group, notification) = match recipe {
                CraftingRecipeTypes::CraftingShaped {
                    group,
                    show_notification,
                    ..
                } => (group.map(Cow::Borrowed), *show_notification),
                CraftingRecipeTypes::CraftingShapeless { group, .. }
                | CraftingRecipeTypes::CraftingTransmute { group, .. } => {
                    (group.map(Cow::Borrowed), true)
                }
                CraftingRecipeTypes::CraftingDecoratedPot { .. }
                | CraftingRecipeTypes::CraftingSpecial(_) => continue,
            };
            // Resolve groups even for skipped visible rows, exactly as for a full book.
            let group_id = resolve_group_id_owned(&mut group_ids, &mut next_group_id, group);
            if !selected(display_id) {
                display_id += 1;
                continue;
            }
            let flags = entry_flags(self.replace, notification, highlight);
            let written = write_entry(
                &mut write,
                display_id,
                version,
                group_id,
                flags,
                crafting_table,
                furnace,
                blast_furnace,
                smoker,
                campfire,
                Some(recipe),
                None,
            )?;
            if written {
                display_id += 1;
            }
        }

        // Write cooking recipes
        let cooking = if include_builtin {
            RECIPES_COOKING
        } else {
            &[]
        };
        for recipe in cooking {
            let (book_category, group) = match recipe {
                CookingRecipeType::Smelting(r) => (
                    match r.category {
                        RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                        RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                        _ => CATEGORY_FURNACE_MISC,
                    },
                    r.group,
                ),
                CookingRecipeType::Blasting(r) => (
                    match r.category {
                        RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                        _ => CATEGORY_BLAST_FURNACE_MISC,
                    },
                    r.group,
                ),
                CookingRecipeType::Smoking(r) => (CATEGORY_SMOKER_FOOD, r.group),
                CookingRecipeType::CampfireCooking(r) => (CATEGORY_CAMPFIRE, r.group),
            };
            let group_id = resolve_group_id_owned(
                &mut group_ids,
                &mut next_group_id,
                group.map(Cow::Borrowed),
            );
            if !selected(display_id) {
                display_id += 1;
                continue;
            }
            let flags = entry_flags(self.replace, true, highlight);
            write_entry(
                &mut write,
                display_id,
                version,
                group_id,
                flags,
                crafting_table,
                furnace,
                blast_furnace,
                smoker,
                campfire,
                None,
                Some((recipe, book_category)),
            )?;
            display_id += 1;
        }

        if remaining.next().is_some() {
            return Err(WritingError::Message(
                "Built-in recipe count mismatch".into(),
            ));
        }

        // Write dynamic recipes
        for (index, recipe) in self.dynamic_recipes.iter().enumerate() {
            if !recipe.has_java_display() {
                continue;
            }
            let assigned = dynamic_ids.map(|ids| ids[index]);
            let id = assigned.map_or(display_id, |ids| ids.display.0);
            match recipe {
                DynamicRecipe::Crafting(crafting) => {
                    let (group, flags) = match crafting {
                        crate::codec::recipe::OwnedCraftingRecipe::Shaped {
                            group,
                            show_notification,
                            ..
                        } => (
                            group.as_deref().map(Cow::Borrowed),
                            entry_flags(self.replace, *show_notification, highlight),
                        ),
                        crate::codec::recipe::OwnedCraftingRecipe::Shapeless { group, .. } => (
                            group.as_deref().map(Cow::Borrowed),
                            entry_flags(self.replace, true, highlight),
                        ),
                    };
                    let group_id = assigned.map_or_else(
                        || resolve_group_id_owned(&mut group_ids, &mut next_group_id, group),
                        |ids| ids.group,
                    );
                    write_dynamic_crafting_entry(
                        &mut write,
                        id,
                        version,
                        group_id,
                        flags,
                        crafting_table,
                        crafting,
                    )?;
                }
                DynamicRecipe::Cooking(cooking) => {
                    let (book_category, group, owned_cooking) = match cooking {
                        crate::codec::recipe::OwnedCookingRecipeType::Smelting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                                RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                                _ => CATEGORY_FURNACE_MISC,
                            },
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Blasting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                                _ => CATEGORY_BLAST_FURNACE_MISC,
                            },
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Smoking(r) => (
                            CATEGORY_SMOKER_FOOD,
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(r) => {
                            (CATEGORY_CAMPFIRE, r.group.as_deref().map(Cow::Borrowed), r)
                        }
                    };
                    let station = match cooking {
                        crate::codec::recipe::OwnedCookingRecipeType::Smelting(_) => furnace,
                        crate::codec::recipe::OwnedCookingRecipeType::Blasting(_) => blast_furnace,
                        crate::codec::recipe::OwnedCookingRecipeType::Smoking(_) => smoker,
                        crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(_) => {
                            campfire
                        }
                    };

                    let group_id = assigned.map_or_else(
                        || resolve_group_id_owned(&mut group_ids, &mut next_group_id, group),
                        |ids| ids.group,
                    );
                    let flags = entry_flags(self.replace, true, highlight);
                    write_dynamic_cooking_entry(
                        &mut write,
                        id,
                        version,
                        group_id,
                        flags,
                        station,
                        owned_cooking,
                        book_category,
                    )?;
                }
                DynamicRecipe::Brewing(_)
                | DynamicRecipe::Stonecutting(_)
                | DynamicRecipe::SmithingTransform(_)
                | DynamicRecipe::SmithingTrim(_)
                | DynamicRecipe::SpecialCrafting(_) => {
                    // Non-crafting/cooking recipes are not displayed in the recipe book
                    continue;
                }
            }
            display_id += 1;
        }

        // replace flag
        write.write_bool(self.replace)?;
        Ok(())
    }
}

fn resolve_group_id_owned<'a>(
    group_ids: &mut HashMap<Cow<'a, str>, i32>,
    next_group_id: &mut i32,
    group: Option<Cow<'a, str>>,
) -> Option<i32> {
    let key = group?;
    Some(*group_ids.entry(key).or_insert_with(|| {
        let id = *next_group_id;
        *next_group_id += 1;
        id
    }))
}

fn write_dynamic_ingredient_slot_display(
    write: &mut impl Write,
    ingredient: &crate::codec::recipe::OwnedRecipeIngredient,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        crate::codec::recipe::OwnedRecipeIngredient::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            if let Some(item) = Item::from_registry_key(key) {
                write_item_slot_display(write, item, version)?;
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                if items.len() == 1 {
                    write_item_slot_display(write, items[0], version)?;
                } else {
                    write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                    write.write_var_int(&VarInt(items.len() as i32))?;
                    for item in &items {
                        write_item_slot_display(write, item, version)?;
                    }
                }
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::OneOf(ids) => {
            let items: Vec<&Item> = ids
                .iter()
                .filter_map(|id| {
                    let key = id.strip_prefix("minecraft:").unwrap_or(id);
                    Item::from_registry_key(key)
                })
                .collect();

            if items.is_empty() {
                write_empty_slot_display(write, version)?;
            } else if items.len() == 1 {
                write_item_slot_display(write, items[0], version)?;
            } else {
                write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                write.write_var_int(&VarInt(items.len() as i32))?;
                for item in &items {
                    write_item_slot_display(write, item, version)?;
                }
            }
        }
    }
    Ok(())
}

fn write_dynamic_ingredient_holderset(
    write: &mut impl Write,
    ingredient: &crate::codec::recipe::OwnedRecipeIngredient,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        crate::codec::recipe::OwnedRecipeIngredient::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            write.write_var_int(&VarInt(2))?;
            if let Some(item) = Item::from_registry_key(key) {
                write.write_var_int(&VarInt(i32::from(item.java_id(version))))?;
            } else {
                write.write_var_int(&VarInt(0))?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                write.write_var_int(&VarInt(items.len() as i32 + 1))?;
                for item in &items {
                    write.write_var_int(&VarInt(i32::from(item.java_id(version))))?;
                }
            } else {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                let full_tag = if tag.contains(':') {
                    tag.to_string()
                } else {
                    format!("minecraft:{tag}")
                };
                write.write_var_int(&VarInt(0))?;
                write.write_string(&full_tag)?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::OneOf(ids) => {
            let items: Vec<i32> = ids
                .iter()
                .filter_map(|id| {
                    let key = id.strip_prefix("minecraft:").unwrap_or(id);
                    Item::from_registry_key(key).map(|item| i32::from(item.java_id(version)))
                })
                .collect();
            if items.is_empty() {
                write.write_var_int(&VarInt(2))?;
                write.write_var_int(&VarInt(0))?;
            } else {
                write.write_var_int(&VarInt(items.len() as i32 + 1))?;
                for id in &items {
                    write.write_var_int(&VarInt(*id))?;
                }
            }
        }
    }
    Ok(())
}

fn write_dynamic_result_slot_display(
    write: &mut impl Write,
    result: &crate::codec::recipe::OwnedRecipeResult,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let Some(stack) = result.to_item_stack() else {
        return write_empty_slot_display(write, version);
    };
    write_stack_slot_display(write, stack, version)
}

fn write_dynamic_crafting_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    crafting_table: &Item,
    recipe: &crate::codec::recipe::OwnedCraftingRecipe,
) -> Result<(), WritingError> {
    match recipe {
        crate::codec::recipe::OwnedCraftingRecipe::Shaped {
            category,
            pattern,
            key,
            result,
            ..
        } => {
            let height = pattern.len() as i32;
            let width = pattern.first().map_or(0, |row| row.chars().count()) as i32;

            write.write_var_int(&VarInt(display_id))?;
            write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPED))?;
            write.write_var_int(&VarInt(width))?;
            write.write_var_int(&VarInt(height))?;
            write.write_var_int(&VarInt(width * height))?;
            for row in pattern {
                for ch in row.chars() {
                    if ch == ' ' {
                        write_empty_slot_display(write, version)?;
                    } else if let Some((_, ingredient)) = key.iter().find(|(k, _)| *k == ch) {
                        write_dynamic_ingredient_slot_display(write, ingredient, version)?;
                    } else {
                        write_empty_slot_display(write, version)?;
                    }
                }
            }
            write_dynamic_result_slot_display(write, result, version)?;
            write_item_slot_display(write, crafting_table, version)?;
            write_optional_var_int(write, group_id)?;
            write.write_var_int(&VarInt(crafting_category(category)))?;

            let mut slots: Vec<&crate::codec::recipe::OwnedRecipeIngredient> = Vec::new();
            for row in pattern {
                for ch in row.chars() {
                    if ch != ' '
                        && let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch)
                    {
                        slots.push(ing);
                    }
                }
            }
            write.write_bool(true)?; // present
            write.write_var_int(&VarInt(slots.len() as i32))?;
            for ing in slots {
                write_dynamic_ingredient_holderset(write, ing, version)?;
            }
            write.write_u8(flags)?;
        }
        crate::codec::recipe::OwnedCraftingRecipe::Shapeless {
            category,
            ingredients,
            result,
            ..
        } => {
            write.write_var_int(&VarInt(display_id))?;
            write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
            write.write_var_int(&VarInt(ingredients.len() as i32))?;
            for ing in ingredients {
                write_dynamic_ingredient_slot_display(write, ing, version)?;
            }
            write_dynamic_result_slot_display(write, result, version)?;
            write_item_slot_display(write, crafting_table, version)?;
            write_optional_var_int(write, group_id)?;
            write.write_var_int(&VarInt(crafting_category(category)))?;

            write.write_bool(true)?;
            write.write_var_int(&VarInt(ingredients.len() as i32))?;
            for ing in ingredients {
                write_dynamic_ingredient_holderset(write, ing, version)?;
            }
            write.write_u8(flags)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_dynamic_cooking_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    station: &Item,
    cooking: &crate::codec::recipe::OwnedCookingRecipe,
    book_category: i32,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(display_id))?;
    write.write_var_int(&VarInt(RECIPE_DISPLAY_FURNACE))?;
    write_dynamic_ingredient_slot_display(write, &cooking.ingredient, version)?;
    write_any_fuel_slot_display(write, version)?;
    write_dynamic_result_slot_display(write, &cooking.result, version)?;
    write_item_slot_display(write, station, version)?;
    write.write_var_int(&VarInt(cooking.cooking_time))?;
    write.write_f32_be(cooking.experience)?;
    write_optional_var_int(write, group_id)?;
    write.write_var_int(&VarInt(book_category))?;
    write.write_bool(true)?;
    write.write_var_int(&VarInt(1))?;
    write_dynamic_ingredient_holderset(write, &cooking.ingredient, version)?;
    write.write_u8(flags)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_book_output_encodes_the_plugins_stack_template() -> Result<(), WritingError> {
        use crate::codec::recipe::OwnedRecipeResult;

        let mut stack = ItemStack::new(2, &Item::DIAMOND);
        stack.set_custom_name("Festival token".to_owned());
        stack.set_custom_data("festival", "round", sculith_nbt::tag::NbtTag::Int(7));
        let result = OwnedRecipeResult::from(&stack);
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let mut actual = Vec::new();
            write_dynamic_result_slot_display(&mut actual, &result, version)?;
            let mut expected = Vec::new();
            expected.write_var_int(&VarInt(SLOT_DISPLAY_ITEM_STACK as i32))?;
            ItemStackTemplateSerializer::from(stack.clone())
                .write_with_version(&mut expected, &version)?;
            assert_eq!(actual, expected);
            assert!(
                actual
                    .windows(b"Festival token".len())
                    .any(|b| b == b"Festival token")
            );
        }
        Ok(())
    }

    #[test]
    fn air_result_writes_the_empty_slot_display() {
        let result = RecipeResultStruct {
            id: "minecraft:air",
            count: 1,
            components: &[],
        };
        for version in [JavaMinecraftVersion::V_1_21_2, JavaMinecraftVersion::V_26_3] {
            let mut bytes = Vec::new();
            write_result_slot_display(&mut bytes, &result, version).unwrap();
            assert_eq!(bytes, [SLOT_DISPLAY_EMPTY as u8]);
        }
    }

    #[test]
    fn a_dynamic_shape_counts_symbols_and_skips_uneven_rows() -> Result<(), WritingError> {
        use crate::codec::recipe::{OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult};
        let recipe = |pattern| {
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Shaped {
                recipe_id: None,
                category: RecipeCategoryTypes::Misc,
                group: None,
                show_notification: true,
                key: vec![(
                    '별',
                    OwnedRecipeIngredient::Simple("minecraft:nether_star".into()),
                )],
                pattern,
                result: OwnedRecipeResult::from(&ItemStack::new(2, &Item::DIAMOND)),
            })
        };
        let recipes = [
            recipe(vec!["별".into(), "별별".into()]),
            recipe(vec!["별".into()]),
        ];
        let ids = [2000, 2001].map(|id| RecipeDisplayIds {
            display: VarInt(id),
            group: None,
        });
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let mut data = Vec::new();
            CRecipeBookAdd::new(false, &recipes)
                .with_display_ids(|_| true, &ids, false)
                .write_packet_data(&mut data, &version)?;
            let mut packet = data.as_slice();
            // Count, retained display ID, shaped, width, height, ingredient count, slot kind.
            for n in [
                1,
                2001,
                RECIPE_DISPLAY_SHAPED,
                1,
                1,
                1,
                SLOT_DISPLAY_ITEM as i32,
            ] {
                assert_eq!(VarInt::decode(&mut packet).ok(), Some(VarInt(n)));
            }
        }
        Ok(())
    }

    #[test]
    fn a_partial_unlock_uses_the_id_from_the_active_book() -> Result<(), WritingError> {
        use crate::codec::recipe::{OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult};
        let recipes = [DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: Some("festival:token".into()),
            category: RecipeCategoryTypes::Misc,
            group: Some("festival".into()),
            ingredients: vec![OwnedRecipeIngredient::Simple(
                "minecraft:nether_star".into(),
            )],
            result: OwnedRecipeResult::from(&ItemStack::new(2, &Item::DIAMOND)),
        })];
        let first = CRecipeBookAdd::first_dynamic_id();
        let ids = [RecipeDisplayIds {
            display: VarInt(first + 35),
            group: Some(first + 7),
        }];
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let mut data = Vec::new();
            CRecipeBookAdd::new(false, &recipes)
                .with_display_ids(|_| true, &ids, false)
                .write_packet_data(&mut data, &version)?;
            let mut packet = data.as_slice();
            assert_eq!(VarInt::decode(&mut packet).ok(), Some(VarInt(1)));
            assert_eq!(VarInt::decode(&mut packet).ok(), Some(ids[0].display));
            // Shapeless, single ingredient, output template, station, OptionalVarInt group.
            for value in [
                RECIPE_DISPLAY_SHAPELESS,
                1,
                SLOT_DISPLAY_ITEM as i32,
                i32::from(Item::NETHER_STAR.java_id(version)),
                SLOT_DISPLAY_ITEM_STACK as i32,
                i32::from(Item::DIAMOND.java_id(version)),
                2,
                0,
                0,
                SLOT_DISPLAY_ITEM as i32,
                i32::from(Item::CRAFTING_TABLE.java_id(version)),
                first + 8,
            ] {
                assert_eq!(VarInt::decode(&mut packet).ok(), Some(VarInt(value)));
            }
            assert_eq!(data.last(), Some(&0));
            assert!(
                CRecipeBookAdd::new(false, &recipes)
                    .with_display_ids(|_| true, &[], false)
                    .write_packet_data(&mut Vec::new(), &version)
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn selected_builtins_keep_full_wire_rows_with_a_dynamic_grant() -> Result<(), WritingError> {
        use crate::codec::recipe::{OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult};
        let rows = [DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
            recipe_id: Some("festival:token".into()),
            category: RecipeCategoryTypes::Misc,
            group: None,
            ingredients: vec![OwnedRecipeIngredient::Simple(
                "minecraft:nether_star".into(),
            )],
            result: OwnedRecipeResult::from(&ItemStack::new(2, &Item::DIAMOND)),
        })];
        let ids = [RecipeDisplayIds {
            display: VarInt(CRecipeBookAdd::first_dynamic_id() + 7),
            group: None,
        }];
        for version in [
            JavaMinecraftVersion::V_26_3,
            JavaMinecraftVersion::V_26_4,
            JavaMinecraftVersion::V_26_4_1,
        ] {
            let visible: Vec<_> = CRecipeBookAdd::builtin_recipes(version, |_| true).collect();
            let find = |name: &str| {
                visible
                    .iter()
                    .find_map(|&(id, key)| (key == name).then_some(id))
                    .ok_or_else(|| WritingError::Message(format!("Missing recipe {name}")))
            };
            let craft = find("minecraft:birch_planks")?;
            let cook = find("minecraft:baked_potato")?;
            assert_eq!(cook.0 as usize, CRecipeBookAdd::crafting_display_count());
            assert!(craft.0 < cook.0);

            let mut full = Vec::new();
            CRecipeBookAdd::new(false, &rows)
                .with_display_ids(|_| true, &ids, true)
                .write_packet_data(&mut full, &version)?;
            let mut header = full.as_slice();
            assert_eq!(
                VarInt::decode(&mut header).ok(),
                Some(VarInt(visible.len() as i32 + 1))
            );
            let all: Vec<_> = visible.iter().map(|&(id, _)| id).collect();
            let mut all_bytes = Vec::new();
            CRecipeBookAdd::new(false, &rows)
                .with_selected_ids(|_| true, &ids, &all)
                .write_packet_data(&mut all_bytes, &version)?;
            assert!(all_bytes == full);

            // A single-row grant must include the exact group and flags from
            // the unfiltered packet, including for a non-first crafting group.
            let mut expected = vec![3];
            for (id, kind) in [
                (craft, RECIPE_DISPLAY_SHAPELESS),
                (cook, RECIPE_DISPLAY_FURNACE),
            ] {
                let mut one = Vec::new();
                CRecipeBookAdd::new(false, &[])
                    .with_selected_ids(|_| true, &[], &[id])
                    .write_packet_data(&mut one, &version)?;
                assert_eq!(one[0], 1);
                let entry = &one[1..one.len() - 1];
                let mut cursor = entry;
                assert_eq!(VarInt::decode(&mut cursor).ok(), Some(id));
                assert_eq!(VarInt::decode(&mut cursor).ok(), Some(VarInt(kind)));
                assert!(full.windows(entry.len()).any(|window| window == entry));
                expected.extend_from_slice(entry);
            }
            let mut dynamic = Vec::new();
            CRecipeBookAdd::new(false, &rows)
                .with_display_ids(|_| true, &ids, false)
                .write_packet_data(&mut dynamic, &version)?;
            expected.extend_from_slice(&dynamic[1..]);
            let mut actual = Vec::new();
            CRecipeBookAdd::new(false, &rows)
                .with_selected_ids(|_| true, &ids, &[craft, cook])
                .write_packet_data(&mut actual, &version)?;
            assert_eq!(actual, expected);
        }
        Ok(())
    }

    #[test]
    fn invalid_selections_do_not_write_a_count() {
        let hidden = VarInt(CRecipeBookAdd::crafting_display_count() as i32 - 1);
        let invalid: &[&[VarInt]] = &[
            &[VarInt(-1)],
            &[VarInt(1), VarInt(1)],
            &[VarInt(2), VarInt(0)],
            &[VarInt(CRecipeBookAdd::first_dynamic_id())],
            &[hidden],
        ];
        for &ids in invalid {
            let mut bytes = Vec::new();
            assert!(
                CRecipeBookAdd::new(false, &[])
                    .with_selected_ids(|_| true, &[], ids)
                    .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)
                    .is_err()
            );
            assert!(bytes.is_empty());
        }
        assert!(
            CRecipeBookAdd::new(false, &[])
                .with_selected_ids(|_| false, &[], &[hidden])
                .write_packet_data(Vec::new(), &JavaMinecraftVersion::V_26_4_1)
                .is_err()
        );
    }

    #[test]
    fn winter_book_requires_the_current_client_and_both_items() -> Result<(), WritingError> {
        fn count(
            version: JavaMinecraftVersion,
            enabled: impl Fn(&Item) -> bool,
        ) -> Result<usize, WritingError> {
            let ids: Vec<_> = CRecipeBookAdd::builtin_display_ids(version, &enabled).collect();
            let packet = CRecipeBookAdd::new(true, &[]).with_items(enabled);
            let mut bytes = Vec::new();
            packet.write_packet_data(&mut bytes, &version)?;
            let value = VarInt::decode(&mut bytes.as_slice())
                .map_err(|_| WritingError::Message("invalid recipe count".into()))?;
            assert_eq!(ids.len() as i32, value.0);
            assert_eq!(
                ids.last(),
                Some(&VarInt(CRecipeBookAdd::first_dynamic_id() - 1))
            );
            Ok(ids.len())
        }
        use JavaMinecraftVersion::{V_26_3, V_26_4};
        let base = count(V_26_3, |_| true)?;
        assert_eq!(count(V_26_4, |_| false)?, base);
        assert_eq!(count(V_26_4, |item| item == &Item::CALCITE_SLAB)?, base);
        assert_eq!(
            count(V_26_4, |item| item == &Item::CALCITE
                || item == &Item::CALCITE_SLAB)?,
            base + 1
        );
        assert_eq!(count(V_26_4, |_| true)?, base + 21);
        Ok(())
    }

    #[test]
    fn vanilla_recipes_serialize_for_every_recipe_book_version() {
        let packet = CRecipeBookAdd::new(true, &[]);
        for version in [JavaMinecraftVersion::V_1_21_2, JavaMinecraftVersion::V_26_3] {
            packet.write_packet_data(Vec::new(), &version).unwrap();
        }
    }
}

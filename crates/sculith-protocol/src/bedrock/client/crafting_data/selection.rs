//! Filter the bundled Bedrock tables without assigning new recipe IDs.
//! Copy the original rows after decoding so their UUIDs, output tag bytes,
//! unlock conditions and palette-specific block states are unchanged.
use super::{
    BedrockMaterialReducer, BedrockMultiRecipe, BedrockPotionContainerChange, BedrockPotionRecipe,
    BedrockRecipe, BedrockShapedRecipe, BedrockShapelessRecipe, BedrockSmithingTransformRecipe,
    BedrockSmithingTrimRecipe, PacketRead, PacketWrite, VarUInt, ingredients::Ingredients,
    write_shaped_recipes,
};
use sculith_data::{
    bedrock_recipe::{SHAPED_COUNT, SHAPELESS_COUNT, SHAPELESS_RECIPES, TAIL_SECTIONS},
    item::{Item, JavaToBedrockItemMapping},
};
use std::{
    collections::HashSet,
    io::{self, Error, ErrorKind, Write},
    sync::OnceLock,
};

#[derive(Default)]
pub(super) struct Section {
    count: u32,
    bytes: Vec<u8>,
}

impl Section {
    fn read<T: PacketRead>(input: &mut &[u8], keep: impl FnMut(&T) -> bool) -> io::Result<Self> {
        let count = VarUInt::read(input)?.0;
        Self::known(input, count, keep)
    }

    fn known<T: PacketRead>(
        input: &mut &[u8],
        count: u32,
        mut keep: impl FnMut(&T) -> bool,
    ) -> io::Result<Self> {
        let mut kept = Self::default();
        for _ in 0..count {
            let before = *input;
            let entry = T::read(input)?;
            if keep(&entry) {
                kept.bytes
                    .extend_from_slice(&before[..before.len() - input.len()]);
                kept.count += 1;
            }
        }
        Ok(kept)
    }

    pub(super) fn write<W: Write>(&self, writer: &mut W, additional: usize) -> io::Result<()> {
        let size = u32::try_from(additional)
            .ok()
            .and_then(|n| self.count.checked_add(n))
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "too many Bedrock recipes"))?;
        VarUInt(size).write(writer)?;
        writer.write_all(&self.bytes)
    }
}

fn exhaust(input: &[u8]) -> io::Result<()> {
    if input.is_empty() {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::InvalidData,
            "trailing static Bedrock recipe data",
        ))
    }
}

#[derive(Default)]
pub struct RecipeSelection {
    rules: Ingredients,
    all_items: bool,
    pub(super) shaped: Section,
    pub(super) shapeless: Section,
    other: [Section; 6],
    potions: Section,
    containers: Section,
    materials: Section,
    stonecutters: HashSet<u32>,
}

impl super::CCraftingData {
    /// Filter only the table recipes already present in this packet. Returns
    /// (kept, removed) distinct recipe names, including named variant groups.
    /// Build a fresh packet before restoring any previously removed recipes.
    pub fn filter_table(
        &mut self,
        mut visible: impl FnMut(&str) -> bool,
    ) -> io::Result<(usize, usize)> {
        let mut names = std::collections::HashMap::new();
        let mut keep = |block: &str, id: &str| {
            block != "crafting_table"
                || names.get(id).copied().unwrap_or_else(|| {
                    let allow = visible(id);
                    names.insert(id.to_owned(), allow);
                    allow
                })
        };
        if self.clean_recipes {
            let selected =
                RecipeSelection::for_table(self.selection.as_deref(), self.legacy, &mut keep)?;
            self.selection = Some(std::sync::Arc::new(selected));
        }
        self.recipes.retain(|row| match row {
            BedrockRecipe::Shaped(r) => keep(&r.block, &r.recipe_id),
            BedrockRecipe::Shapeless(r) => keep(&r.block, &r.recipe_id),
        });
        let kept = names.values().filter(|&&value| value).count();
        Ok((kept, names.len() - kept))
    }
}

impl RecipeSelection {
    /// None keeps the complete registry in its original wire format.
    pub fn for_items(legacy: bool, enabled: impl Fn(&Item) -> bool) -> io::Result<Option<Self>> {
        let Some(rules) = Ingredients::restricted(enabled) else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        write_shaped_recipes(&mut bytes, legacy)?;
        let mut source = bytes.as_slice();
        let shape = |r: &BedrockShapedRecipe| rules.recipe(&r.input, &r.output);
        let no_shape = |r: &BedrockShapelessRecipe| rules.recipe(&r.input, &r.output);
        let shaped = Section::known(&mut source, SHAPED_COUNT, shape)?;
        exhaust(source)?;
        let mut source = &SHAPELESS_RECIPES[..];
        let mut stonecutters = HashSet::new();
        let shapeless = Section::known(
            &mut source,
            SHAPELESS_COUNT,
            |r: &BedrockShapelessRecipe| {
                let keep = no_shape(r);
                if keep && r.block == "stonecutter" {
                    stonecutters.insert(r.recipe_network_id.0);
                }
                keep
            },
        )?;
        exhaust(source)?;
        let mut tail = &TAIL_SECTIONS[..];
        let other = [
            // Multi entries carry only a UUID and ID. They have no catalogue
            // result, and the server still checks the actual crafted stack.
            Section::read(&mut tail, |_: &BedrockMultiRecipe| true)?,
            Section::read(&mut tail, no_shape)?,
            Section::read(&mut tail, no_shape)?,
            Section::read(&mut tail, shape)?,
            Section::read(&mut tail, |r: &BedrockSmithingTransformRecipe| {
                rules.input(&r.template)
                    && rules.input(&r.base)
                    && rules.input(&r.addition)
                    && rules.output(&r.result)
            })?,
            Section::read(&mut tail, |r: &BedrockSmithingTrimRecipe| {
                rules.input(&r.template) && rules.input(&r.base) && rules.input(&r.addition)
            })?,
        ];
        let potions = Section::read(&mut tail, |r: &BedrockPotionRecipe| rules.potion(r))?;
        let containers = Section::read(&mut tail, |r: &BedrockPotionContainerChange| {
            rules.change(r)
        })?;
        let materials = Section::read(&mut tail, |_: &BedrockMaterialReducer| false)?;
        exhaust(tail)?;
        Ok(Some(Self {
            rules,
            all_items: false,
            shaped,
            shapeless,
            other,
            potions,
            containers,
            materials,
            stonecutters,
        }))
    }

    /// Reuse the profile's exact wire rows. A complete profile has no
    /// selection, so read its bundled tables with the viewer's block palette.
    fn for_table(
        active: Option<&Self>,
        legacy: bool,
        keep: &mut impl FnMut(&str, &str) -> bool,
    ) -> io::Result<Self> {
        let mut bytes = Vec::new();
        let (mut shapes, n_shapes, mut flat, n_flat, mut tail) = if let Some(profile) = active {
            profile.write_tail(&mut bytes, &[])?;
            (
                profile.shaped.bytes.as_slice(),
                profile.shaped.count,
                profile.shapeless.bytes.as_slice(),
                profile.shapeless.count,
                bytes.as_slice(),
            )
        } else {
            write_shaped_recipes(&mut bytes, legacy)?;
            (
                bytes.as_slice(),
                SHAPED_COUNT,
                &SHAPELESS_RECIPES[..],
                SHAPELESS_COUNT,
                &TAIL_SECTIONS[..],
            )
        };
        let shaped = Section::known(&mut shapes, n_shapes, |r: &BedrockShapedRecipe| {
            keep(&r.block, &r.recipe_id)
        })?;
        exhaust(shapes)?;
        let mut stonecutters = HashSet::new();
        let shapeless = Section::known(&mut flat, n_flat, |r: &BedrockShapelessRecipe| {
            if r.block == "stonecutter" {
                stonecutters.insert(r.recipe_network_id.0);
            }
            keep(&r.block, &r.recipe_id)
        })?;
        exhaust(flat)?;
        // The user-data shapeless section also contains crafting-table
        // recipes. Leave non-table sections and their original row bytes alone.
        let other = [
            Section::read(&mut tail, |_: &BedrockMultiRecipe| true)?,
            Section::read(&mut tail, |r: &BedrockShapelessRecipe| {
                keep(&r.block, &r.recipe_id)
            })?,
            Section::read(&mut tail, |_: &BedrockShapelessRecipe| true)?,
            Section::read(&mut tail, |_: &BedrockShapedRecipe| true)?,
            Section::read(&mut tail, |_: &BedrockSmithingTransformRecipe| true)?,
            Section::read(&mut tail, |_: &BedrockSmithingTrimRecipe| true)?,
        ];
        let potions = Section::read(&mut tail, |_: &BedrockPotionRecipe| true)?;
        let containers = Section::read(&mut tail, |_: &BedrockPotionContainerChange| true)?;
        let materials = Section::read(&mut tail, |_: &BedrockMaterialReducer| true)?;
        exhaust(tail)?;
        Ok(Self {
            rules: active.map_or_else(Ingredients::default, |p| p.rules.clone()),
            all_items: active.is_none_or(|p| p.all_items),
            shaped,
            shapeless,
            other,
            potions,
            containers,
            materials,
            stonecutters,
        })
    }

    #[must_use]
    pub fn allows(&self, recipe: &BedrockRecipe) -> bool {
        self.all_items || self.rules.extra(recipe)
    }

    #[must_use]
    pub fn allows_stonecutter(&self, id: u32) -> bool {
        self.stonecutters.contains(&id)
    }

    pub(super) fn write_tail<W: Write>(
        &self,
        writer: &mut W,
        mixes: &[BedrockPotionRecipe],
    ) -> io::Result<()> {
        for section in &self.other {
            section.write(writer, 0)?;
        }
        self.potions.write(writer, mixes.len())?;
        for extra in mixes {
            extra.write(writer)?;
        }
        self.containers.write(writer, 0)?;
        self.materials.write(writer, 0)
    }
}

// The ID does not encode the result. Resolve it from the same table the
// client received instead of trusting the predicted output or an offset.
struct SmithingIds {
    upgrades: Vec<(u32, u16)>,
    trims: Vec<u32>,
}

impl SmithingIds {
    fn load() -> io::Result<Self> {
        let mut tail = &TAIL_SECTIONS[..];
        Section::read(&mut tail, |_: &BedrockMultiRecipe| false)?;
        Section::read(&mut tail, |_: &BedrockShapelessRecipe| false)?;
        Section::read(&mut tail, |_: &BedrockShapelessRecipe| false)?;
        Section::read(&mut tail, |_: &BedrockShapedRecipe| false)?;
        let mut upgrades = Vec::new();
        Section::read(&mut tail, |r: &BedrockSmithingTransformRecipe| {
            if let Ok(id) = i16::try_from(r.result.id.0)
                && let Some(map) = JavaToBedrockItemMapping::from_bedrock(id, r.result.aux_value.0)
            {
                upgrades.push((r.recipe_network_id.0, map.java_item.id));
            }
            false
        })?;
        let mut trims = Vec::new();
        Section::read(&mut tail, |r: &BedrockSmithingTrimRecipe| {
            trims.push(r.recipe_network_id.0);
            false
        })?;
        Ok(Self { upgrades, trims })
    }
}

#[must_use]
pub fn smithing_recipe_matches(recipe_id: u32, output: &Item, trim: bool) -> bool {
    static IDS: OnceLock<io::Result<SmithingIds>> = OnceLock::new();
    IDS.get_or_init(SmithingIds::load)
        .as_ref()
        .is_ok_and(|ids| {
            if trim {
                ids.trims.contains(&recipe_id)
            } else {
                ids.upgrades.contains(&(recipe_id, output.id))
            }
        })
}

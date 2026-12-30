use super::{
    BedrockPotionContainerChange, BedrockPotionRecipe, BedrockRecipe, ItemDescriptorCount,
    NetworkItemDescriptor, RecipeItemDescriptor,
};
use sculith_data::{
    item::{Item, JavaToBedrockItemMapping},
    tag::{RegistryKey, get_tag_ids},
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Default)]
pub(super) struct Ingredients {
    java: HashSet<u16>,
    names: HashMap<&'static str, Vec<u32>>,
    trims: bool,
}

impl Ingredients {
    /// Build this once per server profile. In particular a complete pack keeps
    /// the stock wire tables, including entries with no Java equivalent.
    pub(super) fn restricted(enabled: impl Fn(&Item) -> bool) -> Option<Self> {
        let mut complete = true;
        let mut active = Self {
            java: HashSet::new(),
            names: HashMap::new(),
            trims: false,
        };
        for item in (0..=u16::MAX).filter_map(Item::from_id) {
            if !enabled(item) {
                complete = false;
                continue;
            }
            active.java.insert(item.id);
            active.trims |= item.registry_key.ends_with("_armor_trim_smithing_template");
            if let Some(pair) = JavaToBedrockItemMapping::from_java_item_id(item.id) {
                active
                    .names
                    .entry(pair.bedrock_item.registry_key)
                    .or_default()
                    .push(pair.bedrock_data);
            }
        }
        (!complete).then_some(active)
    }

    fn tag(&self, name: &str) -> bool {
        let key = match name {
            "minecraft:egg" => "minecraft:eggs",
            "minecraft:trimmable_armors" => "minecraft:trimmable_armor",
            "minecraft:mushrooms_for_stew" => "minecraft:mushrooms",
            "minecraft:trim_templates" => return self.trims,
            _ => name,
        };
        get_tag_ids(RegistryKey::Item, key)
            .is_some_and(|ids| ids.iter().any(|id| self.java.contains(id)))
    }

    pub(super) fn input(&self, item: &ItemDescriptorCount) -> bool {
        match &item.descriptor {
            RecipeItemDescriptor::Empty => true,
            RecipeItemDescriptor::Item {
                identifier,
                metadata_value,
            } => self.names.get(identifier.as_str()).is_some_and(|values| {
                matches!(*metadata_value, -1 | 32767)
                    || values.contains(&metadata_value.cast_unsigned())
            }),
            RecipeItemDescriptor::Tag(tag) => self.tag(tag),
            RecipeItemDescriptor::Molang(_) => false,
        }
    }

    fn network_item(&self, id: i32, aux: u32) -> bool {
        i16::try_from(id)
            .ok()
            .and_then(|key| JavaToBedrockItemMapping::from_bedrock(key, aux))
            .is_some_and(|pair| self.java.contains(&pair.java_item.id))
    }

    pub(super) fn output(&self, item: &NetworkItemDescriptor) -> bool {
        self.network_item(item.id.0, item.aux_value.0)
    }

    pub(super) fn recipe(
        &self,
        inputs: &[ItemDescriptorCount],
        outputs: &[NetworkItemDescriptor],
    ) -> bool {
        !outputs.is_empty()
            && outputs.iter().all(|out| self.output(out))
            && inputs.iter().all(|i| self.input(i))
    }

    pub(super) fn extra(&self, recipe: &BedrockRecipe) -> bool {
        match recipe {
            BedrockRecipe::Shaped(r) => self.recipe(&r.input, &r.output),
            BedrockRecipe::Shapeless(r) => self.recipe(&r.input, &r.output),
        }
    }

    pub(super) fn potion(&self, mix: &BedrockPotionRecipe) -> bool {
        self.network_item(
            mix.input_potion_id.0,
            mix.input_potion_metadata.0.cast_unsigned(),
        ) && self.network_item(
            mix.output_potion_id.0,
            mix.output_potion_metadata.0.cast_unsigned(),
        ) && self.network_item(
            mix.reagent_item_id.0,
            mix.reagent_item_metadata.0.cast_unsigned(),
        )
    }

    pub(super) fn change(&self, r: &BedrockPotionContainerChange) -> bool {
        [r.input_item_id.0, r.reagent_item_id.0, r.output_item_id.0]
            .into_iter()
            .all(|id| self.network_item(id, 0))
    }
}

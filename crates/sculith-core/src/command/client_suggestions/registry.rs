use std::sync::{Arc, LazyLock};

use sculith_command::argument_types::{
    block::BlockArgumentType,
    item::ItemStackArgumentType,
    registry_choices::{
        block_identifiers, block_predicate_identifiers, item_identifiers,
        item_predicate_identifiers,
    },
    resource::{ENTITY_TYPE_REGISTRY, ResourceArgument},
    team_color::TEAM_COLOR_NAMES,
};
use sculith_data::{
    Enchantment,
    attributes::Attributes,
    biome::Biome,
    data_component_impl::IDSetContent,
    dimension::Dimension,
    effect::StatusEffect,
    entity::EntityType,
    particle::Particle,
    placed_feature::PlacedFeature,
    poi_type::PoiType,
    slot_ranges::{SLOT_RANGE_ALL_NAMES, SLOT_RANGE_SINGLE_SLOT_NAMES},
    structures::StructureKeys,
    tag::{RegistryKey, get_latest_map},
};
use sculith_protocol::java::client::play::ArgumentType;
use sculith_util::GameMode;
use sculith_world::generation::structure::template::all_pool_names;

use crate::command::{
    CommandSource, argument_types::template::placeable_template_names, bedrock_aliases,
};

static ITEMS: LazyLock<Vec<String>> =
    LazyLock::new(|| with_aliases(item_identifiers(), RegistryKey::Item));
static BLOCKS: LazyLock<Vec<String>> =
    LazyLock::new(|| with_aliases(block_identifiers(), RegistryKey::Block));

fn with_aliases(canonical: &[String], registry: RegistryKey) -> Vec<String> {
    let mut choices = canonical.to_vec();
    for (name, _) in bedrock_aliases::entries(registry) {
        push_identifier(&mut choices, name, "");
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

static CANONICAL_ENTITIES: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        EntityType::ALL
            .iter()
            .filter(|entity| entity.summonable)
            .map(|entity| entity.resource_name),
    )
});
static ENTITIES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_aliases(&CANONICAL_ENTITIES, RegistryKey::EntityType));
static EFFECTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..=u16::from(u8::MAX))
            .filter_map(StatusEffect::from_id)
            .map(|effect| effect.minecraft_name),
    )
});
static ENCHANTMENTS: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(Enchantment::ALL.iter().map(|enchantment| enchantment.name)));
static PARTICLES: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..=u16::MAX)
            .filter_map(Particle::from_id)
            .map(|particle| particle.to_name()),
    )
});
static GAMEMODES: LazyLock<Vec<String>> = LazyLock::new(|| {
    GameMode::VALUES
        .iter()
        .map(|mode| mode.name().to_owned())
        .collect()
});
static DIMENSIONS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        [
            Dimension::OVERWORLD,
            Dimension::THE_NETHER,
            Dimension::THE_END,
        ]
        .iter()
        .map(|dimension| dimension.minecraft_name),
    )
});
static BIOMES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(Biome::ALL.iter().map(|biome| biome.registry_id)));
static BIOME_PREDICATES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_tags(BIOMES.to_vec(), RegistryKey::WorldgenBiome));
static STRUCTURES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(StructureKeys::all_names().iter().copied()));
static PLACED_FEATURES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(PlacedFeature::all_names().iter().copied()));
static TEMPLATE_POOLS: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(all_pool_names().iter().copied()));
static STRUCTURE_TEMPLATES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(placeable_template_names()));
static STRUCTURE_PREDICATES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_tags(STRUCTURES.to_vec(), RegistryKey::WorldgenStructure));
static ATTRIBUTES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(Attributes::ALL.iter().map(|attribute| attribute.name)));
static ANCHORS: LazyLock<Vec<String>> =
    LazyLock::new(|| ["eyes", "feet"].into_iter().map(str::to_owned).collect());
static SWIZZLES: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "x", "xy", "xyz", "xz", "xzy", "y", "yx", "yxz", "yz", "yzx", "z", "zx", "zxy", "zy", "zyx",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
});
static NAMED_COLORS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut names = TEAM_COLOR_NAMES;
    names.sort_unstable();
    names.into_iter().map(str::to_owned).collect()
});
static ITEM_SLOTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    SLOT_RANGE_SINGLE_SLOT_NAMES
        .into_iter()
        .map(str::to_owned)
        .collect()
});
static ITEM_SLOT_RANGES: LazyLock<Vec<String>> = LazyLock::new(|| {
    SLOT_RANGE_ALL_NAMES
        .into_iter()
        .map(str::to_owned)
        .collect()
});
static POINTS_OF_INTEREST: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(PoiType::ALL.iter().map(|poi| poi.name())));
static POINT_OF_INTEREST_PREDICATES: LazyLock<Vec<String>> = LazyLock::new(|| {
    with_tags(
        POINTS_OF_INTEREST.to_vec(),
        RegistryKey::PointOfInterestType,
    )
});

pub(super) fn dimensions(source: &CommandSource) -> Vec<String> {
    let mut choices = DIMENSIONS.to_vec();
    let (Some(source_world), Some(server)) = (&source.world, &source.server) else {
        return choices;
    };
    let worlds = server.worlds.load();
    choices.extend(
        worlds
            .iter()
            .filter(|world| {
                Arc::ptr_eq(&world.level_info, &source_world.level_info) && world.is_open()
            })
            .map(|world| world.dimension.minecraft_name.to_owned()),
    );
    choices.sort_unstable();
    choices.dedup();
    choices
}

pub(super) fn structure_templates() -> &'static [String] {
    STRUCTURE_TEMPLATES.as_slice()
}

pub(super) fn named_colors() -> (&'static str, &'static [String]) {
    ("SculithNamedColors", NAMED_COLORS.as_slice())
}

// A plugin can advertise a stock client grammar with its own server parser.
// Keep those choices separate so enum interning cannot leak the extra names.
pub(super) fn custom_choices(
    argument: &ArgumentType,
    parser: &dyn std::any::Any,
) -> Option<(&'static str, &'static [String])> {
    match argument {
        ArgumentType::ItemStack if !parser.is::<ItemStackArgumentType>() => {
            Some(("SculithCanonicalItem", item_identifiers()))
        }
        ArgumentType::BlockState if !parser.is::<BlockArgumentType>() => {
            Some(("SculithCanonicalBlock", block_identifiers()))
        }
        ArgumentType::Resource { identifier } | ArgumentType::ResourceKey { identifier }
            if identifier == ENTITY_TYPE_REGISTRY
                && !parser
                    .downcast_ref::<ResourceArgument>()
                    .is_some_and(ResourceArgument::is_stock_entity_type) =>
        {
            Some(("SculithCanonicalEntityType", CANONICAL_ENTITIES.as_slice()))
        }
        _ => None,
    }
}

pub(super) fn choices(argument: &ArgumentType) -> Option<(&'static str, &'static [String])> {
    let (name, values) = match argument {
        ArgumentType::ItemStack => ("Item", ITEMS.as_slice()),
        ArgumentType::ItemPredicate => ("ItemPredicate", item_predicate_identifiers()),
        ArgumentType::BlockState => ("Block", BLOCKS.as_slice()),
        ArgumentType::BlockPredicate => ("BlockPredicate", block_predicate_identifiers()),
        ArgumentType::ItemSlot | ArgumentType::SlotSource => ("ItemSlot", ITEM_SLOTS.as_slice()),
        ArgumentType::ItemSlots => ("ItemSlotRange", ITEM_SLOT_RANGES.as_slice()),
        ArgumentType::Particle => ("Particle", PARTICLES.as_slice()),
        ArgumentType::Gamemode => ("GameMode", GAMEMODES.as_slice()),
        ArgumentType::Dimension => ("Dimension", DIMENSIONS.as_slice()),
        ArgumentType::EntityAnchor => ("EntityAnchor", ANCHORS.as_slice()),
        ArgumentType::Swizzle => ("SculithSwizzle", SWIZZLES.as_slice()),
        ArgumentType::Feature => ("PlacedFeature", PLACED_FEATURES.as_slice()),
        ArgumentType::Resource { identifier } | ArgumentType::ResourceKey { identifier } => {
            match (identifier.namespace(), identifier.path()) {
                ("minecraft", "entity_type") => ("EntityType", ENTITIES.as_slice()),
                ("minecraft", "mob_effect") => ("Effect", EFFECTS.as_slice()),
                ("minecraft", "enchantment") => ("Enchant", ENCHANTMENTS.as_slice()),
                ("minecraft", "worldgen/biome") => ("Biome", BIOMES.as_slice()),
                ("minecraft", "worldgen/structure") => ("Structure", STRUCTURES.as_slice()),
                ("minecraft", "worldgen/template_pool") => {
                    ("TemplatePool", TEMPLATE_POOLS.as_slice())
                }
                ("minecraft", "attribute") => ("Attribute", ATTRIBUTES.as_slice()),
                ("minecraft", "point_of_interest_type") => {
                    ("PointOfInterest", POINTS_OF_INTEREST.as_slice())
                }
                _ => return None,
            }
        }
        ArgumentType::ResourceOrTag { identifier }
        | ArgumentType::ResourceOrTagKey { identifier } => {
            match (identifier.namespace(), identifier.path()) {
                ("minecraft", "worldgen/biome") => ("BiomePredicate", BIOME_PREDICATES.as_slice()),
                ("minecraft", "worldgen/structure") => {
                    ("StructurePredicate", STRUCTURE_PREDICATES.as_slice())
                }
                ("minecraft", "point_of_interest_type") => (
                    "PointOfInterestPredicate",
                    POINT_OF_INTEREST_PREDICATES.as_slice(),
                ),
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((name, values))
}

fn identifiers(names: impl Iterator<Item = &'static str>) -> Vec<String> {
    let mut choices = Vec::new();
    for name in names {
        push_identifier(&mut choices, name, "");
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn with_tags(mut choices: Vec<String>, registry: RegistryKey) -> Vec<String> {
    for name in get_latest_map(registry).keys() {
        push_identifier(&mut choices, name, "#");
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn push_identifier(choices: &mut Vec<String>, name: &str, marker: &str) {
    if let Some(path) = name.strip_prefix("minecraft:") {
        choices.push(format!("{marker}{path}"));
    } else if !name.contains(':') {
        choices.push(format!("{marker}minecraft:{name}"));
    }
    choices.push(format!("{marker}{name}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_parsers_with_vanilla_client_types_keep_canonical_names() -> std::io::Result<()> {
        use sculith_command::argument_types::resource::ENTITY_TYPE_ARGUMENT;
        let custom = ResourceArgument(ENTITY_TYPE_REGISTRY, &|_| None);
        let entity = ArgumentType::Resource {
            identifier: ENTITY_TYPE_REGISTRY.clone(),
        };
        for (kind, alias, canonical) in [
            (&ArgumentType::BlockState, "web", "cobweb"),
            (&ArgumentType::ItemStack, "empty_map", "map"),
            (&entity, "ender_crystal", "end_crystal"),
        ] {
            let (name, stock) =
                choices(kind).ok_or_else(|| std::io::Error::other("missing stock choices"))?;
            let (other, names) = custom_choices(kind, &custom)
                .ok_or_else(|| std::io::Error::other("missing custom choices"))?;
            assert_ne!(name, other);
            assert!(stock.iter().any(|entry| entry == alias));
            assert!(names.iter().any(|entry| entry == canonical));
            assert!(!names.iter().any(|entry| entry == alias));
        }
        assert!(custom_choices(&entity, &ENTITY_TYPE_ARGUMENT.clone()).is_none());
        Ok(())
    }
}

use std::sync::{Arc, LazyLock};

use sculith_data::{
    BlockId, Enchantment,
    attributes::Attributes,
    biome::Biome,
    data_component_impl::IDSetContent,
    dimension::Dimension,
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    particle::Particle,
    structures::StructureKeys,
    tag::{RegistryKey, get_latest_map},
};
use sculith_protocol::java::client::play::ArgumentType;
use sculith_util::GameMode;

use crate::command::CommandSource;

static ITEMS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..=u16::MAX)
            .filter_map(Item::from_id)
            .map(|item| item.registry_key),
    )
});
static ITEM_PREDICATES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut names = ITEMS.to_vec();
    names.push("*".to_owned());
    with_tags(names, RegistryKey::Item)
});
static BLOCKS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..BlockId::COUNT)
            .filter_map(BlockId::new)
            .map(|id| id.to_block().name),
    )
});
static BLOCK_PREDICATES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_tags(BLOCKS.to_vec(), RegistryKey::Block));
static ENTITIES: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        EntityType::ALL
            .iter()
            .filter(|entity| entity.summonable)
            .map(|entity| entity.resource_name),
    )
});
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
static STRUCTURE_PREDICATES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_tags(STRUCTURES.to_vec(), RegistryKey::WorldgenStructure));
static ATTRIBUTES: LazyLock<Vec<String>> =
    LazyLock::new(|| identifiers(Attributes::ALL.iter().map(|attribute| attribute.name)));
static ANCHORS: LazyLock<Vec<String>> =
    LazyLock::new(|| ["eyes", "feet"].into_iter().map(str::to_owned).collect());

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

pub(super) fn choices(argument: &ArgumentType) -> Option<(&'static str, &'static [String])> {
    let (name, values) = match argument {
        ArgumentType::ItemStack => ("Item", &ITEMS),
        ArgumentType::ItemPredicate => ("ItemPredicate", &ITEM_PREDICATES),
        ArgumentType::BlockState => ("Block", &BLOCKS),
        ArgumentType::BlockPredicate => ("BlockPredicate", &BLOCK_PREDICATES),
        ArgumentType::Particle => ("Particle", &PARTICLES),
        ArgumentType::Gamemode => ("GameMode", &GAMEMODES),
        ArgumentType::Dimension => ("Dimension", &DIMENSIONS),
        ArgumentType::EntityAnchor => ("EntityAnchor", &ANCHORS),
        ArgumentType::Resource { identifier } | ArgumentType::ResourceKey { identifier } => {
            match (identifier.namespace(), identifier.path()) {
                ("minecraft", "entity_type") => ("EntityType", &ENTITIES),
                ("minecraft", "mob_effect") => ("Effect", &EFFECTS),
                ("minecraft", "enchantment") => ("Enchant", &ENCHANTMENTS),
                ("minecraft", "worldgen/biome") => ("Biome", &BIOMES),
                ("minecraft", "worldgen/structure") => ("Structure", &STRUCTURES),
                ("minecraft", "attribute") => ("Attribute", &ATTRIBUTES),
                _ => return None,
            }
        }
        ArgumentType::ResourceOrTag { identifier }
        | ArgumentType::ResourceOrTagKey { identifier } => {
            match (identifier.namespace(), identifier.path()) {
                ("minecraft", "worldgen/biome") => ("BiomePredicate", &BIOME_PREDICATES),
                ("minecraft", "worldgen/structure") => {
                    ("StructurePredicate", &STRUCTURE_PREDICATES)
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((name, values.as_slice()))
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

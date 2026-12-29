//! Winter biome additions relative to the 26.3 worldgen inputs. The local
//! palette is persisted in PUMP and is independent of either network registry.
pub(crate) mod features;

use super::{Biome, BiomeTree, ParameterRange, SpawnGroups, Spawner};

pub(crate) const ID: u8 = 67;
pub(crate) const NAME: &str = "ice_caves";

const ORES: &[&str] = &[
    "coal_upper",
    "coal_lower",
    "iron_upper",
    "iron_middle",
    "iron_small",
    "gold",
    "gold_lower",
    "redstone",
    "redstone_lower",
    "diamond",
    "diamond_medium",
    "diamond_large",
    "diamond_buried",
    "lapis",
    "lapis_buried",
    "copper",
    "gravel",
    "diorite_upper",
    "diorite_lower",
    "andesite_upper",
    "andesite_lower",
];

pub(crate) fn ores() -> impl Iterator<Item = (&'static str, String)> {
    ORES.iter()
        .map(|&name| (name, format!("ice_cave_ore_{name}")))
}

fn group(name: &str, weight: u32, min_count: i32, max_count: i32) -> Spawner {
    Spawner {
        r#type: format!("minecraft:{name}"),
        weight,
        min_count,
        max_count,
    }
}

fn entries(features: &[&str]) -> Vec<String> {
    features.iter().copied().map(String::from).collect()
}

pub(super) fn definition() -> Biome {
    let mut ores_step = entries(&["ore_tuff"]);
    ores_step.extend(ores().map(|(_, name)| name));
    ores_step.extend(entries(&["disk_sand", "disk_clay", "disk_gravel"]));
    Biome {
        id: ID,
        has_precipitation: true,
        temperature: 0.0,
        downfall: 0.0,
        temperature_modifier: None,
        carvers: entries(&["cave", "cave_extra_underground", "canyon"]),
        features: vec![
            vec![],
            entries(&["lake_lava_underground", "lake_lava_surface"]),
            entries(&["amethyst_geode", "large_icicle"]),
            entries(&["monster_room", "monster_room_deep"]),
            vec![],
            vec![],
            ores_step,
            entries(&[
                "snow_layers",
                "ice_crystals",
                "icicle_cluster",
                "ice_crevasse",
            ]),
            entries(&["spring_water", "spring_lava"]),
            vec![],
            entries(&["freeze_top_layer"]),
        ],
        creature_spawn_probability: None,
        spawners: SpawnGroups {
            ambient: vec![group("bat", 10, 8, 8)],
            monster: vec![
                group("creeper", 100, 4, 4),
                group("skeleton", 90, 4, 4),
                group("stray", 10, 4, 4),
                group("frostbite", 50, 4, 4),
                group("slime", 100, 4, 4),
                group("spider", 100, 4, 4),
                group("zombie", 50, 4, 4),
                group("enderman", 10, 1, 4),
                group("witch", 5, 1, 1),
                group("zombie_villager", 5, 1, 1),
            ],
            underground_water_creature: vec![group("glow_squid", 10, 2, 4)],
            ..SpawnGroups::default()
        },
        spawn_costs: Default::default(),
        attributes: Default::default(),
    }
}

// The lush interval starts at 0.7. Tightening two leaves does not
// invalidate the enclosing search bounds, which may be conservative.
fn update_humidity(tree: &mut BiomeTree) -> usize {
    match tree {
        BiomeTree::Leaf { parameters, biome }
            if matches!(
                biome.as_str(),
                "minecraft:dripstone_caves" | "minecraft:sulfur_caves"
            ) =>
        {
            assert_eq!(parameters[1].max, 10000, "unexpected humidity in {biome}");
            parameters[1].max = 7000;
            1
        }
        BiomeTree::Leaf { .. } => 0,
        BiomeTree::Branch { nodes, .. } => nodes.iter_mut().map(update_humidity).sum(),
    }
}

pub(super) fn update_overworld(tree: &mut BiomeTree) -> Result<(), &'static str> {
    assert_eq!(
        update_humidity(tree),
        2,
        "expected two humid cave intervals in 26.3"
    );
    let BiomeTree::Branch { nodes, .. } = tree else {
        return Err("overworld needs a branch root");
    };
    let mut children = std::mem::take(nodes).into_vec();
    children.push(BiomeTree::Leaf {
        biome: format!("minecraft:{NAME}"),
        parameters: [
            (-10000, -8000),
            (-10000, 7000),
            (-10500, -1900),
            (-10000, 10000),
            (2000, 9000),
            (5000, 11000),
            (0, 0),
        ]
        .map(|(min, max)| ParameterRange { min, max }),
    });
    *nodes = children.into_boxed_slice();
    Ok(())
}

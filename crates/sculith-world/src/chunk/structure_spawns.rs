use super::ChunkData;
use crate::generation::generator::StructureReference;
use rustc_hash::FxHashMap;
use sculith_data::Block;
use sculith_data::biome::Spawner;
use sculith_data::entity::MobCategory;
use sculith_data::structures::{BoundingBoxType, Structure, StructureKeys};
use sculith_util::math::{block_box::BlockBox, position::BlockPos};
use std::sync::LazyLock;

mod saved;
pub(crate) use saved::SavedStructures;

struct SpawnTable {
    category: usize,
    bounds: BoundingBoxType,
    spawners: Vec<Spawner>,
}

// The natural picker samples a uniform slice. Expand the small, generated
// integer weights once (28 entries in a fortress), never per spawn attempt.
static TABLES: LazyLock<FxHashMap<StructureKeys, Vec<SpawnTable>>> = LazyLock::new(|| {
    let mut tables = FxHashMap::default();
    for name in StructureKeys::all_names() {
        let Some(key) = StructureKeys::from_name(name) else {
            continue;
        };
        let mut rules = Vec::new();
        for rule in Structure::get(&key).spawn_overrides {
            let category = match rule.category {
                "monster" => MobCategory::MONSTER.id,
                "creature" => MobCategory::CREATURE.id,
                "ambient" => MobCategory::AMBIENT.id,
                "axolotls" => MobCategory::AXOLOTLS.id,
                "underground_water_creature" => MobCategory::UNDERGROUND_WATER_CREATURE.id,
                "water_creature" => MobCategory::WATER_CREATURE.id,
                "water_ambient" => MobCategory::WATER_AMBIENT.id,
                "misc" => MobCategory::MISC.id,
                _ => continue,
            };
            let mut spawners = Vec::new();
            for entry in rule.spawns {
                for _ in 0..entry.weight {
                    spawners.push(Spawner {
                        r#type: entry.entity_type,
                        min_count: entry.min_count as i32,
                        max_count: entry.max_count as i32,
                    });
                }
            }
            rules.push(SpawnTable {
                category,
                bounds: rule.bounding_box,
                spawners,
            });
        }
        if !rules.is_empty() {
            tables.insert(key, rules);
        }
    }
    tables
});

pub fn structure_spawners(category: usize) -> impl Iterator<Item = &'static Spawner> {
    TABLES
        .values()
        .flatten()
        .filter(move |rule| rule.category == category)
        .flat_map(|rule| &rule.spawners)
}

pub(super) struct SpawnVolume {
    key: StructureKeys,
    bounds: BlockBox,
    pieces: Box<[BlockBox]>,
    tables: &'static [SpawnTable],
}

impl ChunkData {
    /// Snapshot final bounds on the generation or load worker. Ticking never
    /// needs to rebuild starts, lock collectors or load neighboring chunks.
    pub(crate) fn set_structure_spawns(&self, references: &[StructureReference]) {
        self.section.structure_spawns.get_or_init(|| {
            let mut volumes = Vec::new();
            let x = self.x << 4;
            let z = self.z << 4;
            for (key, collector) in references {
                let Some(tables) = TABLES.get(key) else {
                    continue;
                };
                let mut collector = collector
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if collector.is_empty() {
                    continue;
                }
                let bounds = collector.get_adjusted_bounding_box(key);
                let uses_pieces = tables.iter().any(|t| t.bounds == BoundingBoxType::Piece);
                let pieces = if uses_pieces {
                    collector
                        .pieces
                        .iter()
                        .map(|piece| piece.bounding_box())
                        .filter(|b| b.intersects_raw_xz(x, z, x + 15, z + 15))
                        .collect()
                } else {
                    Box::default()
                };
                volumes.push(SpawnVolume {
                    key: *key,
                    bounds,
                    pieces,
                    tables,
                });
            }
            volumes.into_boxed_slice()
        });
    }

    /// An empty override suppresses this category. Only a missing override
    /// allows the picker to fall back to biome spawns.
    #[must_use]
    pub fn structure_spawners_at(
        &self,
        pos: BlockPos,
        category: usize,
    ) -> Option<&'static [Spawner]> {
        if pos.0.x >> 4 != self.x || pos.0.z >> 4 != self.z {
            return None;
        }
        let volumes = match &self.section.saved_structures {
            Some(saved) => saved.volumes.get()?,
            None => self.section.structure_spawns.get()?,
        };
        for volume in volumes {
            let Some(table) = volume.tables.iter().find(|t| t.category == category) else {
                continue;
            };
            let inside = match table.bounds {
                BoundingBoxType::Full => volume.bounds.contains_pos(&pos.0),
                BoundingBoxType::Piece => volume.pieces.iter().any(|b| b.contains_pos(&pos.0)),
            };
            // A fortress also admits monsters between its pieces on ordinary
            // nether bricks. Read the live floor so building a platform works.
            if inside
                || (volume.key == StructureKeys::Fortress
                    && category == MobCategory::MONSTER.id
                    && volume.bounds.contains_pos(&pos.0)
                    && self.has_nether_bricks_below(pos))
            {
                return Some(&table.spawners);
            }
        }
        None
    }

    fn has_nether_bricks_below(&self, pos: BlockPos) -> bool {
        let (_, local) = pos.down().chunk_and_chunk_relative_position();
        let floor = self
            .section
            .get_block_absolute_y(local.x as usize, local.y, local.z as usize);
        floor == Some(Block::NETHER_BRICKS.default_state.id)
    }
}

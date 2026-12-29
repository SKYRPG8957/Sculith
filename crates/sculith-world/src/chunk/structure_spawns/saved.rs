//! Structure starts in imported Java columns belong to the saved world.
//! Resolve references once on the load worker, without generating a neighbour.
use super::{BlockBox, BoundingBoxType, SpawnVolume, Structure, StructureKeys, TABLES};
use crate::chunk_system::{ChunkPos, HashMapType};
use sculith_data::structures::TerrainAdaptation;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::sync::{Arc, LazyLock, OnceLock};

const MAX_REFERENCES: usize = 32;
const MAX_PIECES: usize = 4096;

pub struct SavedStructures {
    pub(crate) tag: NbtCompound,
    pub(super) volumes: OnceLock<Box<[SpawnVolume]>>,
}

fn entry(tag: &NbtCompound, key: StructureKeys) -> Option<&NbtTag> {
    static JAVA_KEYS: LazyLock<HashMapType<StructureKeys, String>> = LazyLock::new(|| {
        TABLES
            .keys()
            .map(|&k| (k, format!("minecraft:{}", k.to_name())))
            .collect()
    });
    tag.get(JAVA_KEYS.get(&key)?)
        .or_else(|| tag.get(key.to_name()))
}

fn piece_bounds(piece: &NbtTag) -> Option<BlockBox> {
    let NbtTag::Compound(data) = piece else {
        return None;
    };
    let &[x, y, z, end_x, end_y, end_z] = data.get_int_array("BB")? else {
        return None;
    };
    if x > end_x
        || y > end_y
        || z > end_z
        || [x, z, end_x, end_z]
            .iter()
            .any(|v| v.unsigned_abs() > 30_001_024)
        || y < -4096
        || end_y > 4096
    {
        return None;
    }
    Some(BlockBox::new(x, y, z, end_x, end_y, end_z))
}

impl SavedStructures {
    // The starts key identifies the structure in Java 26.4. Older starts
    // repeat the id, and an explicit INVALID or conflicting id still rules it out.
    pub(crate) fn matches_start(start: &NbtCompound, origin: ChunkPos, key: StructureKeys) -> bool {
        start.get_int("ChunkX") == Some(origin.x)
            && start.get_int("ChunkZ") == Some(origin.y)
            && start.get("id").is_none_or(|id| {
                id.extract_string().and_then(StructureKeys::from_name) == Some(key)
            })
    }

    pub(crate) fn from_tag(tag: NbtCompound) -> Arc<Self> {
        Arc::new(Self {
            tag,
            volumes: OnceLock::new(),
        })
    }

    fn references(&self, pos: ChunkPos) -> Vec<(StructureKeys, ChunkPos)> {
        let Some(refs) = self.tag.get_compound("References") else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for &key in TABLES.keys() {
            let Some(NbtTag::LongArray(coords)) = entry(refs, key) else {
                continue;
            };
            for &packed in coords.iter().take(MAX_REFERENCES) {
                let origin = ChunkPos::new(packed as i32, (packed >> 32) as i32);
                if origin != pos
                    && pos.x.abs_diff(origin.x) <= 8
                    && pos.y.abs_diff(origin.y) <= 8
                    && !found.contains(&(key, origin))
                {
                    found.push((key, origin));
                    if found.len() == MAX_REFERENCES {
                        return found;
                    }
                }
            }
        }
        found
    }

    pub(crate) fn neighbours(&self, pos: ChunkPos) -> Vec<ChunkPos> {
        let mut columns = Vec::new();
        for (_, origin) in self.references(pos) {
            if !columns.contains(&origin) {
                columns.push(origin);
            }
        }
        columns
    }

    fn volume(&self, key: StructureKeys, origin: ChunkPos, pos: ChunkPos) -> Option<SpawnVolume> {
        let tables = TABLES.get(&key)?;
        let NbtTag::Compound(start) = entry(self.tag.get_compound("starts")?, key)? else {
            return None;
        };
        if !Self::matches_start(start, origin, key) {
            return None;
        }
        let children = start.get_list("Children")?;
        if children.len() > MAX_PIECES {
            return None;
        }
        let mut pieces = children
            .iter()
            .map(piece_bounds)
            .collect::<Option<Vec<_>>>()?;
        let mut bounds = BlockBox::encompass_all(pieces.iter().copied())?;
        if Structure::get(&key).terrain_adaptation != TerrainAdaptation::None {
            bounds = bounds.expand(12, 12, 12);
        }
        let x = pos.x.checked_mul(16)?;
        let z = pos.y.checked_mul(16)?;
        if !bounds.intersects_raw_xz(x, z, x + 15, z + 15) {
            return None;
        }
        if tables.iter().any(|t| t.bounds == BoundingBoxType::Piece) {
            pieces.retain(|b| b.intersects_raw_xz(x, z, x + 15, z + 15));
        } else {
            pieces.clear();
        }
        Some(SpawnVolume {
            key,
            bounds,
            pieces: pieces.into_boxed_slice(),
            tables,
        })
    }

    pub(crate) fn resolve(&self, pos: ChunkPos, sources: &HashMapType<ChunkPos, Arc<Self>>) {
        self.volumes.get_or_init(|| {
            let local = TABLES.keys().filter_map(|&key| self.volume(key, pos, pos));
            let linked = self
                .references(pos)
                .into_iter()
                .filter_map(|(key, origin)| sources.get(&origin)?.volume(key, origin, pos));
            local.chain(linked).collect()
        });
    }
}

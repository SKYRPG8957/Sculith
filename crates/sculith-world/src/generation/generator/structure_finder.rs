use sculith_data::structures::{
    RandomSpreadStructurePlacement, Structure, StructureKeys, StructurePlacement,
    StructurePlacementType, StructureSet, WeightedEntry,
};
use sculith_util::math::{floor_div, position::BlockPos};

use crate::generation::{
    noise::router::multi_noise_sampler::MultiNoiseSampler,
    proto_chunk::ProtoChunk,
    structure::{
        height_sampler::NoiseHeightSampler,
        lazily_generate_structure,
        placement::{
            GlobalStructureCache, StrongholdLayout, get_structure_chunk_in_region,
            should_generate_structure,
        },
        structures::{StructureGeneratorContext, StructurePosition, create_chunk_random},
    },
};

use super::{VanillaGenerator, WorldGenerator};

/// Block-level position of a found structure plus squared distance from the
/// search origin, used internally to track the running nearest candidate.
#[derive(Debug, Clone)]
pub struct FoundStructure {
    pub pos: BlockPos,
    pub distance_sq: f64,
}

impl FoundStructure {
    // StructurePlacement.getLocatePos offsets the chunk corner at Y=0.
    // Keep the candidate chunk itself unchanged for placement and biome checks.
    fn from_chunk(origin: BlockPos, cx: i32, cz: i32, placement: &StructurePlacement) -> Self {
        let [x, y, z] = placement.locate_offset;
        let pos = BlockPos::new((cx << 4).wrapping_add(x), y, (cz << 4).wrapping_add(z));
        let dx = f64::from(pos.0.x) - f64::from(origin.0.x);
        let dz = f64::from(pos.0.z) - f64::from(origin.0.z);
        Self {
            pos,
            distance_sq: dx * dx + dz * dz,
        }
    }
}

/// Finds the block position of the nearest structure whose placement is listed
/// in `placements`, within `max_search_radius` chunk-region rings.
///
/// Mirrors the two-pass logic in vanilla's
/// `ChunkGenerator.findNearestMapStructure`:
///
/// 1. **Concentric-rings** placements (strongholds) are resolved in one pass
///    from the pre-computed [`GlobalStructureCache`].
/// 2. **Random-spread** placements are searched ring-by-ring outward, stopping
///    at the first radius that produces any result.
///
/// The best candidate from both passes is returned.
///
/// Returns [`StructureSearch::Pending`] while the stronghold positions are still
/// being computed, so the caller can retry instead of reporting a wrong result.
pub fn find_nearest_structure(
    origin: BlockPos,
    placements: &[&StructurePlacement],
    max_search_radius: i32,
    world_seed: i64,
    global_cache: &GlobalStructureCache,
) -> StructureSearch {
    if placements.is_empty() {
        return StructureSearch::NotFound;
    }

    let mut nearest: Option<FoundStructure> = None;

    // ── Pass 1: Concentric-rings (strongholds) ──────────────────────────────
    for &p in placements {
        if let StructurePlacementType::ConcentricRings(_) = &p.placement_type {
            match find_nearest_concentric(origin, p, global_cache) {
                ConcentricSearch::Pending => return StructureSearch::Pending,
                ConcentricSearch::Done(Some(found))
                    if nearest
                        .as_ref()
                        .is_none_or(|n| found.distance_sq < n.distance_sq) =>
                {
                    nearest = Some(found);
                }
                ConcentricSearch::Done(_) => {}
            }
        }
    }

    let random_spread: Vec<_> = placements
        .iter()
        .filter_map(|&p| {
            if let StructurePlacementType::RandomSpread(spread) = &p.placement_type {
                Some((p, spread))
            } else {
                None
            }
        })
        .collect();

    if !random_spread.is_empty() {
        let chunk_origin_x = origin.0.x >> 4;
        let chunk_origin_z = origin.0.z >> 4;

        'radius: for radius in 0..=max_search_radius {
            for &(placement, spread) in &random_spread {
                if let Some(found) = find_nearest_random_spread_at_radius(
                    origin,
                    chunk_origin_x,
                    chunk_origin_z,
                    radius,
                    world_seed,
                    placement,
                    spread,
                ) {
                    if nearest
                        .as_ref()
                        .is_none_or(|n| found.distance_sq < n.distance_sq)
                    {
                        nearest = Some(found);
                    }
                    break 'radius;
                }
            }
        }
    }

    nearest.map_or(StructureSearch::NotFound, |f| StructureSearch::Found(f.pos))
}

/// Result of [`find_nearest_structure`].
#[derive(Debug, Clone)]
pub enum StructureSearch {
    Found(BlockPos),
    NotFound,
    Pending,
}

/// Finds the nearest candidate that actually produces one of `target_structures`.
///
/// Returns the position along with which of the targets was found. Explorer maps
/// and `/locate structure` use this instead of pointing at a placement-only
/// candidate whose biome may reject the requested structure.
#[must_use]
pub fn find_nearest_structure_start(
    origin: BlockPos,
    structure_set: &StructureSet,
    target_structures: &[StructureKeys],
    max_search_radius: i32,
    generator: &WorldGenerator,
) -> Option<(BlockPos, StructureKeys)> {
    find_nearest_structure_start_in_sets(
        origin,
        &[(structure_set, target_structures)],
        max_search_radius,
        generator,
    )
}

/// Searches every placement at each radius before advancing to the next ring.
#[must_use]
pub fn find_nearest_structure_start_in_sets(
    origin: BlockPos,
    searches: &[(&StructureSet, &[StructureKeys])],
    max_search_radius: i32,
    generator: &WorldGenerator,
) -> Option<(BlockPos, StructureKeys)> {
    find_structure_start_matching(origin, searches, max_search_radius, generator, |_, _, _| {
        Some(true)
    })
}

/// Find the structure containing the map source. Search nearby starts
/// independently of the destination ring, including across placement borders.
#[must_use]
pub fn structure_containing(
    generator: &VanillaGenerator,
    origin: BlockPos,
    keys: &[StructureKeys],
) -> Option<(BlockPos, StructureKeys)> {
    let (min_y, height) = generator.structure_vertical_bounds();
    let mut containing = None;
    ProtoChunk::visit_structure_references(
        generator,
        origin.0.x >> 4,
        origin.0.z >> 4,
        min_y,
        height,
        |key| keys.contains(&key),
        |key, start, bounds, _| {
            if containing.is_none() && bounds.contains_pos(&origin.0) {
                containing = Some((start, key));
            }
        },
    );
    containing
}

/// Filters individual starts while retaining other candidates in the same region ring.
///
/// Returning `None` aborts the search when a save is busy or a column is unreadable.
#[must_use]
pub fn find_structure_start_matching(
    origin: BlockPos,
    searches: &[(&StructureSet, &[StructureKeys])],
    max_search_radius: i32,
    generator: &WorldGenerator,
    mut accept: impl FnMut(&BlockPos, StructureKeys, &StructurePosition) -> Option<bool>,
) -> Option<(BlockPos, StructureKeys)> {
    let WorldGenerator::Noise(noise_generator) = generator else {
        return None;
    };
    if noise_generator.enabled_structure_sets.is_empty() {
        return None;
    }
    let chunk_origin_x = origin.0.x >> 4;
    let chunk_origin_z = origin.0.z >> 4;
    let world_seed = noise_generator.random_config.seed as i64;
    let global_cache = &noise_generator.global_structure_cache;

    for radius in 0..=max_search_radius {
        let mut nearest: Option<(FoundStructure, StructureKeys)> = None;
        'placement: for &(structure_set, target_structures) in searches {
            if !structure_set
                .structures
                .iter()
                .any(|entry| target_structures.contains(&entry.structure))
            {
                continue;
            }
            let StructurePlacementType::RandomSpread(placement) =
                &structure_set.placement.placement_type
            else {
                continue;
            };
            let region_origin_x = floor_div(chunk_origin_x, placement.spacing);
            let region_origin_z = floor_div(chunk_origin_z, placement.spacing);
            for region_x_offset in -radius..=radius {
                // Interior columns only touch the north and south edges of this ring.
                let stride = if region_x_offset.abs() == radius {
                    1
                } else {
                    2 * radius as usize
                };
                for region_z_offset in (-radius..=radius).step_by(stride) {
                    let (chunk_x, chunk_z) = get_structure_chunk_in_region(
                        placement,
                        world_seed,
                        region_origin_x + region_x_offset,
                        region_origin_z + region_z_offset,
                        structure_set.placement.salt,
                    );
                    if !should_generate_structure(
                        &structure_set.placement,
                        &noise_generator.structure_calculator,
                        chunk_x,
                        chunk_z,
                        global_cache,
                    ) {
                        continue;
                    }

                    let start = start_in_set(noise_generator, structure_set, chunk_x, chunk_z);
                    let Some((key, start)) =
                        start.filter(|(key, _)| target_structures.contains(key))
                    else {
                        continue;
                    };
                    let found = FoundStructure::from_chunk(
                        origin,
                        chunk_x,
                        chunk_z,
                        &structure_set.placement,
                    );
                    if !accept(&found.pos, key, &start)? {
                        continue;
                    }
                    if nearest
                        .as_ref()
                        .is_none_or(|(current, _)| found.distance_sq < current.distance_sq)
                    {
                        nearest = Some((found, key));
                    }
                    // Java compares the first valid hit of each placement in this ring.
                    // A later, geometrically closer hit in the same placement is skipped.
                    continue 'placement;
                }
            }
        }
        if let Some((found, key)) = nearest {
            return Some((found.pos, key));
        }
    }
    None
}

// The cache is shared with generation and spawn references. Resolve the full
// set with this world's biome source before applying the caller's target filter.
fn start_in_set(
    generator: &VanillaGenerator,
    set: &StructureSet,
    chunk_x: i32,
    chunk_z: i32,
) -> Option<(StructureKeys, StructurePosition)> {
    let seed = generator.random_config.seed;
    let cache = &generator.global_structure_cache;
    let mut height_sampler = None;
    let mut biome_sampler = None;
    let mut resolve = |entry: &WeightedEntry| {
        let key = entry.structure;
        let start = cache.get_or_compute_structure_start(key, chunk_x, chunk_z, || {
            let (min_y, height) = generator.structure_vertical_bounds();
            let hs = height_sampler.get_or_insert_with(|| NoiseHeightSampler::new(generator));
            let mns = biome_sampler.get_or_insert_with(|| {
                MultiNoiseSampler::generate(&generator.base_router.multi_noise)
            });
            let context = StructureGeneratorContext {
                seed: seed as i64,
                chunk_x,
                chunk_z,
                random: create_chunk_random(seed as i64, chunk_x, chunk_z),
                sea_level: generator.settings.sea_level,
                min_y,
                height,
                height_sampler: Some(hs),
                structure_key: Some(key),
            };
            lazily_generate_structure(
                &key,
                Structure::get(&key),
                context,
                &generator.biome_supplier,
                mns,
            )
        });
        start.map(|start| (key, start))
    };

    match set.structures {
        [entry] => resolve(entry),
        entries => ProtoChunk::weighted_structure_order(entries, seed, chunk_x, chunk_z)
            .iter()
            .find_map(resolve),
    }
}

fn find_nearest_concentric(
    origin: BlockPos,
    placement: &StructurePlacement,
    global_cache: &GlobalStructureCache,
) -> ConcentricSearch {
    // No block, callers run in server tasks and the tick, which shutdown waits on
    let strongholds = match global_cache.try_get_stronghold_chunks() {
        StrongholdLayout::Ready(strongholds) => strongholds,
        StrongholdLayout::Pending => return ConcentricSearch::Pending,
        StrongholdLayout::Failed => return ConcentricSearch::Done(None),
    };

    strongholds
        .iter()
        .map(|&(cx, cz)| FoundStructure::from_chunk(origin, cx, cz, placement))
        .min_by(|a, b| a.distance_sq.total_cmp(&b.distance_sq))
        .map_or(ConcentricSearch::Done(None), |found| {
            ConcentricSearch::Done(Some(found))
        })
}

/// Outcome of a stronghold lookup: the ring positions may still be computing.
enum ConcentricSearch {
    Pending,
    Done(Option<FoundStructure>),
}

fn find_nearest_random_spread_at_radius(
    origin: BlockPos,
    chunk_origin_x: i32,
    chunk_origin_z: i32,
    radius: i32,
    world_seed: i64,
    placement: &StructurePlacement,
    spread: &RandomSpreadStructurePlacement,
) -> Option<FoundStructure> {
    let spacing = spread.spacing;

    let mut best: Option<FoundStructure> = None;

    for rx_off in -radius..=radius {
        for rz_off in -radius..=radius {
            if rx_off.abs() != radius && rz_off.abs() != radius {
                continue;
            }

            let rx = floor_div(chunk_origin_x, spacing) + rx_off;
            let rz = floor_div(chunk_origin_z, spacing) + rz_off;

            let (struct_cx, struct_cz) =
                get_structure_chunk_in_region(spread, world_seed, rx, rz, placement.salt);
            let found = FoundStructure::from_chunk(origin, struct_cx, struct_cz, placement);
            if best
                .as_ref()
                .is_none_or(|b| found.distance_sq < b.distance_sq)
            {
                best = Some(found);
            }
        }
    }

    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::ChunkData;
    use crate::generation::generator::GeneratorInit;
    use sculith_data::dimension::Dimension;
    use sculith_data::entity::MobCategory;
    use sculith_data::structures::StructureKeys::{BastionRemnant, Fortress};
    use sculith_util::world_seed::Seed;

    // Start chunks from the vanilla seed-0 dump in assets/tests/structure_starts.json.
    fn nether() -> WorldGenerator {
        let generator = VanillaGenerator::new(Seed(0), Dimension::THE_NETHER);
        WorldGenerator::Noise(Box::new(generator))
    }

    fn generate(world: &WorldGenerator, origin: BlockPos) -> Result<ProtoChunk, &'static str> {
        let WorldGenerator::Noise(generator) = world else {
            return Err("expected a noise generator");
        };
        let pos = origin.chunk_position();
        let mut chunk = ProtoChunk::new(pos.x, pos.y, world);
        chunk.step_to_biomes(generator);
        chunk.set_structure_starts(generator);
        Ok(chunk)
    }

    #[test]
    fn buried_treasure_lookup_points_at_the_chest_in_negative_chunks() {
        let world = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(0),
            Dimension::OVERWORLD,
        )));
        // Paper 26.4.1 and assets/tests/structure_starts.json agree on both
        // chest columns. The lookup Y is independent of the piece height.
        let set = &StructureSet::BURIED_TREASURES;
        let key = StructureKeys::BuriedTreasure;
        for (cx, cz, x, z) in [(-70, 2, -1111, 41), (-95, 85, -1511, 1369)] {
            let origin = BlockPos::new(cx << 4, 64, cz << 4);
            let found = find_nearest_structure_start(origin, set, &[key], 0, &world);
            assert_eq!(found, Some((BlockPos::new(x, 0, z), key)));
        }
    }

    #[test]
    fn swamp_huts_use_the_surface_biome_in_border_chunks() {
        // Paper 26.4.1 build 94. Checking the corner at Y=64 instead
        // selects a different hut at each of these three origins.
        let key = StructureKeys::SwampHut;
        for (seed, x, z, hut_x, hut_z) in [
            (0, 1024, -1024, -1952, -2896),
            (1, 11_111, 17_555, 8416, 17_712),
            (20_261_231, -4096, 3584, -3744, 8448),
        ] {
            let generator = VanillaGenerator::new(Seed(seed), Dimension::OVERWORLD);
            let world = WorldGenerator::Noise(Box::new(generator));
            let found = find_nearest_structure_start(
                BlockPos::new(x, 70, z),
                &StructureSet::SWAMP_HUTS,
                &[key],
                12,
                &world,
            );
            assert_eq!(
                found,
                Some((BlockPos::new(hut_x, 0, hut_z), key)),
                "seed {seed}"
            );
        }
    }

    #[test]
    fn placement_lookup_applies_signed_offsets_without_moving_the_candidate() {
        assert_eq!(StructureSet::SHIPWRECKS.placement.locate_offset, [0; 3]);
        let mut placement = StructureSet::BURIED_TREASURES.placement;
        placement.locate_offset = [3, -7, -5];
        let origin = BlockPos::new(-1, 110, 34);
        let target =
            find_nearest_structure(origin, &[&placement], 0, 0, &GlobalStructureCache::new());
        assert!(matches!(target, StructureSearch::Found(pos) if pos == BlockPos::new(-13, -7, 27)));
    }

    #[test]
    fn shipwreck_lookup_uses_the_first_valid_start_in_a_placement_ring() {
        let world = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(0),
            Dimension::OVERWORLD,
        )));
        let locate = |x, z, radius| {
            find_nearest_structure_start(
                BlockPos::new(x, 70, z),
                &StructureSet::SHIPWRECKS,
                &[StructureKeys::Shipwreck],
                radius,
                &world,
            )
            .map(|(pos, _)| (pos.0.x, pos.0.z))
        };

        // Both wrecks are present in Java 26.4.1, two regions from the origin.
        assert_eq!(locate(0, 0, 1), None);
        assert_eq!(locate(0, 0, 2), Some((-608, -560)));
        assert_eq!(locate(-336, -528, 0), Some((-336, -528)));
    }

    #[test]
    fn cold_fortress_lookup_preserves_start_and_neighbor_spawns() -> Result<(), &'static str> {
        let world = nether();
        let origin = BlockPos::new(-96 << 4, 0, 1 << 4);
        let set = &StructureSet::NETHER_COMPLEXES;
        let found = find_nearest_structure_start(origin, set, &[Fortress], 0, &world);

        let start = generate(&world, origin)?;
        assert!(start.has_structure(Fortress));
        assert!(!start.has_structure(BastionRemnant));
        assert_eq!(found, Some((origin, Fortress)));

        let pos = BlockPos::new(-1518, 55, 27);
        let column = pos.chunk_position();
        let neighbor = ChunkData::empty(column.x, column.y);
        neighbor.set_structure_spawns(&world.spawn_structure_references(column.x, column.y));
        let table = neighbor
            .structure_spawners_at(pos, MobCategory::MONSTER.id)
            .unwrap_or_default();
        for kind in ["minecraft:blaze", "minecraft:wither_skeleton"] {
            assert!(table.iter().any(|entry| entry.r#type == kind), "{kind}");
        }
        Ok(())
    }

    #[test]
    fn cold_fortress_lookup_rejects_bastion_in_shared_set() -> Result<(), &'static str> {
        let world = nether();
        let origin = BlockPos::new(-81 << 4, 0, 72 << 4);
        let set = &StructureSet::NETHER_COMPLEXES;
        let fortress = find_nearest_structure_start(origin, set, &[Fortress], 0, &world);
        assert!(fortress.is_none());

        let both = [Fortress, BastionRemnant];
        let found = find_nearest_structure_start_in_sets(origin, &[(set, &both)], 0, &world);
        assert_eq!(found, Some((origin, BastionRemnant)));
        let start = generate(&world, origin)?;
        assert!(start.has_structure(BastionRemnant));
        assert!(!start.has_structure(Fortress));

        // The weighted order also starts with a bastion at (-92, 32), but
        // vanilla places the fallback fortress when that start is rejected.
        let fallback = BlockPos::new(-92 << 4, 0, 32 << 4);
        assert_eq!(
            find_nearest_structure_start(fallback, set, &both, 0, &world),
            Some((fallback, Fortress))
        );
        Ok(())
    }
}

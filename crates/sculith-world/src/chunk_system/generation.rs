use crate::ProtoChunk;
use crate::generation::generator::WorldGenerator;
use crate::generation::proto_chunk::GenerationCache;
use crate::world::WorldPortalExt;
use sculith_config::lighting::LightingEngineConfig;
use sculith_util::math::block_box::BlockBox;

use super::{Cache, Chunk, StagedChunkEnum};

pub fn generate_single_chunk(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
) -> Chunk {
    generate_single_chunk_with_radius(
        generator,
        block_registry,
        chunk_x,
        chunk_z,
        target_stage,
        target_stage.get_direct_radius(),
    )
}

pub fn generate_single_chunk_with_radius(
    generator: &WorldGenerator,
    block_registry: &dyn WorldPortalExt,
    chunk_x: i32,
    chunk_z: i32,
    target_stage: StagedChunkEnum,
    radius: i32,
) -> Chunk {
    let mut cache = Cache::new(chunk_x - radius, chunk_z - radius, radius * 2 + 1);

    for dx in -radius..=radius {
        for dz in -radius..=radius {
            let new_x = chunk_x + dx;
            let new_z = chunk_z + dz;

            let proto_chunk = Box::new(ProtoChunk::new(new_x, new_z, generator));

            cache.chunks.push(Chunk::Proto(proto_chunk));
        }
    }

    let stages = [
        StagedChunkEnum::Biomes,
        StagedChunkEnum::StructureStart,
        StagedChunkEnum::StructureReferences,
        StagedChunkEnum::Noise,
        StagedChunkEnum::Surface,
        StagedChunkEnum::Carvers,
        StagedChunkEnum::Features,
        StagedChunkEnum::Lighting,
        StagedChunkEnum::Spawn,
        StagedChunkEnum::Full,
    ];

    for &stage in &stages {
        if stage as u8 > target_stage as u8 {
            break;
        }

        if stage == StagedChunkEnum::Features {
            for area in structure_terrain_footprints(cache.get_center_chunk()) {
                for x in (area.min.x >> 4)..=(area.max.x >> 4) {
                    for z in (area.min.z >> 4)..=(area.max.z >> 4) {
                        prepare_structure_terrain(&mut cache, generator, x, z);
                    }
                }
            }
        }
        if matches!(
            stage,
            StagedChunkEnum::Biomes
                | StagedChunkEnum::StructureStart
                | StagedChunkEnum::StructureReferences
        ) {
            cache.advance_all(
                stage,
                generator,
                block_registry,
                &LightingEngineConfig::Default,
            );
        } else {
            cache.advance(
                stage,
                generator,
                block_registry,
                &LightingEngineConfig::Default,
            );
        }
    }

    let mid = ((cache.size * cache.size) >> 1) as usize;
    cache.chunks.swap_remove(mid)
}

// The scheduler prepares all neighboring terrain before Features. Single-chunk
// generation normally prepares only the center. The first slice of a wreck or
// desert pyramid fixes the shared height using columns in adjacent chunks.
fn structure_terrain_footprints(chunk: &ProtoChunk) -> Vec<BlockBox> {
    use crate::generation::structure::structures::{
        desert_pyramid::DesertPyramidPiece, shipwreck::ShipwreckPiece,
    };
    use sculith_data::structures::StructureKeys::{DesertPyramid, Shipwreck, ShipwreckBeached};

    let mut footprints = Vec::new();
    for (key, collector) in &chunk.structure_references {
        if !matches!(key, DesertPyramid | Shipwreck | ShipwreckBeached) {
            continue;
        }
        let start = collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for piece in &start.pieces {
            // The hull can span different chunks than the unrotated height
            // sample. Its outermost fence and fluid lookups also read one
            // block past the template.
            if matches!(key, Shipwreck | ShipwreckBeached) {
                footprints.push(piece.bounding_box().expand(1, 0, 1));
            }
            let area = match key {
                DesertPyramid => piece
                    .as_any()
                    .downcast_ref::<DesertPyramidPiece>()
                    .and_then(DesertPyramidPiece::height_footprint),
                _ => piece
                    .as_any()
                    .downcast_ref::<ShipwreckPiece>()
                    .and_then(ShipwreckPiece::height_footprint),
            };
            if let Some(area) = area {
                footprints.push(area);
            }
        }
    }
    footprints
}

fn prepare_structure_terrain(cache: &mut Cache, generator: &WorldGenerator, x: i32, z: i32) {
    use super::generation_cache::SurfaceBiomeNeighborhood;

    let WorldGenerator::Noise(noise) = generator else {
        return;
    };
    let Some(target) = cache.get_chunk(x, z) else {
        return;
    };
    if target.stage != StagedChunkEnum::StructureReferences {
        return;
    }

    // Reuse all biome palettes in the existing region. Only missing palettes
    // on the outer rim require a biome pass, without generating more terrain.
    let mut biomes = SurfaceBiomeNeighborhood::new(x, z);
    for nx in x - 1..=x + 1 {
        for nz in z - 1..=z + 1 {
            let dx = nx - cache.x;
            let dz = nz - cache.z;
            if (0..cache.size).contains(&dx) && (0..cache.size).contains(&dz) {
                let index = (dx * cache.size + dz) as usize;
                biomes.push_chunk(&cache.chunks[index]);
            } else {
                let mut neighbor = Box::new(ProtoChunk::new(nx, nz, generator));
                neighbor.step_to_biomes(noise);
                biomes.push_chunk(&Chunk::Proto(neighbor));
            }
        }
    }

    debug_assert!(biomes.is_complete());
    if let Some(target) = cache.get_chunk_mut(x, z) {
        target.step_to_noise(noise);
        target.step_to_surface(noise, &biomes);
        target.step_to_carvers(noise);
    }
}

#[cfg(test)]
mod tests {
    use crate::chunk::ChunkHeightmapType;
    use crate::chunk_system::Chunk;
    use crate::chunk_system::{
        StagedChunkEnum, generate_single_chunk, generation::generate_single_chunk_with_radius,
    };
    use crate::generation::get_world_gen;
    use crate::world::WorldPortalExt;
    use sculith_data::BlockStateId;
    use sculith_data::dimension::Dimension;
    use sculith_util::world_seed::Seed;
    use std::sync::Arc;

    struct BlockRegistry;
    impl WorldPortalExt for BlockRegistry {
        fn can_place_at(
            &self,
            _block: &sculith_data::Block,
            _state: &sculith_data::BlockState,
            _block_accessor: &dyn crate::world::BlockAccessor,
            _block_pos: &sculith_util::math::position::BlockPos,
        ) -> bool {
            true
        }

        fn mirror(
            &self,
            block: &sculith_data::Block,
            state_id: BlockStateId,
            mirror: sculith_data::Mirror,
        ) -> &'static sculith_data::BlockState {
            block.mirror(state_id, mirror)
        }

        fn rotate(
            &self,
            block: &sculith_data::Block,
            state_id: BlockStateId,
            rotation: sculith_data::Rotation,
        ) -> &'static sculith_data::BlockState {
            block.rotate(state_id, rotation)
        }

        fn spawn_mobs_for_chunk_generation(
            &self,
            _cache: &mut dyn crate::generation::proto_chunk::GenerationCache,
            _biome: &'static sculith_data::chunk::Biome,
            _chunk_x: i32,
            _chunk_z: i32,
        ) {
        }
    }

    #[test]
    fn shipwreck_wood_uses_the_adjusted_origin_across_chunks() -> Result<(), &'static str> {
        check_shipwreck_wood(false)
    }

    #[test]
    fn shipwreck_wood_reads_the_floor_below_a_promoted_water_column() -> Result<(), &'static str> {
        check_shipwreck_wood(true)
    }

    fn check_shipwreck_wood(promoted: bool) -> Result<(), &'static str> {
        use crate::chunk::ChunkData;
        use crate::chunk_system::Cache;
        use crate::generation::proto_chunk::GenerationCache;
        use crate::generation::structure::structures::{
            StructureGenerator, StructureGeneratorContext, create_chunk_random,
            shipwreck::ShipwreckGenerator,
        };
        use sculith_data::Block;
        use sculith_util::math::vector3::Vector3;
        use sculith_util::random::RandomImpl;

        // Seed zero's 9 x 28 wreck at (-95, -64) in structure_starts.json.
        let start = ShipwreckGenerator { is_beached: false }
            .get_structure_position(StructureGeneratorContext {
                seed: 0,
                chunk_x: -95,
                chunk_z: -64,
                random: create_chunk_random(0, -95, -64),
                sea_level: 63,
                min_y: -64,
                height: 384,
                height_sampler: None,
                structure_key: None,
            })
            .ok_or("missing shipwreck")?;
        let world_gen = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let mut pieces = start
            .collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Sixteen rows at 35 and twelve at 49 give mean Y=41. The position
        // seed for (-1520, 41, -1024) selects palette 6 (spruce, dark oak).
        for (cx, plank, chests) in [
            (-95, Vector3::new(-1509, 43, -1013), 2),
            (-96, Vector3::new(-1522, 41, -1012), 1),
        ] {
            let mut random = create_chunk_random(0, cx, -64);
            let mut cache = Cache::new(cx - 1, -65, 3);
            for x in cx - 1..=cx + 1 {
                for z in -65..=-63 {
                    if promoted && (x, z) == (-95, -63) {
                        let level = ChunkData::empty_sync(x, z);
                        let stone = Block::STONE.default_state.id;
                        let water = Block::WATER.default_state.id;
                        for dx in 0..9 {
                            for dz in 0..12 {
                                level.set_block_absolute_y(dx, 48, dz, stone);
                                for y in 49..63 {
                                    level.set_block_absolute_y(dx, y, dz, water);
                                }
                            }
                        }
                        cache.chunks.push(Chunk::Level(level));
                        continue;
                    }
                    let mut chunk = crate::ProtoChunk::new(x, z, &world_gen);
                    let floor_y = if z == -64 { 34 } else { 48 };
                    chunk.flat_ocean_floor_wg_height_map.fill(floor_y);
                    cache.chunks.push(Chunk::Proto(Box::new(chunk)));
                }
            }

            pieces.generate_in_chunk(&mut cache, &BlockRegistry, &mut random, 0);
            let center = cache.get_center_chunk();
            let wood = center.get_block_state(&plank).to_block_id();
            assert_eq!(wood, Block::SPRUCE_PLANKS.id);
            assert_eq!(
                center
                    .pending_block_entities
                    .iter()
                    .filter(|nbt| nbt.get_string("LootTable").is_some())
                    .count(),
                chests
            );
            // The palette uses the adjusted structure origin. Only chest
            // placement and its loot marker draw from the per-chunk stream.
            let mut expected = create_chunk_random(0, cx, -64);
            for _ in 0..2 * chests {
                let _ = expected.next_i64();
            }
            assert_eq!(random.next_i32(), expected.next_i32());
        }
        Ok(())
    }

    #[test]
    fn desert_pyramid_burial_uses_the_lowest_column_across_four_chunks() -> Result<(), &'static str>
    {
        use crate::chunk_system::Cache;
        use crate::generation::structure::structures::{
            StructureGenerator, StructureGeneratorContext, create_chunk_random,
            desert_pyramid::DesertPyramidGenerator,
        };
        use sculith_util::random::RandomImpl;

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let start = DesertPyramidGenerator
            .get_structure_position(StructureGeneratorContext {
                seed: 0,
                chunk_x: 0,
                chunk_z: 0,
                random: create_chunk_random(0, 0, 0),
                sea_level: 63,
                min_y: -64,
                height: 384,
                height_sampler: None,
                structure_key: None,
            })
            .ok_or("missing desert pyramid")?;
        let mut pieces = start
            .collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cache = Cache::new(-1, -1, 3);
        for x in -1..=1 {
            for z in -1..=1 {
                let mut chunk = crate::ProtoChunk::new(x, z, &world);
                // Only the southeast corner of the 21x21 footprint is low.
                let floor = if (x, z) == (1, 1) { 70 } else { 81 };
                chunk.flat_motion_blocking_no_leaves_height_map.fill(floor);
                cache.chunks.push(Chunk::Proto(Box::new(chunk)));
            }
        }
        let expected = 71 - create_chunk_random(0, 0, 0).next_bounded_i32(3);
        pieces.generate_in_chunk(
            &mut cache,
            &BlockRegistry,
            &mut create_chunk_random(0, 0, 0),
            0,
        );
        assert_eq!(pieces.pieces[0].bounding_box().min.y, expected);
        Ok(())
    }

    #[test]
    fn jungle_temple_traps_follow_average_ground_and_both_wires_connect() -> Result<(), &'static str>
    {
        use sculith_data::{
            Block,
            block_properties::{
                EastRedstone, NorthRedstone, RedstoneWireLikeProperties, SouthRedstone,
                TripwireLikeProperties, WestRedstone,
            },
        };
        use sculith_util::{HeightMap, math::vector3::Vector3};

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let terrain = generate_single_chunk_with_radius(
            &world,
            &BlockRegistry,
            8,
            69,
            StagedChunkEnum::Carvers,
            1,
        );
        let Chunk::Proto(terrain) = terrain else {
            return Err("missing temple terrain");
        };
        let mut sum = 0;
        for x in 128..140 {
            for z in 1104..1119 {
                sum += terrain.get_top_y(&HeightMap::MotionBlockingNoLeaves, x, z);
            }
        }
        let y = sum / (12 * 15) - 3;
        let decorated =
            generate_single_chunk(&world, &BlockRegistry, 8, 69, StagedChunkEnum::Features);
        let Chunk::Proto(chunk) = decorated else {
            return Err("missing jungle temple");
        };
        for (x, z, east_west) in [
            (130, 1110, true),
            (131, 1110, true),
            (135, 1114, false),
            (135, 1115, false),
            (135, 1116, false),
        ] {
            let state = chunk.get_block_state(&Vector3::new(x, y, z));
            assert_eq!(
                state.to_block_id(),
                Block::TRIPWIRE.id,
                "wire at {x}, {y}, {z}"
            );
            let wire = TripwireLikeProperties::from_state_id(state);
            assert!(wire.attached);
            assert_eq!((wire.east, wire.west), (east_west, east_west));
            assert_eq!((wire.north, wire.south), (!east_west, !east_west));
        }
        let dust = |x, y, z| {
            let id = chunk.get_block_state(&Vector3::new(x, y, z));
            assert_eq!(id.to_block_id(), Block::REDSTONE_WIRE.id);
            RedstoneWireLikeProperties::from_state_id(id)
        };
        let step = dust(137, y, 1113);
        assert_eq!(
            (step.north, step.south),
            (NorthRedstone::Side, SouthRedstone::Up)
        );
        assert_eq!(
            (step.west, step.east),
            (WestRedstone::None, EastRedstone::None)
        );
        let cross = dust(138, y + 2, 1109);
        assert_eq!(
            (cross.north, cross.south),
            (NorthRedstone::Side, SouthRedstone::Side)
        );
        assert_eq!(
            (cross.west, cross.east),
            (WestRedstone::Side, EastRedstone::Side)
        );
        Ok(())
    }

    #[test]
    fn generation_cache_does_not_wrap_missing_neighbours_into_a_single_chunk() {
        use crate::generation::proto_chunk::GenerationCache;
        use sculith_data::Block;
        use sculith_util::math::vector3::Vector3;

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let mut chunk = crate::ProtoChunk::new(-2, 3, &world);
        chunk.set_block_state(-32, 61, 48, Block::WATER.default_state);
        let read = |x, z| GenerationCache::get_block_state(&chunk, &Vector3::new(x, 61, z));
        assert_eq!(read(-32, 48), Block::WATER.default_state.id);
        assert_eq!(read(-16, 48), BlockStateId::AIR);
        assert_eq!(read(-32, 64), BlockStateId::AIR);
    }

    #[test]
    fn swamp_hut_posts_follow_rotated_walls() -> Result<(), &'static str> {
        use sculith_data::{Block, block_properties::OakFenceLikeProperties};
        use sculith_util::math::vector3::Vector3;
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let Chunk::Proto(hut) =
            generate_single_chunk(&world, &BlockRegistry, -114, 19, StagedChunkEnum::Features)
        else {
            return Err("missing swamp hut");
        };
        for (x, y, z, window) in [
            (-1817, 70, 305, false),
            (-1817, 70, 309, false),
            (-1818, 71, 306, true),
            (-1823, 71, 307, true),
        ] {
            let id = hut.get_block_state(&Vector3::new(x, y, z));
            assert_eq!(id.to_block_id(), Block::OAK_FENCE.id);
            let props = OakFenceLikeProperties::from_state_id(id);
            assert_eq!(
                (props.north, props.south, props.west, props.east),
                (window, window, !window, false)
            );
        }
        Ok(())
    }

    #[test]
    fn shipwreck_blocks_match_the_rotated_hull_at_chunk_boundaries() -> Result<(), &'static str> {
        use sculith_data::{
            Block,
            block_properties::{
                DoorProperties, HorizontalFacing, OakFenceProperties, StairsProperties, StairsShape,
            },
        };
        use sculith_util::math::vector3::Vector3;
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let generated = |x, z| match generate_single_chunk(
            &world,
            &BlockRegistry,
            x,
            z,
            StagedChunkEnum::Features,
        ) {
            Chunk::Proto(chunk) => Ok(chunk),
            Chunk::Level(_) => Err("missing wreck terrain"),
        };
        // Java 26.4.1, seed zero. The template contains outer-right stairs
        // and disconnected fences even on the straight side of the hull.
        let hull = generated(-39, -35)?;
        let stair = hull.get_block_state(&Vector3::new(-619, 46, -545));
        assert_eq!(stair.to_block_id(), Block::BIRCH_STAIRS.id);
        let props = StairsProperties::from_state_id(stair);
        assert!(props.waterlogged);
        assert_eq!(props.shape, StairsShape::Straight);
        assert_eq!(props.facing, HorizontalFacing::East);
        let fence = hull.get_block_state(&Vector3::new(-617, 45, -546));
        assert_eq!(fence.to_block_id(), Block::BIRCH_FENCE.id);
        let props = OakFenceProperties::from_state_id(fence);
        assert!(props.waterlogged && props.east && props.south && !props.north && !props.west);
        let door = generated(-38, -34)?;
        for y in [40, 41] {
            let state = door.get_block_state(&Vector3::new(-603, y, -544));
            assert_eq!(state.to_block_id(), Block::OAK_DOOR.id);
            assert_eq!(
                DoorProperties::from_state_id(state).facing,
                HorizontalFacing::North
            );
        }
        let seam = generated(-96, -33)?;
        let corner = seam.get_block_state(&Vector3::new(-1535, 51, -528));
        assert_eq!(corner.to_block_id(), Block::SPRUCE_STAIRS.id);
        let props = StairsProperties::from_state_id(corner);
        assert!(props.waterlogged);
        assert_eq!(props.shape, StairsShape::OuterLeft);
        Ok(())
    }

    #[test]
    fn single_chunk_shipwreck_uses_the_full_unrotated_floor() -> Result<(), &'static str> {
        use sculith_data::Block;
        use sculith_util::math::vector3::Vector3;
        use sculith_util::random::{RandomImpl, hash_block_pos, legacy_rand::LegacyRand};

        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        // Measure the two terrain chunks independently, before any decorations.
        let mut sum = 0;
        for (z, rows) in [(-64, 16), (-63, 12)] {
            let terrain = generate_single_chunk_with_radius(
                &world,
                &BlockRegistry,
                -95,
                z,
                StagedChunkEnum::Carvers,
                1,
            );
            let Chunk::Proto(chunk) = terrain else {
                return Err("expected terrain at carvers");
            };
            for dx in 0..9 {
                for dz in 0..rows {
                    sum += chunk.ocean_floor_wg_height_exclusive(dx, dz);
                }
            }
        }

        // Both positions are state 0 in the upside-down degraded full wreck.
        let y = sum / (9 * 28);
        let seed = hash_block_pos(-1520, y, -1024);
        let expected = match LegacyRand::from_seed(seed as u64).next_bounded_i32(8) {
            1 => Block::JUNGLE_PLANKS.id,
            2 | 3 => Block::DARK_OAK_PLANKS.id,
            4..=6 => Block::SPRUCE_PLANKS.id,
            _ => Block::OAK_PLANKS.id,
        };
        // Decorate the western slice first, outside both terrain chunks.
        let stage = StagedChunkEnum::Features;
        for (x, plank) in [
            (-96, Vector3::new(-1522, y, -1012)),
            (-95, Vector3::new(-1509, y + 2, -1013)),
        ] {
            let slice = generate_single_chunk(&world, &BlockRegistry, x, -64, stage);
            let Chunk::Proto(chunk) = slice else {
                return Err("expected decorated terrain");
            };
            let wood = chunk.get_block_state(&plank).to_block_id();
            assert_eq!(wood, expected, "wrong plank at {plank:?}");
        }
        Ok(())
    }

    #[test]
    fn nether_lighting_clears_stale_sky_light_and_preserves_block_light() {
        use crate::chunk_system::Cache;
        use sculith_config::lighting::LightingEngineConfig;
        use sculith_data::Block;

        let dimension = Dimension::THE_NETHER;
        let world_gen = get_world_gen(
            Seed(42),
            dimension.clone(),
            false,
            Vec::new(),
            String::new(),
        );
        let mut cache = Cache::new(-1, -1, 3);
        for x in -1..=1 {
            for z in -1..=1 {
                cache
                    .chunks
                    .push(Chunk::Proto(Box::new(crate::ProtoChunk::new(
                        x, z, &world_gen,
                    ))));
            }
        }
        let chunk = cache.chunks[4].get_proto_chunk_mut();
        chunk.stage = StagedChunkEnum::Features;
        for section in &mut chunk.light.sky_light {
            section.fill(15);
        }
        let y = dimension.min_y + 1;
        chunk.set_block_state(8, y, 8, Block::LAVA.default_state);
        cache.advance(
            StagedChunkEnum::Lighting,
            &world_gen,
            &BlockRegistry,
            &LightingEngineConfig::Default,
        );
        let chunk = cache.chunks[4].get_proto_chunk_mut();
        assert_eq!(chunk.light.sky_light.len(), dimension.height as usize / 16);
        assert!(
            chunk.light.sky_light.iter().all(|section| {
                matches!(section, crate::chunk::format::LightContainer::Empty(0))
            })
        );
        assert_eq!(
            chunk.light.block_light[0].get(8, 1, 8),
            Block::LAVA.default_state.luminance
        );
    }

    #[test]
    fn dimensions_taller_than_their_noise_settings_generate_all_sections() {
        for (dimension, terrain_state) in [
            (
                Dimension::THE_NETHER,
                sculith_data::Block::NETHERRACK.default_state.id,
            ),
            (
                Dimension::THE_END,
                sculith_data::Block::END_STONE.default_state.id,
            ),
        ] {
            let seed = Seed(42);
            let block_registry = Arc::new(BlockRegistry);
            let world_gen =
                get_world_gen(seed, dimension.clone(), false, Vec::new(), String::new());

            let chunk = generate_single_chunk(
                &world_gen,
                block_registry.as_ref(),
                0,
                0,
                StagedChunkEnum::Full,
            );
            let Chunk::Level(chunk) = chunk else {
                panic!("full generation must return a level chunk");
            };

            assert_eq!(chunk.section.min_y, dimension.min_y);
            assert_eq!(chunk.section.count, dimension.height as usize / 16);
            assert_eq!(
                chunk.light_engine.lock().unwrap().sky_light.len(),
                chunk.section.count
            );

            let dumped = chunk.section.dump_blocks();
            assert!(dumped.contains(&terrain_state));
            let top_section = &dumped[dumped.len() - 16 * 16 * 16..];
            assert!(top_section.iter().all(|&state| state == BlockStateId::AIR));
        }
    }

    #[test]
    fn generate_chunk_should_return() {
        let dimension = Dimension::OVERWORLD;
        let seed = Seed(42);
        let block_registry = Arc::new(BlockRegistry);
        let world_gen = get_world_gen(seed, dimension, false, Vec::new(), String::new());

        let chunk = generate_single_chunk(
            &world_gen,
            block_registry.as_ref(),
            0,
            0,
            StagedChunkEnum::Full,
        );
        let Chunk::Level(chunk) = chunk else {
            panic!("full generation must return a level chunk");
        };
        let recalculated = chunk.calculate_heightmap();
        let generated = chunk.heightmap.lock().unwrap();
        for x in 0..16 {
            for z in 0..16 {
                for heightmap_type in [
                    ChunkHeightmapType::WorldSurface,
                    ChunkHeightmapType::MotionBlocking,
                    ChunkHeightmapType::MotionBlockingNoLeaves,
                ] {
                    assert_eq!(
                        generated.get(heightmap_type, x, z, chunk.section.min_y),
                        recalculated.get(heightmap_type, x, z, chunk.section.min_y),
                    );
                }
            }
        }
    }

    #[test]
    fn configured_seed_generates_vanilla_ancient_city_chunk() {
        let dimension = Dimension::OVERWORLD;
        let seed = Seed(1_782_124_772_053_846_960);
        let block_registry = Arc::new(BlockRegistry);
        let world_gen = get_world_gen(seed, dimension, false, Vec::new(), String::new());

        let chunk = generate_single_chunk(
            &world_gen,
            block_registry.as_ref(),
            31,
            -12,
            StagedChunkEnum::Features,
        );
        let super::Chunk::Proto(chunk) = chunk else {
            panic!("features stage should return a proto chunk");
        };

        let mut city_blocks = 0;
        let mut jigsaw_blocks = 0;
        for x in 496..512 {
            for z in -192..-176 {
                for y in -64..320 {
                    let block = chunk
                        .get_block_state(&sculith_util::math::vector3::Vector3::new(x, y, z))
                        .to_block_id();
                    if [
                        sculith_data::Block::DEEPSLATE_BRICKS.id,
                        sculith_data::Block::POLISHED_DEEPSLATE.id,
                        sculith_data::Block::REINFORCED_DEEPSLATE.id,
                        sculith_data::Block::SCULK.id,
                    ]
                    .contains(&block)
                    {
                        city_blocks += 1;
                    }
                    if block == sculith_data::Block::JIGSAW.id {
                        jigsaw_blocks += 1;
                    }
                }
            }
        }

        assert!(
            city_blocks > 0,
            "reference chunk contains no Ancient City blocks"
        );
        assert_eq!(jigsaw_blocks, 0, "jigsaw blocks were not replaced");
    }

    #[test]
    fn seed_zero_generates_the_vanilla_pillager_outpost_chunk() {
        let dimension = Dimension::OVERWORLD;
        let seed = Seed(1_782_124_772_053_846_960);
        let block_registry = Arc::new(BlockRegistry);
        let world_gen = get_world_gen(seed, dimension, false, Vec::new(), String::new());

        let chunk = generate_single_chunk_with_radius(
            &world_gen,
            block_registry.as_ref(),
            73,
            -82,
            StagedChunkEnum::Spawn,
            16,
        );
        let super::Chunk::Proto(chunk) = chunk else {
            panic!("spawn stage should return a proto chunk");
        };
        let mut outpost_blocks = 0;
        let mut jigsaw_blocks = 0;
        for x in 1168..1184 {
            for z in -1328..-1312 {
                for y in -64..320 {
                    let block = chunk
                        .get_block_state(&sculith_util::math::vector3::Vector3::new(x, y, z))
                        .to_block_id();
                    if [
                        sculith_data::Block::DARK_OAK_LOG.id,
                        sculith_data::Block::DARK_OAK_PLANKS.id,
                        sculith_data::Block::DARK_OAK_FENCE.id,
                    ]
                    .contains(&block)
                    {
                        outpost_blocks += 1;
                    }
                    if block == sculith_data::Block::JIGSAW.id {
                        jigsaw_blocks += 1;
                    }
                }
            }
        }

        assert!(
            outpost_blocks > 0,
            "reference chunk contains no outpost blocks"
        );
        assert_eq!(jigsaw_blocks, 0, "jigsaw blocks were not replaced");
    }

    #[test]
    fn fixed_seed_generates_vanilla_end_ship_chunk() {
        // Vanilla 26.2 places this seed's ship in chunk (-306, -275).
        let dimension = Dimension::THE_END;
        let seed = Seed(12_345);
        let block_registry = Arc::new(BlockRegistry);
        let world_gen = get_world_gen(seed, dimension, false, Vec::new(), String::new());
        let chunk = generate_single_chunk_with_radius(
            &world_gen,
            block_registry.as_ref(),
            -306,
            -275,
            StagedChunkEnum::Features,
            16,
        );
        let Chunk::Proto(chunk) = chunk else {
            panic!("features stage should return a proto chunk");
        };
        let mut hash = 0xcbf29ce484222325u64;
        let mut non_air = 0;
        for y in 123..=146 {
            for x in -4896..=-4881 {
                for z in -4400..=-4393 {
                    let state =
                        chunk.get_block_state(&sculith_util::math::vector3::Vector3::new(x, y, z));
                    hash ^= u64::from(state.as_u16());
                    hash = hash.wrapping_mul(0x100000001b3);
                    non_air += usize::from(!state.to_state().is_air());
                }
            }
        }
        assert_eq!(non_air, 59);
        // Depends on block state ids, so it moves whenever the registry is renumbered.
        assert_eq!(hash, 0x2616_4d4b_ea29_023f);
        assert!(chunk.pending_block_entities.iter().any(|nbt| {
            nbt.get_string("id") == Some("minecraft:skull")
                && nbt.get_int("x") == Some(-4888)
                && nbt.get_int("y") == Some(131)
                && nbt.get_int("z") == Some(-4399)
        }));
        assert_eq!(
            chunk
                .pending_block_entities
                .iter()
                .filter(
                    |nbt| nbt.get_string("LootTable") == Some("minecraft:chests/end_city_treasure")
                )
                .count(),
            2
        );
    }

    #[test]
    fn pillager_outpost_features_shape_ground_at_vanilla_height() {
        let dimension = Dimension::OVERWORLD;
        let seed = Seed(1_782_124_772_053_846_960);
        let block_registry = Arc::new(BlockRegistry);
        let world_gen = get_world_gen(seed, dimension, false, Vec::new(), String::new());

        let chunk = generate_single_chunk(
            &world_gen,
            block_registry.as_ref(),
            73,
            -82,
            StagedChunkEnum::Features,
        );
        let super::Chunk::Proto(chunk) = chunk else {
            panic!("features stage should return a proto chunk");
        };

        for (x, y, z) in [(1173, 70, -1311), (1173, 70, -1305)] {
            let state = chunk.get_block_state(&sculith_util::math::vector3::Vector3::new(x, y, z));
            assert_eq!(state.to_block_id(), sculith_data::Block::GRASS_BLOCK.id);
        }

        let cage_chunk = generate_single_chunk(
            &world_gen,
            block_registry.as_ref(),
            73,
            -84,
            StagedChunkEnum::Features,
        );
        let super::Chunk::Proto(cage_chunk) = cage_chunk else {
            panic!("features stage should return a proto chunk");
        };
        let state =
            cage_chunk.get_block_state(&sculith_util::math::vector3::Vector3::new(1183, 68, -1330));
        assert_eq!(state.to_block_id(), sculith_data::Block::GRASS_BLOCK.id);
    }
}

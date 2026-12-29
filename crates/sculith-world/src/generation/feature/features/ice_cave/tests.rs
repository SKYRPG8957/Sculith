use super::{cluster::hang_icicle, *};
use crate::generation::{
    generator::{GeneratorInit, VanillaGenerator, WorldGenerator},
    proto_chunk::ProtoChunk,
};
use sculith_data::{
    block_properties::{
        BrittleIceProperties, IcicleProperties, SpeleothemThickness, VerticalDirection,
    },
    dimension::Dimension,
};
use sculith_util::{
    random::{RandomImpl, legacy_rand::LegacyRand},
    world_seed::Seed,
};

const FLOOR: BlockPos = BlockPos::new(8, 32, 8);
const MIDDLE: BlockPos = BlockPos::new(8, 40, 8);
const CEILING: BlockPos = BlockPos::new(8, 48, 8);

fn random() -> RandomGenerator {
    RandomGenerator::Legacy(LegacyRand::from_seed(42))
}

fn cave() -> ProtoChunk {
    let generator = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
        Seed(42),
        Dimension::OVERWORLD,
    )));
    let mut chunk = ProtoChunk::new(0, 0, &generator);
    chunk.flat_biome_map.fill(Biome::ICE_CAVES.id);
    for x in 0..16 {
        for z in 0..16 {
            for y in 22..=32 {
                chunk.set_block_state(x, y, z, Block::PACKED_ICE.default_state);
            }
            chunk.set_block_state(x, 48, z, Block::PACKED_ICE.default_state);
        }
    }
    chunk.snapshot_wg_heightmaps();
    chunk
}

fn count(chunk: &ProtoChunk, block: BlockId) -> usize {
    chunk
        .flat_block_map
        .iter()
        .filter(|id| id.to_block_id() == block)
        .count()
}

#[test]
fn floor_decorations_check_support_and_preserve_occupied_cells() {
    let mut chunk = cave();
    let snow = IceCaveFeature::SnowLayers;
    let crystal = IceCaveFeature::IceCrystals;
    assert!(snow.generate(&mut chunk, &mut random(), FLOOR.up()));
    assert!(!crystal.generate(&mut chunk, &mut random(), FLOOR.up()));
    let layer = state(&chunk, FLOOR.up());
    assert_eq!(layer.to_block_id(), BlockId::SNOW);
    assert_eq!(SnowProperties::from_state_id(layer).layers, 1);
    assert!(crystal.generate(&mut chunk, &mut random(), FLOOR.add(1, 1, 0)));
    let ice = state(&chunk, FLOOR.add(1, 1, 0));
    assert_eq!(ice.to_block_id(), BlockId::ICE_CRYSTAL);
    let props = IceCrystalProperties::from_state_id(ice);
    assert_eq!(props.facing, Facing::Up);
    assert!(!props.waterlogged);
    chunk.set_block_state(7, 32, 8, Block::ICE.default_state);
    assert!(!crystal.generate(&mut chunk, &mut random(), FLOOR.add(-1, 1, 0)));
    assert!(!snow.generate(&mut chunk, &mut random(), FLOOR.add(-1, 1, 0)));
    assert!(!snow.generate(&mut chunk, &mut random(), MIDDLE));
    let mut rng = random();
    chunk.set_block_state(6, 33, 8, Block::CAVE_AIR.default_state);
    assert!(snow.generate(&mut chunk, &mut rng, FLOOR.add(-2, 1, 0)));
    chunk.set_block_state(6, 33, 8, Block::WATER.default_state);
    assert!(!crystal.generate(&mut chunk, &mut rng, FLOOR.add(-2, 1, 0)));
    assert_eq!(
        state(&chunk, FLOOR.add(-2, 1, 0)).to_block_id(),
        BlockId::WATER
    );
    assert_eq!(rng.next_i32(), random().next_i32());
}

#[test]
fn icicle_roots_attach_to_ceiling_and_stop_above_water() {
    let mut chunk = cave();
    chunk.set_block_state(8, 43, 8, Block::WATER.default_state);
    assert!(hang_icicle(&mut chunk, CEILING, 5));
    for (i, thickness) in [
        SpeleothemThickness::Base,
        SpeleothemThickness::Middle,
        SpeleothemThickness::Frustum,
        SpeleothemThickness::Tip,
    ]
    .into_iter()
    .enumerate()
    {
        let segment = state(&chunk, CEILING.down_height(1 + i as i32));
        assert_eq!(segment.to_block_id(), BlockId::ICICLE);
        let props = IcicleProperties::from_state_id(segment);
        assert_eq!(props.attached, i == 0);
        assert_eq!(props.thickness, thickness);
        assert_eq!(props.vertical_direction, VerticalDirection::Down);
        assert!(!props.waterlogged);
    }
    assert!(IceCaveFeature::IcicleCluster.generate(&mut chunk, &mut random(), MIDDLE));
    assert_eq!(
        state(&chunk, CEILING.down_height(5)),
        Block::WATER.default_state.id
    );
    assert!(air(&chunk, FLOOR.up()));
}

#[test]
fn cluster_includes_the_unused_floor_and_merge_rolls() {
    let mut chunk = cave();
    let mut rng = random();
    assert!(IceCaveFeature::IcicleCluster.generate(&mut chunk, &mut rng, MIDDLE));
    assert_eq!(count(&chunk, BlockId::ICICLE), 40);
    assert_eq!(
        (2..=14)
            .flat_map(|x| (2..=14).map(move |z| (x, z)))
            .filter(
                |&(x, z)| state(&chunk, BlockPos::new(x, 47, z)).to_block_id() == BlockId::ICICLE
            )
            .count(),
        14
    );
    assert_eq!(rng.next_i32(), -741_703_259);
}

#[test]
fn large_icicle_uses_curved_profiles_without_replacing_its_anchors() {
    let mut chunk = cave();
    let spire = IceCaveFeature::LargeIcicle;
    let mut rng = random();
    for block in [Block::AIR.default_state, Block::GRAVEL.default_state] {
        chunk.set_block_state(8, 48, 8, block);
        assert!(!spire.generate(&mut chunk, &mut rng, MIDDLE));
    }
    assert_eq!(rng.next_i32(), random().next_i32());

    chunk.set_block_state(8, 48, 8, Block::CALCITE.default_state);
    chunk.set_block_state(9, 48, 8, Block::DIAMOND_ORE.default_state);
    chunk.set_block_state(8, 40, 8, Block::WATER.default_state);
    let before = count(&chunk, BlockId::PACKED_ICE);
    let mut rng = random();
    assert!(spire.generate(&mut chunk, &mut rng, MIDDLE));
    for pos in [CEILING.down(), MIDDLE, FLOOR.up()] {
        assert_eq!(state(&chunk, pos).to_block_id(), BlockId::PACKED_ICE);
    }
    assert_eq!(state(&chunk, CEILING).to_block_id(), BlockId::CALCITE);
    assert_eq!(
        state(&chunk, CEILING.add(1, 0, 0)).to_block_id(),
        BlockId::DIAMOND_ORE
    );
    assert_eq!(count(&chunk, BlockId::PACKED_ICE) - before, 137);
    assert_eq!(rng.next_i32(), 160_514_285);
}

#[test]
fn wind_offsets_opposite_tips_with_floor_rounding() {
    let mut chunk = cave();
    let before = count(&chunk, BlockId::PACKED_ICE);
    let mut rng = RandomGenerator::Legacy(LegacyRand::from_seed(3));
    assert!(IceCaveFeature::LargeIcicle.generate(&mut chunk, &mut rng, MIDDLE));
    assert_eq!(count(&chunk, BlockId::PACKED_ICE) - before, 21);
    for tip in [BlockPos::new(8, 45, 7), BlockPos::new(6, 34, 8)] {
        assert_eq!(state(&chunk, tip).to_block_id(), BlockId::PACKED_ICE);
    }
    assert!(air(&chunk, BlockPos::new(8, 45, 8)));
    assert!(air(&chunk, BlockPos::new(9, 34, 8)));
    assert_eq!(rng.next_i32(), 1_116_722_151);
}

#[test]
fn crevasse_is_repeatable_and_sealed_below_fresh_brittle_ice() {
    assert!(
        tag::Block::MINECRAFT_ICE_CREVASSE_REPLACEABLES
            .1
            .iter()
            .all(|id| tag::Block::MINECRAFT_BLOCKS_FLUID_FLOW.1.contains(id))
    );
    let mut first = cave();
    let mut second = cave();
    for chunk in [&mut first, &mut second] {
        let mut rng = random();
        assert!(IceCaveFeature::IceCrevasse.generate(chunk, &mut rng, FLOOR));
        assert_eq!(rng.next_i32(), 942_853_202);
    }
    assert!(first.flat_block_map.iter().eq(second.flat_block_map.iter()));
    assert_eq!(count(&first, BlockId::BRITTLE_ICE), 50);
    assert_eq!(count(&first, BlockId::WATER), 48);
    let cap = state(&first, FLOOR);
    assert_eq!(cap.to_block_id(), BlockId::BRITTLE_ICE);
    assert_eq!(BrittleIceProperties::from_state_id(cap).age, 0);
    let mut water = 0;
    for i in 1..=10 {
        let p = FLOOR.down_height(i);
        if state(&first, p).to_block_id() == BlockId::WATER {
            water += 1;
            for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                assert!(!air(&first, p.add(x, 0, z)));
            }
        }
    }
    assert_eq!(water, 2);
    assert_eq!(state(&first, FLOOR.down()).to_block_id(), BlockId::AIR);
    assert_eq!(
        state(&first, FLOOR.down_height(4)).to_block_id(),
        BlockId::WATER
    );
    assert_eq!(
        state(&first, FLOOR.down_height(10)).to_block_id(),
        BlockId::PACKED_ICE
    );
}

#[test]
fn wet_edges_and_bottom_are_sealed_with_the_surface_material() {
    let mut chunk = cave();
    chunk.set_block_state(11, 28, 7, Block::CAVE_AIR.default_state);
    chunk.set_block_state(10, 32, 7, Block::CALCITE.default_state);
    chunk.set_block_state(8, 26, 8, Block::AIR.default_state);
    assert!(IceCaveFeature::IceCrevasse.generate(&mut chunk, &mut random(), FLOOR));
    for (wet, wall, material) in [
        (
            BlockPos::new(10, 28, 7),
            BlockPos::new(11, 28, 7),
            BlockId::CALCITE,
        ),
        (
            BlockPos::new(8, 27, 8),
            BlockPos::new(8, 26, 8),
            BlockId::PACKED_ICE,
        ),
    ] {
        assert_eq!(state(&chunk, wet).to_block_id(), BlockId::WATER);
        assert_eq!(state(&chunk, wall).to_block_id(), material);
    }
}

#[test]
fn protected_substrate_and_side_liquid_stop_individual_columns() {
    for block in [Block::CHEST.default_state, Block::GRAVEL.default_state] {
        let mut chunk = cave();
        chunk.set_block_state(8, 31, 8, block);
        assert!(IceCaveFeature::IceCrevasse.generate(&mut chunk, &mut random(), FLOOR));
        assert_eq!(state(&chunk, FLOOR.down()), block.id);
        assert_eq!(
            state(&chunk, FLOOR.down_height(2)).to_block_id(),
            BlockId::PACKED_ICE
        );
    }
    let mut chunk = cave();
    chunk.set_block_state(9, 31, 8, Block::LAVA.default_state);
    assert!(IceCaveFeature::IceCrevasse.generate(&mut chunk, &mut random(), FLOOR));
    assert_eq!(
        state(&chunk, FLOOR.add(1, -1, 0)).to_block_id(),
        BlockId::LAVA
    );
    assert_eq!(
        state(&chunk, FLOOR.down()).to_block_id(),
        BlockId::PACKED_ICE
    );
}

#[test]
fn cliff_at_the_origin_or_an_unsealed_pool_never_partially_carves() {
    for cliff in [false, true] {
        let mut chunk = cave();
        if cliff {
            for y in 33..=34 {
                chunk.set_block_state(9, y, 8, Block::PACKED_ICE.default_state);
            }
        } else {
            chunk.set_block_state(11, 28, 7, Block::LAVA.default_state);
        }
        let before = chunk.flat_block_map.clone();
        assert!(!IceCaveFeature::IceCrevasse.generate(&mut chunk, &mut random(), FLOOR));
        assert!(before.iter().eq(chunk.flat_block_map.iter()));
    }
}

#[test]
fn cluster_checks_the_biome_only_at_the_origin_and_still_requires_packed_ice() {
    let mut split = cave();
    let mut whole = cave();
    let boundary = split.local_biome_pos_to_biome_index(2, 0, 0);
    split.flat_biome_map[boundary..].fill(Biome::PLAINS.id);
    let origin = BlockPos::new(5, 40, 8);
    for chunk in [&mut split, &mut whole] {
        for x in 10..16 {
            for z in 0..16 {
                chunk.set_block_state(x, 48, z, Block::DIRT.default_state);
            }
        }
        assert!(IceCaveFeature::IcicleCluster.generate(chunk, &mut random(), origin));
        for x in 10..16 {
            for z in 0..16 {
                assert!(air(chunk, BlockPos::new(x, 47, z)));
            }
        }
    }
    assert!(whole.flat_block_map.iter().eq(split.flat_block_map.iter()));
}

#[test]
fn missing_neighbours_and_other_biomes_do_not_consume_random_or_change_terrain() {
    let mut chunk = cave();
    let mut rng = random();
    let before = chunk.flat_block_map.clone();
    assert!(!IceCaveFeature::IceCrystals.generate(&mut chunk, &mut rng, BlockPos::new(-1, 33, 8)));
    chunk.flat_biome_map.fill(Biome::PLAINS.id);
    for (feature, pos) in [
        (IceCaveFeature::LargeIcicle, MIDDLE),
        (IceCaveFeature::IcicleCluster, MIDDLE),
        (IceCaveFeature::IceCrevasse, FLOOR),
        (IceCaveFeature::SnowLayers, FLOOR.up()),
        (IceCaveFeature::IceCrystals, FLOOR.up()),
    ] {
        assert!(!feature.generate(&mut chunk, &mut rng, pos));
    }
    assert_eq!(rng.next_i32(), random().next_i32());
    assert!(before.iter().eq(chunk.flat_block_map.iter()));
}

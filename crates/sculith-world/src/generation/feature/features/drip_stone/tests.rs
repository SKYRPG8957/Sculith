use super::*;
use crate::generation::{
    feature::{
        configured_features::{CONFIGURED_FEATURES, ConfiguredFeature},
        placed_features::Feature,
    },
    generator::{GeneratorInit, VanillaGenerator, WorldGenerator},
    proto_chunk::ProtoChunk,
};
use sculith_data::{configured_feature::ConfiguredFeature as FeatureName, dimension::Dimension};
use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

const ORIGIN: BlockPos = BlockPos::new(8, 32, 8);

fn random(seed: u64) -> RandomGenerator {
    RandomGenerator::Legacy(LegacyRand::from_seed(seed))
}

fn empty_chunk() -> ProtoChunk {
    let generator = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
        Seed(0),
        Dimension::OVERWORLD,
    )));
    ProtoChunk::new(0, 0, &generator)
}

#[test]
fn solid_origin_preserves_stone_and_random_stream() -> Result<(), &'static str> {
    let mut chunk = empty_chunk();
    chunk.set_block_state(8, 32, 8, Block::TUFF.default_state);
    for name in [
        FeatureName::DripstoneCluster,
        FeatureName::SulfurSpikeCluster,
        FeatureName::LargeDripstone,
    ] {
        let mut rng = random(42);
        let placed = match CONFIGURED_FEATURES.get(&name) {
            Some(ConfiguredFeature::DripstoneCluster(feature)) => {
                feature.generate(&mut chunk, &mut rng, ORIGIN)
            }
            Some(ConfiguredFeature::LargeDripstone(feature)) => {
                feature.generate(&mut chunk, &mut rng, ORIGIN)
            }
            _ => return Err("missing speleothem feature"),
        };
        assert!(!placed);
        assert_eq!(block(&chunk, ORIGIN), BlockId::TUFF);
        assert_eq!(rng.next_i32(), random(42).next_i32());
    }
    Ok(())
}

#[test]
fn scan_counts_origin_and_stops_at_an_unsupported_wall() {
    let mut chunk = empty_chunk();
    chunk.set_block_state(8, 20, 8, Block::STONE.default_state);
    chunk.set_block_state(8, 35, 8, Block::WATER.default_state);
    chunk.set_block_state(8, 38, 8, Block::GOLD_ORE.default_state);
    chunk.set_block_state(8, 39, 8, Block::STONE.default_state);
    assert!(scan(&chunk, ORIGIN, 12, |id| id == BlockId::STONE).is_none());
    assert_eq!(
        scan(&chunk, ORIGIN, 13, |id| id == BlockId::STONE).and_then(|c| c.floor),
        Some(20)
    );
    assert_eq!(
        scan(&chunk, ORIGIN, 12, |_| true).and_then(|c| c.ceiling),
        Some(38)
    );
}

#[test]
fn seeded_cluster_splits_merged_tips_above_a_waterlogged_pool() -> Result<(), &'static str> {
    let Some(ConfiguredFeature::DripstoneCluster(feature)) =
        CONFIGURED_FEATURES.get(&FeatureName::DripstoneCluster)
    else {
        return Err("missing dripstone cluster");
    };
    let mut chunk = empty_chunk();
    // Only the central column can be scanned. Adjacent walls seal the pool.
    for x in 0..16 {
        for z in 0..16 {
            if (x, z) != (8, 8) {
                chunk.set_block_state(x, 32, z, Block::STONE.default_state);
            }
            chunk.set_block_state(x, 30, z, Block::STONE.default_state);
        }
    }
    for y in (25..30).chain(35..=37) {
        chunk.set_block_state(8, y, 8, Block::STONE.default_state);
    }
    let mut rng = random(51);
    assert!(feature.generate(&mut chunk, &mut rng, ORIGIN));
    assert_eq!(rng.next_i32() as u32, 0xd7b6_f443);
    for y in (26..=29).chain(35..=36) {
        assert_eq!(
            block(&chunk, BlockPos::new(8, y, 8)),
            BlockId::DRIPSTONE_BLOCK
        );
    }
    for y in [25, 37] {
        assert_eq!(block(&chunk, BlockPos::new(8, y, 8)), BlockId::STONE);
    }
    for (y, direction, thickness) in [
        (30, VerticalDirection::Up, SpeleothemThickness::Frustum),
        (31, VerticalDirection::Up, SpeleothemThickness::TipMerge),
        (32, VerticalDirection::Down, SpeleothemThickness::TipMerge),
        (33, VerticalDirection::Down, SpeleothemThickness::Frustum),
        (34, VerticalDirection::Down, SpeleothemThickness::Base),
    ] {
        let state = chunk.get_block_state(&BlockPos::new(8, y, 8).0);
        assert_eq!(state.to_block_id(), BlockId::POINTED_DRIPSTONE);
        let properties = PointedDripstoneLikeProperties::from_state_id(state);
        assert_eq!(properties.thickness, thickness);
        assert_eq!(properties.vertical_direction, direction);
        assert_eq!(properties.waterlogged, y == 30);
    }
    Ok(())
}

#[test]
fn sulfur_features_use_their_own_supports_and_spikes() -> Result<(), &'static str> {
    let Some(ConfiguredFeature::DripstoneCluster(cluster)) =
        CONFIGURED_FEATURES.get(&FeatureName::SulfurSpikeCluster)
    else {
        return Err("missing sulfur cluster");
    };
    assert!(cluster.material.base.supports(BlockId::CINNABAR));
    assert!(!cluster.material.base.supports(BlockId::STONE));
    assert_eq!(cluster.material.pointed.id, BlockId::SULFUR_SPIKE);
    let Some(ConfiguredFeature::SimpleRandomSelector(selector)) =
        CONFIGURED_FEATURES.get(&FeatureName::SulfurSpike)
    else {
        return Err("missing sulfur spike selector");
    };
    assert_eq!(selector.features.len(), 2);
    for placed in &selector.features {
        let Feature::Inlined(feature) = &placed.feature else {
            return Err("missing inline feature");
        };
        let ConfiguredFeature::PointedDripstone(feature) = feature.as_ref() else {
            return Err("missing spike feature");
        };
        let mut chunk = empty_chunk();
        chunk.set_block_state(8, 31, 8, Block::STONE.default_state);
        assert!(!feature.generate(&mut chunk, &mut random(1), ORIGIN));
        chunk.set_block_state(8, 31, 8, Block::CINNABAR.default_state);
        assert!(feature.generate(&mut chunk, &mut random(1), ORIGIN));
        assert_eq!(block(&chunk, ORIGIN.down()), BlockId::SULFUR);
        assert_eq!(block(&chunk, ORIGIN), BlockId::SULFUR_SPIKE);
    }
    Ok(())
}

#[test]
fn large_spires_find_both_roots_and_preserve_the_walls() -> Result<(), &'static str> {
    let Some(ConfiguredFeature::LargeDripstone(feature)) =
        CONFIGURED_FEATURES.get(&FeatureName::LargeDripstone)
    else {
        return Err("missing large dripstone");
    };
    let mut chunk = empty_chunk();
    for x in 0..16 {
        for z in 0..16 {
            chunk.set_block_state(x, 25, z, Block::STONE.default_state);
            chunk.set_block_state(x, 36, z, Block::STONE.default_state);
        }
    }
    // The FEATURES stage reads the heightmap captured at the end of terrain.
    chunk.snapshot_wg_heightmaps();
    let mut rng = random(0);
    assert!(feature.generate(&mut chunk, &mut rng, ORIGIN));
    assert_eq!(rng.next_i32() as u32, 0xd13a_61a0);
    let mut count = 0;
    for x in 0..16 {
        for z in 0..16 {
            for y in [25, 36] {
                assert_eq!(block(&chunk, BlockPos::new(x, y, z)), BlockId::STONE);
            }
            for y in 26..36 {
                if block(&chunk, BlockPos::new(x, y, z)) == BlockId::DRIPSTONE_BLOCK {
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 35);
    for y in [26, 30, 34, 35] {
        assert_eq!(
            block(&chunk, BlockPos::new(8, y, 8)),
            BlockId::DRIPSTONE_BLOCK
        );
    }
    Ok(())
}

#[test]
fn cluster_spare_sets_the_first_underwater_tip_after_reseed() -> Result<(), &'static str> {
    use crate::generation::{
        feature::placed_features::PLACED_FEATURES, feature_order::select_features,
        proto_chunk_test::stage_parity::TestBlockRegistry,
    };
    use sculith_data::{chunk::Biome, placed_feature::PlacedFeature};
    use sculith_util::random::worldgen_random::DecorationRandom;

    let Some(ConfiguredFeature::DripstoneCluster(cluster)) =
        CONFIGURED_FEATURES.get(&FeatureName::DripstoneCluster)
    else {
        return Err("missing dripstone cluster");
    };
    let name = PlacedFeature::PointedDripstone;
    let placed = PLACED_FEATURES
        .get(&name)
        .ok_or("missing pointed placement")?;
    let selector = CONFIGURED_FEATURES
        .get(&FeatureName::PointedDripstone)
        .ok_or("missing pointed selector")?;
    let order = select_features(&[Biome::DRIPSTONE_CAVES.id], 7);
    let index = |key| {
        order
            .iter()
            .find_map(|&(i, feature)| (feature == key).then_some(i))
            .ok_or("missing dripstone decoration index")
    };

    // Use the seed of (512, -511) on a synthetic local column. With no
    // walls, only wetness samples a normal, leaving its partner for X.
    let mut chunk = empty_chunk();
    chunk.flat_biome_map.fill(Biome::DRIPSTONE_CAVES.id);
    let mut decoration = DecorationRandom::new(0, 512 << 4, -511 << 4);
    let rng = decoration.for_feature(index(PlacedFeature::DripstoneCluster)?, 7);
    assert!(cluster.generate(&mut chunk, rng, ORIGIN));

    chunk.set_block_state(5, 2, 3, Block::STONE.default_state);
    for y in -1..=1 {
        chunk.set_block_state(5, y, 3, Block::WATER.default_state);
    }
    let rng = decoration.for_feature(index(name)?, 7);
    let min_y = chunk.generation_bottom_y();
    let height = chunk.generation_height();
    let mut pos = BlockPos::new(0, i32::from(min_y), 0);
    for modifier in &placed.placement {
        pos = modifier
            .get_positions(&chunk, &TestBlockRegistry, min_y, height, name, rng, pos)
            .next()
            .ok_or("missing first candidate")?;
    }
    // A fresh wrapper would send the first attempt outside the chunk to (-1, -1, 6).
    assert_eq!(pos, BlockPos::new(5, -1, 3));
    assert!(selector.generate(
        &mut chunk,
        &TestBlockRegistry,
        min_y,
        height,
        name,
        rng,
        pos
    ));
    assert_eq!(
        block(&chunk, BlockPos::new(5, 2, 3)),
        BlockId::DRIPSTONE_BLOCK
    );
    let tip = chunk.get_block_state(&BlockPos::new(5, 1, 3).0);
    assert_eq!(tip.to_block_id(), BlockId::POINTED_DRIPSTONE);
    let properties = PointedDripstoneLikeProperties::from_state_id(tip);
    assert_eq!(properties.vertical_direction, VerticalDirection::Down);
    assert_eq!(properties.thickness, SpeleothemThickness::Tip);
    assert!(properties.waterlogged);
    assert_eq!(rng.next_i32() as u32, 0x2f08_ca16);
    Ok(())
}

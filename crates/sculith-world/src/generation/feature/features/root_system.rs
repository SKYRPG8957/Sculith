use sculith_data::{
    Block, BlockDirection,
    block_properties::is_air,
    tag::{self, Taggable},
};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::block_predicate::BlockPredicate;
use crate::generation::block_state_provider::BlockStateProvider;
use crate::generation::proto_chunk::GenerationCache;
use crate::world::WorldPortalExt;

pub struct RootSystemFeature {
    pub feature: Box<crate::generation::feature::placed_features::PlacedFeature>,
    pub required_vertical_space_for_tree: i32,
    pub level_test_distance: i32,
    pub max_level_deviation: i32,
    pub root_radius: i32,
    pub root_replaceable: BlockPredicate,
    pub root_state_provider: BlockStateProvider,
    pub root_placement_attempts: i32,
    pub root_column_max_height: i32,
    pub hanging_root_radius: i32,
    pub hanging_roots_vertical_span: i32,
    pub hanging_root_state_provider: BlockStateProvider,
    pub hanging_root_placement_attempts: i32,
    pub allowed_vertical_water_for_tree: i32,
    pub allowed_tree_position: BlockPredicate,
}

impl RootSystemFeature {
    #[allow(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        min_y: i8,
        height: u16,
        feature_name: sculith_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if !chunk.is_air(&pos.0) {
            return false;
        }

        let mut working_pos = pos;
        if self.place_dirt_and_tree(
            chunk,
            block_registry,
            min_y,
            height,
            feature_name,
            random,
            &mut working_pos,
            pos,
        ) {
            self.place_roots(chunk, block_registry, random, pos);
        }

        true
    }

    fn space_for_tree<T: GenerationCache>(&self, chunk: &T, pos: BlockPos) -> bool {
        for i in 1..=self.required_vertical_space_for_tree {
            let above = pos.add(0, i, 0).0;
            // The water limit includes the candidate cell itself.
            if !chunk.is_air(&above)
                && (i >= self.allowed_vertical_water_for_tree
                    || !chunk
                        .get_fluid_and_fluid_state(&above)
                        .0
                        .has_tag(&tag::Fluid::MINECRAFT_WATER))
            {
                return false;
            }
        }

        let distance = self.level_test_distance;
        if distance > 0 {
            // A lower probe needs only non-air (even water). The upper one
            // must be clear. Read world positions across chunk boundaries.
            let air_at =
                |x, y, z| is_air(GenerationCache::get_block_state(chunk, &pos.add(x, y, z).0));
            let deviation = self.max_level_deviation;
            for (x, z) in [(0, distance), (-distance, 0), (0, -distance), (distance, 0)] {
                if air_at(x, -deviation, z) || !air_at(x, deviation, z) {
                    return false;
                }
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn place_dirt_and_tree<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        min_y: i8,
        height: u16,
        feature_name: sculith_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        working_pos: &mut BlockPos,
        pos: BlockPos,
    ) -> bool {
        for y in 0..self.root_column_max_height {
            *working_pos = working_pos.up();
            if chunk.top_block_height_exclusive(working_pos.0.x, working_pos.0.z) < working_pos.0.y
            {
                return false;
            }

            if self
                .allowed_tree_position
                .test(block_registry, chunk, working_pos)
                && self.space_for_tree(chunk, *working_pos)
            {
                let below_pos = working_pos.down();
                let below_state = GenerationCache::get_block_state(chunk, &below_pos.0);
                if below_state.to_block_id() == Block::LAVA.id || !below_state.to_state().is_solid()
                {
                    return false;
                }

                if self.feature.generate(
                    chunk,
                    block_registry,
                    min_y,
                    height,
                    feature_name,
                    random,
                    *working_pos,
                ) {
                    self.place_dirt(chunk, block_registry, random, pos, pos.0.y + y);
                    return true;
                }
            }
        }

        false
    }

    fn place_dirt<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        origin: BlockPos,
        target_height: i32,
    ) {
        let origin_x = origin.0.x;
        let origin_z = origin.0.z;

        for y in origin.0.y..target_height {
            self.place_rooted_dirt(
                chunk,
                block_registry,
                random,
                origin_x,
                origin_z,
                BlockPos::new(origin_x, y, origin_z),
            );
        }
    }

    fn place_rooted_dirt<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        origin_x: i32,
        origin_z: i32,
        mut working_pos: BlockPos,
    ) {
        let root_radius = self.root_radius.max(1);

        for _ in 0..self.root_placement_attempts {
            working_pos = working_pos.add(
                random.next_bounded_i32(root_radius) - random.next_bounded_i32(root_radius),
                0,
                random.next_bounded_i32(root_radius) - random.next_bounded_i32(root_radius),
            );

            if self
                .root_replaceable
                .test(block_registry, chunk, &working_pos)
            {
                chunk.set_block_state(
                    &working_pos.0,
                    self.root_state_provider
                        .get(random, working_pos, chunk, block_registry),
                );
            }

            working_pos.0.x = origin_x;
            working_pos.0.z = origin_z;
        }
    }

    fn place_roots<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) {
        let root_radius = self.hanging_root_radius.max(1);
        let vertical_span = self.hanging_roots_vertical_span.max(1);

        for _ in 0..self.hanging_root_placement_attempts {
            let working_pos = pos.add(
                random.next_bounded_i32(root_radius) - random.next_bounded_i32(root_radius),
                random.next_bounded_i32(vertical_span) - random.next_bounded_i32(vertical_span),
                random.next_bounded_i32(root_radius) - random.next_bounded_i32(root_radius),
            );

            if chunk.is_air(&working_pos.0) {
                let above = working_pos.up();
                let above_state = GenerationCache::get_block_state(chunk, &above.0);
                if above_state.to_state().is_side_solid(BlockDirection::Down) {
                    chunk.set_block_state(
                        &working_pos.0,
                        self.hanging_root_state_provider.get(
                            random,
                            working_pos,
                            chunk,
                            block_registry,
                        ),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProtoChunk,
        chunk_system::{chunk_state::Chunk, generation_cache::Cache},
        generation::{
            feature::configured_features::{CONFIGURED_FEATURES, ConfiguredFeature},
            get_world_gen,
            proto_chunk_test::stage_parity::TestBlockRegistry,
        },
    };
    use sculith_data::{
        configured_feature::ConfiguredFeature as FeatureName, dimension::Dimension,
        placed_feature::PlacedFeature as PlacementName,
    };
    use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    fn root(name: FeatureName) -> Result<&'static RootSystemFeature, &'static str> {
        let Some(ConfiguredFeature::RootSystem(feature)) = CONFIGURED_FEATURES.get(&name) else {
            return Err("missing root feature");
        };
        Ok(feature)
    }

    #[test]
    fn sulfur_checks_all_four_height_bands_before_placing_the_spring() -> Result<(), &'static str> {
        let spring = root(FeatureName::RootedSulfurSpring)?;
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            true,
            Vec::new(),
            String::new(),
        );
        let mut cache = Cache::new(-1, -1, 3);
        for x in -1..=1 {
            for z in -1..=1 {
                cache
                    .chunks
                    .push(Chunk::Proto(Box::new(ProtoChunk::new(x, z, &world))));
            }
        }
        let pos = BlockPos::new(8, 32, 8);
        for x in -8..=8 {
            for z in -8..=8 {
                for y in -2..=-1 {
                    cache.set_block_state(&pos.add(x, y, z).0, Block::STONE.default_state);
                }
            }
        }
        for (x, z) in [(-8, 0), (8, 0), (0, -8), (0, 8)] {
            let low = pos.add(x, -2, z).0;
            let high = pos.add(x, 2, z).0;
            cache.set_block_state(&low, Block::CAVE_AIR.default_state);
            assert!(!spring.space_for_tree(&cache, pos));
            cache.set_block_state(&low, Block::WATER.default_state);
            cache.set_block_state(&high, Block::WATER.default_state);
            assert!(!spring.space_for_tree(&cache, pos));
            cache.set_block_state(&high, Block::CAVE_AIR.default_state);
            assert!(spring.space_for_tree(&cache, pos));
            cache.set_block_state(&low, Block::STONE.default_state);
        }

        cache.set_block_state(&pos.up().0, Block::WATER.default_state);
        assert!(!spring.space_for_tree(&cache, pos));
        cache.set_block_state(&pos.up().0, Block::CAVE_AIR.default_state);

        // A lower slab is solid despite lacking a sturdy upper face.
        cache.set_block_state(&pos.down().0, Block::STONE_SLAB.default_state);
        // The root feature itself succeeds on an air origin even when its
        // nested feature is skipped. Check the generated blocks and RNG.
        let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(13));
        let mut expected = RandomGenerator::Legacy(LegacyRand::from_seed(13));
        let min_y = cache.get_center_chunk().generation_bottom_y();
        let height = cache.get_center_chunk().generation_height();
        for (upper, placed) in [
            (Block::STONE.default_state, false),
            (Block::AIR.default_state, true),
        ] {
            cache.set_block_state(&pos.add(8, 2, 0).0, upper);
            assert!(spring.generate(
                &mut cache,
                &TestBlockRegistry,
                min_y,
                height,
                PlacementName::RootedSulfurSpring,
                &mut random,
                pos.add(0, -3, 0)
            ));
            assert_eq!(
                cache
                    .get_center_chunk()
                    .flat_block_map
                    .iter()
                    .any(|state| state.to_block_id() == Block::POTENT_SULFUR.id),
                placed
            );
            assert_eq!(random.next_i64() != expected.next_i64(), placed);
        }
        Ok(())
    }

    #[test]
    fn azalea_skips_level_checks_but_limits_water_in_the_vertical_space() -> Result<(), &'static str>
    {
        let azalea = root(FeatureName::RootedAzaleaTree)?;
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            true,
            Vec::new(),
            String::new(),
        );
        let mut chunk = ProtoChunk::new(0, 0, &world);
        let pos = BlockPos::new(8, 32, 8);
        chunk.set_block_state(8, 33, 8, Block::CAVE_AIR.default_state);
        assert!(azalea.space_for_tree(&chunk, pos));
        chunk.set_block_state(8, 33, 8, Block::SEAGRASS.default_state);
        assert!(azalea.space_for_tree(&chunk, pos));
        chunk.set_block_state(8, 34, 8, Block::WATER.default_state);
        assert!(!azalea.space_for_tree(&chunk, pos));
        Ok(())
    }
}

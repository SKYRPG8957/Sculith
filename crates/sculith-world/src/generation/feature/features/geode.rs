use std::collections::{HashMap, HashSet};

use sculith_data::{Block, BlockDirection, BlockId, BlockState, BlockStateId, tag::Taggable};
use sculith_util::{
    math::{int_provider::IntProvider, position::BlockPos},
    random::{RandomGenerator, legacy_rand::LegacyRand},
};

use crate::generation::feature::features::spring_feature::BlockWrapper;
use crate::{
    block::BlockStateCodec, generation::proto_chunk::GenerationCache, world::WorldPortalExt,
};
use sculith_util::random::RandomImpl;
use std::cmp::Ordering;

/// Minimal wrapper around the perlin sampler used for geode generation, to avoid exposing the entire noise module to this file.
struct NormalNoise(crate::generation::noise::perlin::DoublePerlinNoiseSampler);

impl NormalNoise {
    fn create(world_seed: u64) -> Self {
        // Octave splitters draw from a separate world-seeded legacy source.
        // The decoration stream must continue directly with the crack roll.
        Self(
            crate::generation::noise::perlin::DoublePerlinNoiseSampler::new(
                &mut LegacyRand::from_seed(world_seed),
                -4,
                &[1.0],
                false,
            ),
        )
    }

    #[inline]
    fn get_value(&self, x: f64, y: f64, z: f64) -> f64 {
        f64::from(self.0.sample(x, y, z))
    }
}

pub struct GeodeFeature {
    /* Block settings */
    pub filling_provider: crate::generation::block_state_provider::BlockStateProvider,
    pub inner_layer_provider: crate::generation::block_state_provider::BlockStateProvider,
    pub alternate_inner_layer_provider: crate::generation::block_state_provider::BlockStateProvider,
    pub middle_layer_provider: crate::generation::block_state_provider::BlockStateProvider,
    pub outer_layer_provider: crate::generation::block_state_provider::BlockStateProvider,
    pub inner_placements: Vec<BlockStateCodec>,
    pub cannot_replace: BlockWrapper,
    pub invalid_blocks: BlockWrapper,
    /* Layer settings */
    pub filling: f64,
    pub inner_layer: f64,
    pub middle_layer: f64,
    pub outer_layer: f64,
    /* Crack settings */
    pub generate_crack_chance: f64,
    pub base_crack_size: f64,
    pub crack_point_offset: i32,
    /* Other */
    pub use_potential_placements_chance: f64,
    pub use_alternate_layer0_chance: f64,
    pub placements_require_layer0_alternate: bool,
    pub outer_wall_distance: IntProvider,
    pub distribution_points: IntProvider,
    pub point_offset: IntProvider,
    pub min_gen_offset: i32,
    pub max_gen_offset: i32,
    pub noise_multiplier: f64,
    pub invalid_blocks_threshold: i32,
}

impl GeodeFeature {
    fn resolve_blocks(blocks: &BlockWrapper) -> HashSet<BlockId> {
        let names = match blocks {
            BlockWrapper::Single(name) => std::slice::from_ref(name),
            BlockWrapper::Multi(names) => names.as_slice(),
        };
        let mut ids = HashSet::new();
        for name in names {
            if name.starts_with('#') {
                if let Some(entries) = Block::get_tag_values(name) {
                    ids.extend(
                        entries
                            .iter()
                            .filter_map(|key| Block::from_name(key).map(|b| b.id)),
                    );
                }
            } else if let Some(block) = Block::from_name(name) {
                ids.insert(block.id);
            }
        }
        ids
    }

    fn safe_set_block<T: GenerationCache>(
        chunk: &mut T,
        pos: BlockPos,
        state: &'static BlockState,
        can_replace: &dyn Fn(&BlockState) -> bool,
    ) {
        let existing = GenerationCache::get_block_state(chunk, &pos.0).to_state();
        if can_replace(existing) {
            chunk.set_block_state(&pos.0, state);
        }
    }

    fn has_property(codec: &BlockStateCodec, property: sculith_data::PropertyKey) -> bool {
        let state = codec.get_state();
        // Obtain the block corresponding to this state id
        let block = Block::from_state_id(state.id);
        block
            .properties(state.id)
            .is_some_and(|props| props.to_props().iter().any(|p| p.key() == property))
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_lines)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        block_registry: &dyn WorldPortalExt,
        _min_y: i8,
        _height: u16,
        _feature_name: sculith_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let origin = pos;
        let num_points = self.distribution_points.get(random);
        let noise = NormalNoise::create(block_registry.generation_seed());
        let invalid_raw_ids = Self::resolve_blocks(&self.invalid_blocks);
        let cannot_replace_raw_ids = Self::resolve_blocks(&self.cannot_replace);

        let mut points: Vec<(BlockPos, i32)> = Vec::with_capacity(num_points as usize);
        let mut crack_points: Vec<BlockPos> = Vec::new();
        let crack_size_adjustment = num_points as f64 / (self.outer_wall_distance.get_max() as f64);
        let inner_air = 1.0 / self.filling.sqrt();
        let innermost_block_layer = 1.0 / (self.inner_layer + crack_size_adjustment).sqrt();
        let inner_crust = 1.0 / (self.middle_layer + crack_size_adjustment).sqrt();
        let outer_crust = 1.0 / (self.outer_layer + crack_size_adjustment).sqrt();
        let crack_size = 1.0
            / (self.base_crack_size
                + random.next_f64() / 2.0
                + if num_points > 3 {
                    crack_size_adjustment
                } else {
                    0.0
                })
            .sqrt();
        let should_generate_crack = f64::from(random.next_f32()) < self.generate_crack_chance;
        let mut num_invalid_points = 0;

        // Sample distribution points; bail out early if too many fall into invalid blocks
        for _ in 0..num_points {
            let x = self.outer_wall_distance.get(random);
            let y = self.outer_wall_distance.get(random);
            let z = self.outer_wall_distance.get(random);
            let p = origin.add(x, y, z);
            let raw = GenerationCache::get_block_state(chunk, &p.0);
            let state = raw.to_state();

            // Check against precomputed invalid raw ids
            let raw_id = raw.to_block_id();
            if state.is_air() || invalid_raw_ids.contains(&raw_id) {
                num_invalid_points += 1;
                if num_invalid_points > self.invalid_blocks_threshold {
                    return false;
                }
            }
            let offset = self.point_offset.get(random);
            points.push((p, offset));
        }

        if should_generate_crack {
            let offset_index = random.next_bounded_i32(4);
            let crack_offset = num_points * 2 + 1;
            match offset_index {
                0 => {
                    crack_points.push(origin.add(crack_offset, 7, 0));
                    crack_points.push(origin.add(crack_offset, 5, 0));
                    crack_points.push(origin.add(crack_offset, 1, 0));
                }
                1 => {
                    crack_points.push(origin.add(0, 7, crack_offset));
                    crack_points.push(origin.add(0, 5, crack_offset));
                    crack_points.push(origin.add(0, 1, crack_offset));
                }
                2 => {
                    crack_points.push(origin.add(crack_offset, 7, crack_offset));
                    crack_points.push(origin.add(crack_offset, 5, crack_offset));
                    crack_points.push(origin.add(crack_offset, 1, crack_offset));
                }
                _ => {
                    crack_points.push(origin.add(0, 7, 0));
                    crack_points.push(origin.add(0, 5, 0));
                    crack_points.push(origin.add(0, 1, 0));
                }
            }
        }

        let mut potential_crystal_placements: Vec<BlockPos> = Vec::new();

        // Determine which blocks can be replaced
        let can_replace_pred = |state: &BlockState| {
            let block_id = state.id.to_block_id();
            state.is_air() || !cannot_replace_raw_ids.contains(&block_id)
        };

        let min = origin.add(
            self.min_gen_offset,
            self.min_gen_offset,
            self.min_gen_offset,
        );
        let max = origin.add(
            self.max_gen_offset,
            self.max_gen_offset,
            self.max_gen_offset,
        );

        for point_inside in BlockPos::iterate(min, max) {
            let noise_offset = noise.get_value(
                point_inside.0.x as f64,
                point_inside.0.y as f64,
                point_inside.0.z as f64,
            ) * self.noise_multiplier;
            let mut dist_sum_shell = 0.0;
            let mut dist_sum_crack = 0.0;
            for (pt, off) in &points {
                let dx = (point_inside.0.x - pt.0.x) as f64;
                let dy = (point_inside.0.y - pt.0.y) as f64;
                let dz = (point_inside.0.z - pt.0.z) as f64;
                let dist_sq = dx * dx + dy * dy + dz * dz;
                dist_sum_shell += 1.0 / (dist_sq + (*off as f64)).sqrt() + noise_offset;
            }
            for pt in &crack_points {
                let dx = (point_inside.0.x - pt.0.x) as f64;
                let dy = (point_inside.0.y - pt.0.y) as f64;
                let dz = (point_inside.0.z - pt.0.z) as f64;
                let dist_sq = dx * dx + dy * dy + dz * dz;
                dist_sum_crack +=
                    1.0 / (dist_sq + self.crack_point_offset as f64).sqrt() + noise_offset;
            }
            if matches!(
                dist_sum_shell.partial_cmp(&outer_crust),
                Some(Ordering::Greater | Ordering::Equal)
            ) {
                if should_generate_crack
                    && dist_sum_crack >= crack_size
                    && dist_sum_shell < inner_air
                {
                    // Carve crack
                    Self::safe_set_block(
                        chunk,
                        point_inside,
                        BlockStateId::AIR.to_state(),
                        &can_replace_pred,
                    );
                } else if dist_sum_shell >= inner_air {
                    let state =
                        self.filling_provider
                            .get(random, point_inside, chunk, block_registry);
                    Self::safe_set_block(chunk, point_inside, state, &can_replace_pred);
                } else if dist_sum_shell >= innermost_block_layer {
                    let use_alternate =
                        f64::from(random.next_f32()) < self.use_alternate_layer0_chance;
                    if use_alternate {
                        let state = self.alternate_inner_layer_provider.get(
                            random,
                            point_inside,
                            chunk,
                            block_registry,
                        );
                        Self::safe_set_block(chunk, point_inside, state, &can_replace_pred);
                    } else {
                        let state = self.inner_layer_provider.get(
                            random,
                            point_inside,
                            chunk,
                            block_registry,
                        );
                        Self::safe_set_block(chunk, point_inside, state, &can_replace_pred);
                    }
                    if (!self.placements_require_layer0_alternate || use_alternate)
                        && f64::from(random.next_f32()) < self.use_potential_placements_chance
                    {
                        potential_crystal_placements.push(point_inside);
                    }
                } else if dist_sum_shell >= inner_crust {
                    let state =
                        self.middle_layer_provider
                            .get(random, point_inside, chunk, block_registry);
                    Self::safe_set_block(chunk, point_inside, state, &can_replace_pred);
                } else if dist_sum_shell >= outer_crust {
                    let state =
                        self.outer_layer_provider
                            .get(random, point_inside, chunk, block_registry);
                    Self::safe_set_block(chunk, point_inside, state, &can_replace_pred);
                }
            }
        }

        // Iterate through potential placements (these are the budding blocks)
        for crystal_pos in potential_crystal_placements {
            // Pick a random base placement codec for this budding block
            if let Some(base_codec) = self
                .inner_placements
                .get(random.next_bounded_i32(self.inner_placements.len() as i32) as usize)
            {
                for dir in &BlockDirection::all() {
                    let offset = dir.to_offset();
                    let place_pos = crystal_pos.add(offset.x, offset.y, offset.z);
                    let place_raw = GenerationCache::get_block_state(chunk, &place_pos.0);
                    let place_state = place_raw.to_state();

                    // Only place if the target block is replaceable (air/water)
                    let is_air = place_state.is_air();
                    let is_water = place_raw == Block::WATER.default_state.id;

                    if is_air || is_water {
                        let mut final_codec = base_codec.clone();

                        // Set facing based on direction
                        let dir_name = match dir {
                            sculith_data::BlockDirection::Up => "up",
                            sculith_data::BlockDirection::Down => "down",
                            sculith_data::BlockDirection::North => "north",
                            sculith_data::BlockDirection::South => "south",
                            sculith_data::BlockDirection::East => "east",
                            sculith_data::BlockDirection::West => "west",
                        };

                        if Self::has_property(&final_codec, sculith_data::PropertyKey::Facing) {
                            final_codec
                                .properties
                                .get_or_insert_with(HashMap::new)
                                .insert("facing".to_string(), dir_name.to_string());
                        }

                        // Handle waterlogging dynamically based on the block we are replacing
                        if Self::has_property(&final_codec, sculith_data::PropertyKey::Waterlogged)
                        {
                            final_codec
                                .properties
                                .get_or_insert_with(HashMap::new)
                                .insert("waterlogged".to_string(), is_water.to_string());
                        }

                        let final_state = final_codec.get_state();
                        Self::safe_set_block(chunk, place_pos, final_state, &can_replace_pred);

                        // Only place one crystal per budding block per geode gen
                        break;
                    }
                }
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use crate::generation::{
        feature::placed_features::PLACED_FEATURES,
        get_world_gen,
        proto_chunk::{GenerationCache, ProtoChunk},
        proto_chunk_test::stage_parity::{TestBlockRegistry, TestGridCache},
    };
    use sculith_data::{
        Block, BlockId, biome::Biome, dimension::Dimension, placed_feature::PlacedFeature,
    };
    use sculith_util::{
        math::position::BlockPos, random::worldgen_random::DecorationRandom, world_seed::Seed,
    };

    fn grid(cx: i32, cz: i32, fill: &Block) -> TestGridCache {
        let generator = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let mut grid = TestGridCache {
            center_pos: (cx, cz),
            chunks: std::collections::HashMap::new(),
        };
        for x in cx - 1..=cx + 1 {
            for z in cz - 1..=cz + 1 {
                let mut chunk = ProtoChunk::new(x, z, &generator);
                let blocks = 16 * 16 * usize::from(chunk.height());
                chunk.flat_block_map.resize(blocks, fill.default_state.id);
                chunk.flat_biome_map.fill(Biome::ICE_CAVES.id);
                grid.chunks.insert((x, z), chunk);
            }
        }
        grid
    }

    fn attempt(grid: &mut TestGridCache) -> Result<bool, &'static str> {
        let key = PlacedFeature::AmethystGeode;
        let feature = PLACED_FEATURES.get(&key).ok_or("missing amethyst geode")?;
        let (cx, cz) = grid.center_pos;
        let origin = BlockPos::new(cx * 16, -64, cz * 16);
        let mut random = DecorationRandom::new(0, origin.0.x, origin.0.z);
        Ok(feature.generate(
            grid,
            &TestBlockRegistry,
            -64,
            384,
            key,
            random.for_feature(2, 2),
            origin,
        ))
    }

    #[test]
    fn seed_zero_geode_matches_the_cross_column_shell_and_buds() -> Result<(), &'static str> {
        // Paper 26.4.1, seed 0. These cells include the shell across the
        // negative-Z chunk edge and the interior buds in draw order.
        let mut grid = grid(275, -54, &Block::DEEPSLATE);
        let protected = BlockPos::new(4412, -37, -856);
        grid.set_block_state(&protected.0, Block::CHEST.default_state);
        assert!(attempt(&mut grid)?);
        for (x, y, z, expected) in [
            (4409, -36, -868, BlockId::SMOOTH_BASALT),
            (4409, -36, -866, BlockId::CALCITE),
            (4411, -36, -864, BlockId::AMETHYST_BLOCK),
            (4412, -36, -863, BlockId::BUDDING_AMETHYST),
            (4412, -37, -861, BlockId::AIR),
            (4414, -35, -861, BlockId::SMALL_AMETHYST_BUD),
            (4410, -31, -854, BlockId::LARGE_AMETHYST_BUD),
            (4414, -33, -851, BlockId::AMETHYST_CLUSTER),
        ] {
            assert_eq!(
                grid.get_block_state(&BlockPos::new(x, y, z).0)
                    .to_block_id(),
                expected,
                "at {x} {y} {z}"
            );
        }
        assert_eq!(
            grid.get_block_state(&protected.0).to_block_id(),
            BlockId::CHEST
        );
        Ok(())
    }

    #[test]
    fn invalid_distribution_points_cancel_the_geode_before_writing() -> Result<(), &'static str> {
        let mut grid = grid(280, -53, &Block::PACKED_ICE);
        assert!(!attempt(&mut grid)?);
        assert!(grid.chunks.values().all(|chunk| {
            chunk
                .flat_block_map
                .iter()
                .all(|state| state.to_block_id() == BlockId::PACKED_ICE)
        }));
        Ok(())
    }
}

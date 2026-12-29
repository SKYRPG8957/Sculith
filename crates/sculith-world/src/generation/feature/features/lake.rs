use sculith_data::{Block, BlockState, tag};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::{
    block_predicate::BlockPredicate, block_state_provider::BlockStateProvider,
    proto_chunk::GenerationCache,
};
use crate::world::WorldPortalExt;

pub struct LakeFeature {
    pub fluid: BlockStateProvider,
    pub barrier: BlockStateProvider,
    pub can_place_feature: BlockPredicate,
}

impl LakeFeature {
    #[expect(clippy::too_many_lines)]
    pub fn generate<T: GenerationCache>(
        &self,
        block_registry: &dyn WorldPortalExt,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if pos.0.y <= chunk.bottom_y() as i32 + 4 {
            return false;
        }

        let origin = pos.add(-8, -4, -8);
        let mut grid = [false; 2048];
        let spots = random.next_bounded_i32(4) + 4;

        for _ in 0..spots {
            let xr = random.next_f64() * 6.0 + 3.0;
            let yr = random.next_f64() * 4.0 + 2.0;
            let zr = random.next_f64() * 6.0 + 3.0;
            let xp = random.next_f64() * (16.0 - xr - 2.0) + 1.0 + xr / 2.0;
            let yp = random.next_f64() * (8.0 - yr - 4.0) + 2.0 + yr / 2.0;
            let zp = random.next_f64() * (16.0 - zr - 2.0) + 1.0 + zr / 2.0;

            for xx in 1..15 {
                for zz in 1..15 {
                    for yy in 1..7 {
                        let xd = (xx as f64 - xp) / (xr / 2.0);
                        let yd = (yy as f64 - yp) / (yr / 2.0);
                        let zd = (zz as f64 - zp) / (zr / 2.0);
                        let d = xd * xd + yd * yd + zd * zd;
                        if d < 1.0 {
                            grid[(xx * 16 + zz) * 8 + yy] = true;
                        }
                    }
                }
            }
        }

        let fluid_state = self
            .fluid
            .get_with_context(block_registry, chunk, random, origin);

        for xx in 0..16 {
            for zz in 0..16 {
                for yyx in 0..8 {
                    let check = !grid[(xx * 16 + zz) * 8 + yyx]
                        && (xx < 15 && grid[((xx + 1) * 16 + zz) * 8 + yyx]
                            || xx > 0 && grid[((xx - 1) * 16 + zz) * 8 + yyx]
                            || zz < 15 && grid[(xx * 16 + zz + 1) * 8 + yyx]
                            || zz > 0 && grid[(xx * 16 + (zz - 1)) * 8 + yyx]
                            || yyx < 7 && grid[(xx * 16 + zz) * 8 + yyx + 1]
                            || yyx > 0 && grid[(xx * 16 + zz) * 8 + (yyx - 1)]);

                    if check {
                        let check_pos = origin.add(xx as i32, yyx as i32, zz as i32);
                        let block_state =
                            GenerationCache::get_block_state(chunk, &check_pos.0).to_state();

                        if yyx >= 4 && block_state.is_liquid() {
                            return false;
                        }

                        if yyx < 4 && !block_state.is_solid() && block_state != fluid_state {
                            return false;
                        }
                        if !self
                            .can_place_feature
                            .test(block_registry, chunk, &check_pos)
                        {
                            return false;
                        }
                    }
                }
            }
        }

        let air_state = Block::CAVE_AIR.default_state;

        for xx in 0..16 {
            for zz in 0..16 {
                for yyx in 0..8 {
                    if grid[(xx * 16 + zz) * 8 + yyx] {
                        let place_pos = origin.add(xx as i32, yyx as i32, zz as i32);
                        let current_state =
                            GenerationCache::get_block_state(chunk, &place_pos.0).to_state();
                        if Self::can_replace_block(current_state) {
                            let place_air = yyx >= 4;
                            chunk.set_block_state(
                                &place_pos.0,
                                if place_air { air_state } else { fluid_state },
                            );
                        }
                    }
                }
            }
        }

        let barrier_state = self
            .barrier
            .get_with_context(block_registry, chunk, random, origin);
        if !barrier_state.is_air() {
            for xx in 0..16 {
                for zz in 0..16 {
                    for yyx in 0..8 {
                        let check = !grid[(xx * 16 + zz) * 8 + yyx]
                            && (xx < 15 && grid[((xx + 1) * 16 + zz) * 8 + yyx]
                                || xx > 0 && grid[((xx - 1) * 16 + zz) * 8 + yyx]
                                || zz < 15 && grid[(xx * 16 + zz + 1) * 8 + yyx]
                                || zz > 0 && grid[(xx * 16 + (zz - 1)) * 8 + yyx]
                                || yyx < 7 && grid[(xx * 16 + zz) * 8 + yyx + 1]
                                || yyx > 0 && grid[(xx * 16 + zz) * 8 + (yyx - 1)]);

                        if check && (yyx < 4 || random.next_bounded_i32(2) != 0) {
                            let barrier_pos = origin.add(xx as i32, yyx as i32, zz as i32);
                            let block_state =
                                GenerationCache::get_block_state(chunk, &barrier_pos.0).to_state();
                            if block_state.is_solid()
                                && !block_state
                                    .id
                                    .to_block_id()
                                    .has_tag(tag::Block::MINECRAFT_LAVA_POOL_STONE_CANNOT_REPLACE)
                            {
                                chunk.set_block_state(&barrier_pos.0, barrier_state);
                            }
                        }
                    }
                }
            }
        }

        // Freeze top layer
        if Block::from_state_id(fluid_state.id).id == Block::WATER.id {
            for xx in 0..16 {
                for zz in 0..16 {
                    let freeze_pos = origin.add(xx, 4, zz);
                    // Cold air and the surrounding rock are not freezable.
                    let current_state = GenerationCache::get_block_state(chunk, &freeze_pos.0);
                    if current_state.to_block_id() != Block::WATER.id {
                        continue;
                    }
                    let biome = chunk.get_biome_for_terrain_gen(
                        freeze_pos.0.x,
                        freeze_pos.0.y,
                        freeze_pos.0.z,
                    );
                    if biome.weather.compute_temperature(
                        freeze_pos.0.x as f64,
                        freeze_pos.0.y,
                        freeze_pos.0.z as f64,
                        chunk.get_sea_level(),
                    ) < 0.15
                        && Self::can_replace_block(current_state.to_state())
                    {
                        chunk.set_block_state(&freeze_pos.0, Block::ICE.default_state);
                    }
                }
            }
        }

        true
    }

    fn can_replace_block(state: &BlockState) -> bool {
        !state
            .id
            .to_block_id()
            .has_tag(tag::Block::MINECRAFT_FEATURES_CANNOT_REPLACE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProtoChunk,
        generation::{
            feature::{
                configured_features::{CONFIGURED_FEATURES, ConfiguredFeature},
                placed_features::{Feature, PlacedFeature},
            },
            get_world_gen,
            proto_chunk_test::stage_parity::TestBlockRegistry,
        },
    };
    use sculith_data::{
        chunk::Biome, configured_feature::ConfiguredFeature as FeatureName, dimension::Dimension,
    };
    use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    #[test]
    fn sulfur_pool_checks_the_entire_boundary_before_carving() -> Result<(), &'static str> {
        let Some(ConfiguredFeature::Sequence(steps)) =
            CONFIGURED_FEATURES.get(&FeatureName::SulfurPool)
        else {
            return Err("missing sulfur pool sequence");
        };
        let Some(PlacedFeature {
            feature: Feature::Inlined(host),
            ..
        }) = steps.first()
        else {
            return Err("missing pool host");
        };
        let ConfiguredFeature::Lake(lake) = host.as_ref() else {
            return Err("missing lake");
        };
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            true,
            Vec::new(),
            String::new(),
        );
        let pos = BlockPos::new(8, 32, 8);
        let solid = || {
            let mut chunk = ProtoChunk::new(0, 0, &world);
            chunk.flat_biome_map.fill(Biome::SNOWY_PLAINS.id);
            for x in 0..16 {
                for z in 0..16 {
                    for y in 28..36 {
                        chunk.set_block_state(x, y, z, Block::STONE.default_state);
                    }
                }
            }
            chunk
        };
        let generate = |chunk: &mut ProtoChunk| {
            let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(42));
            lake.generate(&TestBlockRegistry, chunk, &mut random, pos)
        };
        let mut allowed = solid();
        assert!(generate(&mut allowed));
        assert!(
            allowed
                .flat_block_map
                .contains(&Block::WATER.default_state.id)
        );
        // At the freeze check height the fixture holds only air and rock.
        assert!(
            !allowed
                .flat_block_map
                .contains(&Block::ICE.default_state.id)
        );

        // A spike just above the highest carved air cell is on the boundary,
        // above the lake's fluid level. Repeat the same shape with that obstacle.
        let rim = (32..35)
            .rev()
            .flat_map(|y| (1..15).flat_map(move |x| (1..15).map(move |z| BlockPos::new(x, y, z))))
            .find(|p| allowed.get_block_state(&p.0) == Block::CAVE_AIR.default_state.id)
            .ok_or("missing pool cavity")?
            .up();
        let mut blocked = solid();
        blocked.set_block_state(rim.0.x, rim.0.y, rim.0.z, Block::SULFUR_SPIKE.default_state);
        let before = blocked.flat_block_map.clone();
        assert!(!generate(&mut blocked));
        assert!(blocked.flat_block_map.iter().eq(before.iter()));
        Ok(())
    }
}

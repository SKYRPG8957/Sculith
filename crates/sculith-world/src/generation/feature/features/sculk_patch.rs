//! Driver for the sculk-patch configured feature.
//!
//! This module keeps the public struct / field layout required by the
//! codegen (`configured_features_generated.rs`) and the two generation entry
//! points (`generate` / `generate_in_proto_chunk`). The actual spreading
//! algorithm lives in the [`sculk`] sub-module.

use sculith_data::Block;
use sculith_util::math::int_provider::IntProvider;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::random::RandomGenerator;
use sculith_util::random::RandomImpl;

use crate::generation::feature::features::sculk;
use crate::generation::feature::features::sculk::ProtoChunkSculkView;
use crate::generation::feature::features::sculk::SculkLevel;
use crate::generation::feature::features::sculk::spreader::SculkSpreader;
use crate::generation::proto_chunk::GenerationCache;
use crate::world::WorldPortalExt;

pub struct SculkPatchFeature {
    pub charge_count: i32,
    pub amount_per_charge: i32,
    pub spread_attempts: i32,
    pub growth_rounds: i32,
    pub spread_rounds: i32,
    pub extra_rare_growths: IntProvider,
    pub catalyst_chance: Option<f32>,
}

impl SculkPatchFeature {
    /// Post-terrain generation entry point. `T: GenerationCache` also
    /// implements `SculkLevel` via the blanket impl.
    pub fn generate<T: GenerationCache>(
        &self,
        _block_registry: &dyn WorldPortalExt,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        self.spread(chunk, random, pos)
    }

    /// Keep structure placements inside their owning proto chunk.
    pub fn generate_in_proto_chunk(
        &self,
        chunk: &mut crate::ProtoChunk,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        self.spread(&mut ProtoChunkSculkView::new(chunk), random, pos)
    }

    fn spread(
        &self,
        level: &mut dyn SculkLevel,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if !sculk::can_spread_from(level, pos) {
            return false;
        }

        let mut spreader = SculkSpreader::new_world_gen_spreader();
        let total_rounds = self.spread_rounds + self.growth_rounds;
        for round in 0..total_rounds {
            for _ in 0..self.charge_count {
                spreader.add_cursors(pos, self.amount_per_charge);
            }
            for _ in 0..self.spread_attempts {
                spreader.update_cursors(level, pos, random, round < self.spread_rounds);
            }
            spreader.clear();
        }

        // Modern sequences place the catalyst in a separate step. Preserve
        // the legacy draw, including an explicit zero chance, only when set.
        if let Some(chance) = self.catalyst_chance
            && random.next_f32() <= chance
            && level.sculk_is_full_cube(pos.down())
        {
            level.sculk_set(pos, Block::SCULK_CATALYST.default_state);
        }
        self.place_extra_rare_growths(level, random, pos);
        true
    }

    /// Places extra-rare growths (sculk shriekers) around the origin.
    fn place_extra_rare_growths(
        &self,
        level: &mut dyn SculkLevel,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) {
        let extra_growths = self.extra_rare_growths.get(random);
        for _ in 0..extra_growths {
            let candidate = pos.offset(Vector3::new(
                random.next_bounded_i32(5) - 2,
                0,
                random.next_bounded_i32(5) - 2,
            ));
            if level.sculk_is_air(candidate)
                && level.sculk_is_face_sturdy(candidate.down(), sculith_data::BlockDirection::Up)
            {
                level.sculk_set(candidate, sculk::shrieker_state(true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProtoChunk,
        generation::{
            feature::{
                configured_features::ConfiguredFeature,
                placed_features::{
                    Feature, OffsetPlacementModifier, PLACED_FEATURES, PlacedFeature,
                    PlacementModifier,
                },
            },
            get_world_gen,
            proto_chunk_test::stage_parity::TestBlockRegistry,
        },
    };
    use sculith_data::{dimension::Dimension, placed_feature::PlacedFeature as FeatureName};
    use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    fn chunk() -> ProtoChunk {
        let world = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            true,
            Vec::new(),
            String::new(),
        );
        ProtoChunk::new(-1, 2, &world)
    }

    fn random() -> RandomGenerator {
        RandomGenerator::Legacy(LegacyRand::from_seed(42))
    }

    fn patch(chance: Option<f32>) -> SculkPatchFeature {
        SculkPatchFeature {
            charge_count: 0,
            amount_per_charge: 0,
            spread_attempts: 0,
            spread_rounds: 0,
            growth_rounds: 0,
            extra_rare_growths: IntProvider::Constant(0),
            catalyst_chance: chance,
        }
    }

    #[test]
    fn only_explicit_legacy_catalyst_chances_consume_a_draw() {
        let pos = BlockPos::new(-2, 32, 34);
        for chance in [None, Some(0.0), Some(1.0)] {
            let mut chunk = chunk();
            chunk.set_block_state(-2, 31, 34, Block::STONE.default_state);
            let mut rng = random();
            let mut expected = random();
            if chance.is_some() {
                let _ = expected.next_f32();
            }
            assert!(patch(chance).generate(&TestBlockRegistry, &mut chunk, &mut rng, pos));
            assert_eq!(rng.next_i64(), expected.next_i64());
            assert_eq!(
                chunk.get_block_state(&pos.0).to_block_id() == Block::SCULK_CATALYST.id,
                chance == Some(1.0),
            );
        }
    }

    #[test]
    fn inline_sculk_applies_offsets_inside_its_own_proto_chunk() {
        let step = PlacedFeature {
            feature: Feature::Inlined(Box::new(ConfiguredFeature::SculkPatch(patch(Some(1.0))))),
            placement: vec![PlacementModifier::Offset(OffsetPlacementModifier {
                x: IntProvider::Constant(1),
                y: IntProvider::Constant(0),
                z: IntProvider::Constant(0),
            })],
        };
        let sequence = PlacedFeature {
            feature: Feature::Inlined(Box::new(ConfiguredFeature::Sequence(vec![step]))),
            placement: Vec::new(),
        };
        let mut chunk = chunk();
        let edge = BlockPos::new(-1, 32, 34);
        chunk.set_block_state(-1, 31, 34, Block::STONE.default_state);
        chunk.set_block_state(-1, 32, 34, Block::STONE.default_state);
        let name = FeatureName::SculkPatchAncientCity;
        let mut rng = random();
        assert!(!sequence.generate_in_proto_chunk(
            &mut chunk,
            &TestBlockRegistry,
            name,
            &mut rng,
            edge
        ));
        assert_eq!(rng.next_i64(), random().next_i64());
        assert_eq!(
            chunk.get_block_state(&edge.add(-15, 0, 0).0),
            Block::AIR.default_state.id
        );

        chunk.set_block_state(-1, 32, 34, Block::AIR.default_state);
        assert!(sequence.generate_in_proto_chunk(
            &mut chunk,
            &TestBlockRegistry,
            name,
            &mut rng,
            edge.add(-1, 0, 0)
        ));
        assert_eq!(
            chunk.get_block_state(&edge.0),
            Block::SCULK_CATALYST.default_state.id
        );
    }

    #[test]
    fn failed_sculk_hosts_skip_all_following_placements() -> Result<(), &'static str> {
        let mut chunk = chunk();
        let pos = BlockPos::new(-7, 32, 34);
        chunk.set_block_state(-7, 32, 34, Block::STONE.default_state);
        chunk.set_block_state(-7, 31, 34, Block::STONE.default_state);
        for name in [
            FeatureName::SculkPatchAncientCity,
            FeatureName::SculkPatchDeepDark,
        ] {
            let placed = PLACED_FEATURES
                .get(&name)
                .ok_or("sculk placement missing")?;
            let Feature::Named(key) = &placed.feature else {
                return Err("named patch missing");
            };
            let Some(ConfiguredFeature::Sequence(steps)) =
                crate::generation::feature::configured_features::CONFIGURED_FEATURES.get(key)
            else {
                return Err("sculk sequence missing");
            };
            let Some(PlacedFeature {
                feature: Feature::Inlined(host),
                ..
            }) = steps.first()
            else {
                return Err("inline patch missing");
            };
            assert!(
                matches!(host.as_ref(), ConfiguredFeature::SculkPatch(patch) if patch.catalyst_chance.is_none())
            );
            let mut rng = random();
            // Use only the configured sequence, independent of top-level count/height modifiers.
            let sequence = PlacedFeature {
                feature: Feature::Named(*key),
                placement: Vec::new(),
            };
            assert!(!sequence.generate_in_proto_chunk(
                &mut chunk,
                &TestBlockRegistry,
                name,
                &mut rng,
                pos
            ));
            assert_eq!(rng.next_i64(), random().next_i64());
            assert_eq!(chunk.get_block_state(&pos.0), Block::STONE.default_state.id);
        }
        Ok(())
    }
}

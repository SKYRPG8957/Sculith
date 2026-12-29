//! Processor-free, single-palette spring features. Structure placement handles
//! block states and transforms. Each proto chunk receives only its own slice.

use crate::generation::{
    feature::{
        configured_features::ConfiguredFeature,
        placed_features::{Feature, OffsetPlacementModifier, PlacedFeature, PlacementModifier},
    },
    proto_chunk::GenerationCache,
    structure::template::{StructureTemplate, get_template, place_template},
};
use sculith_data::Rotation;
use sculith_util::{
    math::{block_box::BlockBox, int_provider::IntProvider, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

pub struct TemplateFeature {
    pub choices: &'static [(&'static str, i32)],
}

// A spring sequence scatters tuff before picking a template and rotation.
// Preflight all the possible footprints without consuming the feature RNG.
pub(in crate::generation::feature) fn sequence_ready<T: GenerationCache>(
    steps: &[PlacedFeature],
    chunk: &T,
    mut pos: BlockPos,
) -> bool {
    let Some(PlacedFeature {
        feature: Feature::Inlined(feature),
        placement,
    }) = steps.last()
    else {
        return true;
    };
    let ConfiguredFeature::Template(template) = feature.as_ref() else {
        return true;
    };
    for modifier in placement {
        let PlacementModifier::Offset(OffsetPlacementModifier {
            x: IntProvider::Constant(x),
            y: IntProvider::Constant(y),
            z: IntProvider::Constant(z),
        }) = modifier
        else {
            return false;
        };
        pos = pos.add(*x, *y, *z);
    }
    !template.choices.is_empty()
        && template.choices.iter().all(|&(id, _)| {
            get_template(id).is_some_and(|entry| {
                Rotation::values()
                    .iter()
                    .all(|&rotation| bounds(chunk, &entry, pos, rotation).is_some())
            })
        })
}

fn bounds<T: GenerationCache>(
    chunk: &T,
    template: &StructureTemplate,
    pos: BlockPos,
    rotation: Rotation,
) -> Option<BlockBox> {
    if template.palettes.len() != 1 || template.blocks.is_empty() || !template.entities.is_empty() {
        return None;
    }
    let size = template.size;
    // Rotate the original centre cell before subtracting it. Halving the
    // rotated size instead shifts even-sized templates by one block.
    let pivot = rotation.transform_pos(Vector3::new(size.x / 2, 0, size.z / 2), size);
    let origin = pos.add(-pivot.x, 0, -pivot.z).0;
    let size = rotation.transform_size(size);
    let end = origin + Vector3::new(size.x - 1, size.y - 1, size.z - 1);
    if origin.y < i32::from(chunk.bottom_y()) || end.y >= i32::from(chunk.top_y()) {
        return None;
    }
    for cx in (origin.x >> 4)..=(end.x >> 4) {
        for cz in (origin.z >> 4)..=(end.z >> 4) {
            chunk.try_get_proto_chunk(cx, cz)?;
        }
    }
    Some(BlockBox::new(
        origin.x, origin.y, origin.z, end.x, end.y, end.z,
    ))
}

impl TemplateFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let Some(total) = self
            .choices
            .iter()
            .try_fold(0i32, |sum, &(_, weight)| sum.checked_add(weight))
            .filter(|&total| total > 0)
        else {
            return false;
        };
        let mut roll = random.next_bounded_i32(total);
        let Some(&(id, _)) = self.choices.iter().find(|&&(_, weight)| {
            roll -= weight;
            roll < 0
        }) else {
            return false;
        };
        let rotation = Rotation::from_index(random.next_bounded_i32(4) as u8);
        let Some(template) = get_template(id) else {
            return false;
        };
        let Some(area) = bounds(chunk, &template, pos, rotation) else {
            return false;
        };
        // StructurePlaceSettings selects a palette even for a singleton.
        let _ = random.next_bounded_i32(1);
        for cx in (area.min.x >> 4)..=(area.max.x >> 4) {
            for cz in (area.min.z >> 4)..=(area.max.z >> 4) {
                let Some(target) = chunk.get_chunk_mut(cx, cz) else {
                    return false;
                };
                let x = cx << 4;
                let z = cz << 4;
                let clip = BlockBox::new(x, area.min.y, z, x + 15, area.max.y, z + 15);
                place_template(
                    target,
                    &template,
                    area.min,
                    (0, 0),
                    rotation,
                    false,
                    true,
                    &[],
                    Some(&clip),
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProtoChunk,
        chunk_system::{chunk_state::Chunk, generation_cache::Cache},
        generation::{
            feature::configured_features::CONFIGURED_FEATURES, get_world_gen,
            proto_chunk_test::stage_parity::TestBlockRegistry,
            structure::template::BlockStateResolver,
        },
    };
    use sculith_data::{
        Block, Mirror, configured_feature::ConfiguredFeature as FeatureName, dimension::Dimension,
        placed_feature::PlacedFeature as PlacementName,
    };
    use sculith_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    fn neighborhood() -> Cache {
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
        cache
    }

    fn random(seed: u64) -> RandomGenerator {
        RandomGenerator::Legacy(LegacyRand::from_seed(seed))
    }

    #[test]
    fn sulfur_spring_rotates_around_the_original_cell_across_four_chunks()
    -> Result<(), &'static str> {
        const NAME: &str = "minecraft:spring/sulfur_spring_extra_large_1";
        let feature = TemplateFeature {
            choices: &[(NAME, 1)],
        };
        let template = get_template(NAME).ok_or("missing spring template")?;
        let center = BlockPos::new(0, 32, 0);
        let mut rotations = [false; 4];
        for seed in 0..4 {
            let mut cache = neighborhood();
            let mut rng = random(seed);
            let mut expected = random(seed);
            let _ = expected.next_bounded_i32(1);
            let index = expected.next_bounded_i32(4) as u8;
            rotations[usize::from(index)] = true;
            let rotation = Rotation::from_index(index);
            let _ = expected.next_bounded_i32(1);
            assert!(feature.generate(&mut cache, &mut rng, center));
            assert_eq!(rng.next_i64(), expected.next_i64());

            let mut water = 0;
            for block in &template.blocks {
                let entry = &template.palette[block.state as usize];
                let state = BlockStateResolver::resolve(entry, rotation, Mirror::None)
                    .ok_or("unresolved block in spring template")?;
                let (x, z) = rotation.rotate_offset(
                    block.pos.x - template.size.x / 2,
                    block.pos.z - template.size.z / 2,
                );
                let pos = center.add(x, block.pos.y, z);
                let placed = GenerationCache::get_block_state(&cache, &pos.0);
                assert_eq!(placed, state.id, "{rotation:?} {pos:?}");
                if placed.to_block_id() == Block::WATER.id {
                    water += 1;
                }
            }
            assert!(water > 0);
        }
        assert_eq!(rotations, [true; 4]);
        Ok(())
    }

    #[test]
    fn generated_spring_selector_places_water_and_sulfur_below_the_host() -> Result<(), &'static str>
    {
        let spring = CONFIGURED_FEATURES
            .get(&FeatureName::SulfurSpring)
            .ok_or("missing spring selector")?;
        let mut cache = neighborhood();
        let center = BlockPos::new(0, 32, 0);
        let min_y = cache.get_center_chunk().generation_bottom_y();
        let height = cache.get_center_chunk().generation_height();
        for x in -8..=8 {
            for z in -8..=8 {
                GenerationCache::set_block_state(
                    &mut cache,
                    &center.add(x, 0, z).0,
                    Block::STONE.default_state,
                );
            }
        }
        assert!(spring.generate(
            &mut cache,
            &TestBlockRegistry,
            min_y,
            height,
            PlacementName::RootedSulfurSpring,
            &mut random(13),
            center,
        ));
        let mut found_water = false;
        let mut found_sulfur = false;
        for x in -8..=8 {
            for z in -8..=8 {
                for y in -3..=0 {
                    let block = GenerationCache::get_block_state(&cache, &center.add(x, y, z).0)
                        .to_block_id();
                    found_water |= block == Block::WATER.id;
                    found_sulfur |= block == Block::POTENT_SULFUR.id;
                }
            }
        }
        assert!(found_water && found_sulfur);
        Ok(())
    }

    #[test]
    fn missing_spring_neighbors_skip_the_tuff_step_before_any_write() -> Result<(), &'static str> {
        let Some(ConfiguredFeature::WeightedRandomSelector(selector)) =
            CONFIGURED_FEATURES.get(&FeatureName::SulfurSpring)
        else {
            return Err("missing sulfur spring selector");
        };
        let mut cache = neighborhood();
        let pos = BlockPos::new(0, 32, 0);
        let mut count = 0;
        for entry in &selector.features {
            let placed = entry.feature.get().ok_or("missing spring feature")?;
            let Feature::Inlined(sequence) = &placed.feature else {
                return Err("missing inline sequence");
            };
            let ConfiguredFeature::Sequence(steps) = sequence.as_ref() else {
                return Err("missing spring sequence");
            };
            let Some(PlacedFeature {
                feature: Feature::Inlined(last),
                ..
            }) = steps.last()
            else {
                return Err("missing spring step");
            };
            let ConfiguredFeature::Template(template) = last.as_ref() else {
                return Err("missing template step");
            };
            count += template.choices.len();
            assert!(sequence_ready(steps, &cache, pos));
            let chunk = cache.get_center_chunk_mut();
            chunk.set_block_state(1, 32, 1, Block::STONE.default_state);
            let before = chunk.flat_block_map.clone();
            let mut rng = random(91);
            assert!(!placed.generate_in_proto_chunk(
                chunk,
                &TestBlockRegistry,
                PlacementName::RootedSulfurSpring,
                &mut rng,
                pos
            ));
            assert!(chunk.flat_block_map.iter().eq(before.iter()));
            assert_eq!(rng.next_i64(), random(91).next_i64());
        }
        assert_eq!(count, 10);
        Ok(())
    }
}

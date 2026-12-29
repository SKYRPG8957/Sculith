use super::rule::try_apply_material_rule;
use super::*;
use crate::generation::{
    generator::{VanillaGenerator, WorldGenerator},
    noise::router::surface_height_sampler::SurfaceHeightSamplerBuilderOptions,
};
use sculith_data::{
    Block, chunk::DoublePerlinNoiseParameters, dimension::Dimension, material_rule::MaterialRule,
};
use sculith_util::world_seed::Seed;

fn material_context(generator: &VanillaGenerator) -> MaterialRuleContext<'_> {
    let shape = generator.settings.shape;
    let random = &generator.random_config;
    let terrain = &generator.terrain_cache;
    MaterialRuleContext::new(
        shape.min_y,
        shape.height,
        &random.base_random_deriver,
        random.legacy_random_source,
        random.seed,
        &terrain.terrain_builder,
        &terrain.surface_noise,
        &terrain.secondary_noise,
        generator.settings.sea_level,
    )
}

#[test]
fn ice_caves_and_sulfur_thresholds_respect_the_noise_and_sample_position() {
    let generator = VanillaGenerator::new_with_all_settings(
        Seed(0),
        Dimension::OVERWORLD,
        None,
        None,
        Some(&[]),
    );
    let mut context = material_context(&generator);
    for (x, y, z) in [(4480, -8, -832), (4480, -32, -832), (4544, -32, -896)] {
        context.init_horizontal(x, z);
        context.init_vertical(1, 1, y, i32::MIN);
        for noise in [
            DoublePerlinNoiseParameters::ICE_CAVE_GRADIENT,
            DoublePerlinNoiseParameters::SULFUR_CAVE_GRADIENT,
        ] {
            let sampler = DoublePerlinNoiseBuilder::get_noise_sampler_for_id(
                &generator.random_config.base_random_deriver,
                &noise,
            );
            let mut threshold = NoiseThresholdMaterialCondition {
                noise,
                min_threshold: 0.0,
                max_threshold: 0.0,
                is_3d: false,
            };
            // A flat condition shares a sampler with the 3D one, but
            // samples the same column at Y=0. Both endpoints are inclusive.
            for is_3d in [true, false, true] {
                let sample_y = if is_3d { y } else { 0 };
                let expected =
                    f64::from(sampler.sample(f64::from(x), f64::from(sample_y), f64::from(z)));
                threshold.is_3d = is_3d;
                threshold.min_threshold = expected;
                threshold.max_threshold = expected;
                assert!(test_noise_threshold(&threshold, &mut context));
            }
        }
    }
    assert_eq!(context.noise_threshold_samplers.len(), 2);
}

#[test]
fn ice_caves_use_vertical_bands_and_distinct_surface_fallbacks() -> Result<(), &'static str> {
    let world = WorldGenerator::Noise(Box::new(VanillaGenerator::new_with_all_settings(
        Seed(0),
        Dimension::OVERWORLD,
        None,
        None,
        Some(&[]),
    )));
    let WorldGenerator::Noise(generator) = &world else {
        return Err("missing noise generator");
    };
    let mut chunk = ProtoChunk::new(0, 0, &world);
    let shape = generator.settings.shape;
    let mut heights = SurfaceHeightEstimateSampler::generate(
        &generator.base_router.surface_estimator,
        &SurfaceHeightSamplerBuilderOptions::new(
            i32::from(shape.min_y),
            i32::from(shape.max_y()),
            usize::from(shape.vertical_cell_block_count()),
        ),
    );
    let random = &generator.random_config;
    let mut context = material_context(generator);
    let gradient = DoublePerlinNoiseBuilder::get_noise_sampler_for_id(
        &random.base_random_deriver,
        &DoublePerlinNoiseParameters::ICE_CAVE_GRADIENT,
    );
    // The caves preset applies the surface rules without a height gate.
    let caves = MaterialRule::from_name("overworld_caves").ok_or("missing caves rules")?;
    let mut seen = [false; 7];
    // Include both tails of the gradient, beyond the outer calcite bands.
    for (x, z) in [(4480, -832), (4544, -704), (4416, -896), (4488, -817)] {
        context.init_horizontal(x, z);
        context.run_depth = 3;
        for y in -48..=-1 {
            let value = gradient.sample(f64::from(x), f64::from(y), f64::from(z));
            let (index, band) = match value {
                n if n < -0.6 => (0, None),
                n if n <= -0.5 => (1, Some(Block::CALCITE.default_state)),
                n if n <= 0.2 => (2, Some(Block::PACKED_ICE.default_state)),
                n if n <= 0.3 => (3, Some(Block::CALCITE.default_state)),
                n if n <= 0.5 => (4, Some(Block::PACKED_ICE.default_state)),
                n if n <= 0.7 => (5, Some(Block::CALCITE.default_state)),
                _ => (6, None),
            };
            seen[index] = true;
            for (rule, depth, fallback) in [
                (caves, 1, Block::STONE.default_state),
                (caves, 2, Block::STONE.default_state),
                (generator.surface_rule, 8, Block::DEEPSLATE.default_state),
            ] {
                context.init_vertical(depth, 8, y, i32::MIN);
                context.biome = Some(&Biome::ICE_CAVES);
                let result = try_apply_material_rule(rule, &mut chunk, &mut context, &mut heights);
                assert_eq!(
                    result.map(|block| block.id),
                    Some(band.unwrap_or(fallback).id),
                    "({x}, {y}, {z}) depth {depth} noise {value}"
                );
            }
        }
    }
    assert_eq!(seen, [true; 7]);

    // The existing sulfur rules also use 3D noise. Neither set of bands
    // should change ordinary underground material in a neighboring biome.
    context.init_horizontal(4480, -832);
    for (biome, y, expected) in [
        (&Biome::SULFUR_CAVES, -8, Block::SULFUR.default_state),
        (&Biome::SULFUR_CAVES, -32, Block::CINNABAR.default_state),
        (&Biome::PLAINS, -32, Block::DEEPSLATE.default_state),
    ] {
        context.init_vertical(8, 8, y, i32::MIN);
        context.biome = Some(biome);
        let result = try_apply_material_rule(
            generator.surface_rule,
            &mut chunk,
            &mut context,
            &mut heights,
        );
        assert_eq!(result.map(|block| block.id), Some(expected.id));
    }
    Ok(())
}

use rustc_hash::FxHashSet;
use sculith_data::chunk::Biome;
use sculith_data::dimension::Dimension;
use sculith_util::math::position::BlockPos;

use crate::biome::{ActiveBiomeSupplier, BiomeSupplier};
use crate::generation::biome_coords;
use crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler;

use super::{VanillaGenerator, WorldGenerator};

/// Finds the closest position whose sampled biome id is contained in
/// `targets`, mirroring vanilla's `BiomeSource.findClosestBiome3d`.
///
/// The search spirals outwards from `origin` ring by ring in steps of
/// `horizontal_step` blocks up to `horizontal_radius`, probing each column at
/// y levels spreading out from the origin y in steps of `vertical_step`
/// (staying within the dimension's build height). The first match wins, which
/// approximates the nearest one just like vanilla.
///
/// Returns the block position of the sample point plus the concrete biome
/// found there.
#[must_use]
#[expect(clippy::implicit_hasher)]
pub fn find_closest_biome_3d(
    world_gen: &WorldGenerator,
    origin: BlockPos,
    targets: &FxHashSet<u8>,
    horizontal_radius: i32,
    horizontal_step: i32,
    vertical_step: i32,
) -> Option<(BlockPos, &'static Biome)> {
    match world_gen {
        WorldGenerator::Flat(flat) => {
            // Superflat worlds use a single fixed biome everywhere, matching
            // the resolution in `FlatGenerator::step_to_biomes`.
            let name = flat.biome.strip_prefix("minecraft:").unwrap_or(&flat.biome);
            let biome = Biome::from_name(name).unwrap_or(&Biome::PLAINS);
            targets.contains(&biome.id).then_some((origin, biome))
        }
        WorldGenerator::Noise(generator) => find_in_noise_world(
            generator,
            origin,
            targets,
            horizontal_radius,
            horizontal_step,
            vertical_step,
        ),
        // Plugin generators only expose biomes by generating a whole chunk, so
        // there is no sampler to search against.
        WorldGenerator::Custom(_) => None,
    }
}

fn find_in_noise_world(
    generator: &VanillaGenerator,
    origin: BlockPos,
    targets: &FxHashSet<u8>,
    horizontal_radius: i32,
    horizontal_step: i32,
    vertical_step: i32,
) -> Option<(BlockPos, &'static Biome)> {
    // A noise world may override the dimension's default biome source.
    // Use the same precomputed set and sampler as terrain generation.
    if !targets
        .iter()
        .any(|&id| generator.possible_biomes.contains(&u16::from(id)))
    {
        return None;
    }
    let supplier = &generator.biome_supplier;
    let mut sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);

    // `level.getMinY() + 1` to `level.getMaxY() + 1` in vanilla.
    let min_y = i32::from(generator.settings.shape.min_y) + 1;
    let max_y =
        i32::from(generator.settings.shape.min_y) + i32::from(generator.settings.shape.height);
    let ys = out_from_origin(origin.0.y, min_y, max_y, vertical_step);

    let check_column = |x: i32, z: i32, sampler: &mut MultiNoiseSampler| {
        let biome_x = biome_coords::from_block(x);
        let biome_z = biome_coords::from_block(z);
        for &y in &ys {
            let biome = supplier.biome(biome_x, biome_coords::from_block(y), biome_z, sampler);
            if targets.contains(&biome.id) {
                return Some((BlockPos::new(x, y, z), biome));
            }
        }
        None
    };

    let rings = horizontal_radius / horizontal_step;
    for radius in 0..=rings {
        if radius == 0 {
            if let Some(found) = check_column(origin.0.x, origin.0.z, &mut sampler) {
                return Some(found);
            }
            continue;
        }

        // Perimeter of the square ring at Chebyshev distance `radius`.
        for dx in -radius..=radius {
            for dz in [-radius, radius] {
                let x = origin.0.x + dx * horizontal_step;
                let z = origin.0.z + dz * horizontal_step;
                if let Some(found) = check_column(x, z, &mut sampler) {
                    return Some(found);
                }
            }
        }
        for dz in (1 - radius)..radius {
            for dx in [-radius, radius] {
                let x = origin.0.x + dx * horizontal_step;
                let z = origin.0.z + dz * horizontal_step;
                if let Some(found) = check_column(x, z, &mut sampler) {
                    return Some(found);
                }
            }
        }
    }

    None
}

/// Biomes in the dimension's default source, before any world-specific override.
#[must_use]
pub fn possible_biomes(dimension: &Dimension) -> FxHashSet<u8> {
    ActiveBiomeSupplier::from_dimension(dimension)
        .possible_biomes()
        .into_iter()
        .filter_map(|id| u8::try_from(id).ok())
        .collect()
}

/// Y levels to probe, ordered outwards from `origin` (upwards first) and
/// clamped to `[min, max]`, mirroring vanilla's `Mth.outFromOrigin`.
fn out_from_origin(origin: i32, min: i32, max: i32, step: i32) -> Vec<i32> {
    let start = origin.clamp(min, max);
    let mut ys = vec![start];
    let mut distance = step;
    loop {
        let up = start + distance;
        let down = start - distance;
        if up > max && down < min {
            break;
        }
        if up <= max {
            ys.push(up);
        }
        if down >= min {
            ys.push(down);
        }
        distance += step;
    }
    ys
}

#[cfg(test)]
mod test {
    use rustc_hash::FxHashSet;
    use sculith_data::chunk::Biome;
    use sculith_data::dimension::Dimension;
    use sculith_util::math::position::BlockPos;
    use sculith_util::world_seed::Seed;

    use super::super::flat::FlatGenerator;
    use super::super::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use super::{find_closest_biome_3d, out_from_origin};

    fn targets(biomes: &[&Biome]) -> FxHashSet<u8> {
        biomes.iter().map(|biome| biome.id).collect()
    }

    #[test]
    fn y_levels_spread_outwards() {
        assert_eq!(
            out_from_origin(64, -63, 320, 64),
            vec![64, 128, 0, 192, 256, 320]
        );
        // Origin outside the bounds gets clamped first.
        assert_eq!(out_from_origin(-500, -63, 320, 200), vec![-63, 137]);
    }

    #[test]
    fn finds_known_biome() {
        // Seed 13579 has a desert around block (-96, 4, 32); see
        // `biome::test::biome_desert`.
        let world_gen = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(13579),
            Dimension::OVERWORLD,
        )));

        let (pos, biome) = find_closest_biome_3d(
            &world_gen,
            BlockPos::new(-96, 4, 32),
            &targets(&[&Biome::DESERT]),
            6400,
            32,
            64,
        )
        .expect("a desert should be within range");
        assert_eq!(biome.id, Biome::DESERT.id);
        assert_eq!(pos, BlockPos::new(-96, 4, 32));
    }

    #[test]
    fn locate_seed_zero_ice_caves_by_name_and_tag() -> Result<(), &'static str> {
        use sculith_data::tag::{self, RegistryKey};

        let ice = Biome::from_name("ice_caves").ok_or("ice_caves missing from registry")?;
        let caves: FxHashSet<_> =
            tag::get_tag_values(RegistryKey::WorldgenBiome, "minecraft:is_cave")
                .ok_or("is_cave tag missing")?
                .iter()
                .filter_map(|name| Biome::from_name(name))
                .map(|biome| biome.id)
                .collect();
        assert!(caves.contains(&ice.id));

        let world = WorldGenerator::Noise(Box::new(VanillaGenerator::new_with_all_settings(
            Seed(0),
            Dimension::OVERWORLD,
            None,
            None,
            Some(&[]),
        )));
        // Paper 26.4.1 sampled ice caves at these block positions. A zero
        // horizontal radius prevents a nearby column from masking a mismatch.
        for (x, z) in [(4416, -896), (4480, -832), (4480, -768), (4544, -896)] {
            let origin = BlockPos::new(x, -8, z);
            for query in [&targets(&[ice]), &caves] {
                let found = find_closest_biome_3d(&world, origin, query, 0, 32, 64);
                assert_eq!(
                    found.map(|(pos, biome)| (pos, biome.id)),
                    Some((origin, ice.id))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn locate_uses_the_configured_fixed_biome_in_a_noise_world() -> Result<(), &'static str> {
        use crate::world_info::BiomeSource;

        // This position is desert in the default Overworld. A fixed source
        // may also select a biome outside the dimension's usual set.
        let origin = BlockPos::new(-96, 4, 32);
        let source = BiomeSource::Fixed {
            biome_type: "minecraft:fixed".to_owned(),
            biome: "minecraft:ice_caves".to_owned(),
        };
        for dimension in [Dimension::OVERWORLD, Dimension::THE_NETHER] {
            let world = WorldGenerator::Noise(Box::new(VanillaGenerator::new_with_all_settings(
                Seed(13579),
                dimension,
                None,
                Some(&source),
                Some(&[]),
            )));
            let locate =
                |biome| find_closest_biome_3d(&world, origin, &targets(&[biome]), 0, 32, 64);
            let (pos, found) = locate(&Biome::ICE_CAVES).ok_or("missing fixed biome")?;
            assert_eq!(pos, origin);
            assert_eq!(found.registry_id, "ice_caves");
            assert!(locate(&Biome::DESERT).is_none());
        }
        Ok(())
    }

    #[test]
    fn short_circuits_impossible_dimension_biomes() {
        let world_gen = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
            Seed(13579),
            Dimension::OVERWORLD,
        )));

        // A nether biome can never generate in the overworld; this must
        // return without scanning the whole search radius.
        assert!(
            find_closest_biome_3d(
                &world_gen,
                BlockPos::new(0, 64, 0),
                &targets(&[&Biome::CRIMSON_FOREST]),
                6400,
                32,
                64,
            )
            .is_none()
        );
    }

    #[test]
    fn flat_world_has_a_single_fixed_biome() {
        let world_gen = WorldGenerator::Flat(Box::new(FlatGenerator::new(
            Seed(0),
            Dimension::OVERWORLD,
            Vec::new(),
            "minecraft:plains".to_string(),
        )));

        let origin = BlockPos::new(17, 64, -3);
        let (pos, biome) = find_closest_biome_3d(
            &world_gen,
            origin,
            &targets(&[&Biome::PLAINS]),
            6400,
            32,
            64,
        )
        .expect("the flat biome is everywhere");
        assert_eq!(biome.id, Biome::PLAINS.id);
        assert_eq!(pos, origin);

        assert!(
            find_closest_biome_3d(
                &world_gen,
                origin,
                &targets(&[&Biome::DESERT]),
                6400,
                32,
                64
            )
            .is_none()
        );
    }
}

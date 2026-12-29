//! A preview samples the generator's sea-level biomes, independent of which
//! chunks have been loaded. Normal exploration can later replace this ink.
use super::MapData;
use rustc_hash::FxHashMap;
use sculith_data::{
    chunk::Biome,
    map_color::MapColor,
    tag::{Taggable, WorldgenBiome},
};
use sculith_util::math;
use sculith_world::{
    biome::{ActiveBiomeSupplier, BiomeSupplier},
    generation::{
        generator::{VanillaGenerator, WorldGenerator},
        get_biome_blend,
        noise::router::multi_noise_sampler::MultiNoiseSampler,
    },
};

const SEA: u8 = MapColor::COLOR_ORANGE.id * 4;
const SHORE: u8 = MapColor::COLOR_BROWN.id * 4;

/// Run on the generation worker before the map is published or locked.
pub(super) fn render_explorer_preview(generator: &WorldGenerator, map: &mut MapData) {
    if !(0..=4).contains(&map.scale) {
        return;
    }
    match generator {
        WorldGenerator::Noise(noise) => render_noise(noise, map),
        WorldGenerator::Flat(flat) => {
            let name = flat.biome.strip_prefix("minecraft:").unwrap_or(&flat.biome);
            render_fixed(Biome::from_name(name).unwrap_or(&Biome::PLAINS), map);
        }
        // Custom generators can supply biomes only by generating whole chunks.
        WorldGenerator::Custom(_) => {}
    }
}

fn render_fixed(biome: &Biome, map: &mut MapData) {
    if biome.has_tag(&WorldgenBiome::MINECRAFT_WATER_ON_MAP_OUTLINES) {
        paint(map, |_, _| true);
    }
}

fn render_noise(generator: &VanillaGenerator, map: &mut MapData) {
    if let ActiveBiomeSupplier::Fixed(fixed) = generator.biome_supplier {
        render_fixed(fixed.biome, map);
        return;
    }
    if !WorldgenBiome::MINECRAFT_WATER_ON_MAP_OUTLINES
        .1
        .iter()
        .any(|id| generator.possible_biomes.contains(id))
    {
        return;
    }
    let settings = generator.settings;
    let mut sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);
    // Adjacent pixels can resolve to the same four-block cell, including its
    // vertical coordinate. At eight blocks per pixel all cells are distinct.
    let reuse = map.scale < 3;
    let mut cells = FxHashMap::default();
    paint(map, |x, z| {
        let pos = get_biome_blend(
            settings.shape.min_y,
            settings.shape.height,
            generator.biome_mixer_seed,
            x,
            settings.sea_level,
            z,
        );
        let mut sample = || {
            generator
                .biome_supplier
                .biome(pos.x, pos.y, pos.z, &mut sampler)
                .has_tag(&WorldgenBiome::MINECRAFT_WATER_ON_MAP_OUTLINES)
        };
        if reuse {
            *cells.entry(pos).or_insert_with(sample)
        } else {
            sample()
        }
    });
}

fn paint(map: &mut MapData, mut watery: impl FnMut(i32, i32) -> bool) {
    let step = 1 << map.scale;
    let left = map.center_x / step - 64;
    let top = map.center_z / step - 64;
    let mut row = |z: usize| -> [u8; 128] {
        let wz = (top + z as i32) * step;
        std::array::from_fn(|x| u8::from(watery((left + x as i32) * step, wz)))
    };
    // The outside row and column contribute to the coastline but stay clear.
    let mut above = row(0);
    let mut middle = row(1);
    for z in 1..127 {
        let below = row(z + 1);
        let shift = (math::sin(z as f32) * 7.0) as i32;
        for x in 1..127 {
            let neighbors = above[x - 1]
                + above[x]
                + above[x + 1]
                + middle[x - 1]
                + middle[x + 1]
                + below[x - 1]
                + below[x]
                + below[x + 1];
            let ink = match (middle[x] != 0, neighbors) {
                (false, 0) => continue,
                (false, 1..=3) => SHORE + 3,
                (false, _) => SHORE + 1,
                (true, 8) if !z.is_multiple_of(2) => continue,
                (true, 8) => {
                    let phase = ((x as i32 + shift) / 8) as usize % 5;
                    SEA + [0, 1, 2, 1, 0][phase]
                }
                (true, 6..=7) => SEA + 1,
                (true, 2..=5) => SEA,
                (true, _) => SEA + 3,
            };
            map.set_color(x, z, ink);
        }
        above = middle;
        middle = below;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::dimension::Dimension;
    use sculith_util::world_seed::Seed;
    use sha2::{Digest, Sha256};

    #[test]
    fn paper_shipwreck_preview_matches_seed_zero() {
        // Paper 26.4.1, naturally generated shipwreck map 0. Exclude structure
        // searches from this test so only the biome source and pixels are used.
        let generator = VanillaGenerator::new_with_all_settings(
            Seed(0),
            Dimension::OVERWORLD,
            None,
            None,
            Some(&[]),
        );
        let mut map = MapData::new(Dimension::OVERWORLD, 64, -448, 1);
        render_noise(&generator, &mut map);
        assert_eq!(
            hex::encode(Sha256::digest(map.colors.as_slice())),
            "6a195d7d80012cbe2a09e02a50d6d8ee4f0985e6195808e95126ed180ef6a3bd"
        );
        assert!(!map.fully_updated);
    }

    #[test]
    fn swamps_draw_open_water_stripes_and_leave_the_border_untouched() {
        let mut map = MapData::new(Dimension::OVERWORLD, 0, 0, 1);
        map.dirty = false;
        render_fixed(&Biome::BEACH, &mut map);
        assert!(!map.dirty);
        render_fixed(&Biome::MANGROVE_SWAMP, &mut map);
        assert!(map.dirty);
        assert_eq!(map.image_revision, 63 * 126);
        assert_eq!(map.colors[2 * 128], 0);
        assert_eq!(map.colors[2 * 128 + 1], 60);
        assert_eq!(map.colors[2 * 128 + 2], 61);
        assert_eq!(map.colors[2 * 128 + 10], 62);
        assert_eq!(map.colors[2 * 128 + 127], 0);
        assert_eq!(map.colors[3 * 128 + 10], 0);
        assert_eq!(map.colors[4 * 128 + 1], 60);
        render_fixed(&Biome::RIVER, &mut map);
        assert_eq!(map.image_revision, 63 * 126);
    }

    #[test]
    fn water_neighbors_include_diagonals_but_exclude_the_center() {
        let mut map = MapData::new(Dimension::OVERWORLD, -64, -320, 1);
        let center = 64 * 128 + 64;
        for wet in [false, true] {
            for neighbors in 0..=8 {
                map.colors[center] = 0;
                let mut remaining = neighbors;
                paint(&mut map, |x, z| {
                    if (x, z) == (-64, -320) {
                        return wet;
                    }
                    if (x + 64).abs() <= 2 && (z + 320).abs() <= 2 && remaining != 0 {
                        remaining -= 1;
                        return true;
                    }
                    false
                });
                let expected = if wet {
                    [63, 63, 60, 60, 60, 60, 61, 61, 61]
                } else {
                    [0, 107, 107, 107, 105, 105, 105, 105, 105]
                };
                assert_eq!(map.colors[center], expected[neighbors]);
            }
        }
    }
}

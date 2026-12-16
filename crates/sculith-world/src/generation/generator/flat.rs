use super::FlatLayer;
use crate::chunk_system::StagedChunkEnum;
use crate::generation::Seed;
use crate::generation::positions::chunk_pos::{start_block_x, start_block_z};
use crate::generation::proto_chunk::ProtoChunk;
use sculith_data::Block;
use sculith_data::dimension::Dimension;

pub struct FlatGenerator {
    pub seed: u64,
    pub dimension: Dimension,
    pub layers: Vec<FlatLayer>,
    pub biome: String,
}

impl FlatGenerator {
    #[must_use]
    pub const fn new(
        seed: Seed,
        dimension: Dimension,
        layers: Vec<FlatLayer>,
        biome: String,
    ) -> Self {
        Self {
            seed: seed.0,
            dimension,
            layers,
            biome,
        }
    }

    pub fn step_to_biomes(&self, chunk: &mut ProtoChunk) {
        let clean_biome = self.biome.strip_prefix("minecraft:").unwrap_or(&self.biome);
        let biome_id = sculith_data::chunk::Biome::from_name(clean_biome)
            .map_or(sculith_data::chunk::Biome::PLAINS.id, |b| b.id);
        chunk.flat_biome_map.fill(biome_id);
        chunk.stage = StagedChunkEnum::Biomes;
    }

    pub fn step_to_noise(&self, chunk: &mut ProtoChunk) {
        let start_x = start_block_x(chunk.x);
        let start_z = start_block_z(chunk.z);
        let fresh = chunk.has_empty_columns();
        let width = if fresh { 1 } else { 16 };
        let mut y = i32::from(chunk.bottom_y());
        let ceiling = y + i32::from(chunk.height());
        for layer in &self.layers {
            if y >= ceiling {
                break;
            }
            let state = Block::from_name(&layer.block)
                .map_or(Block::AIR.default_state, |b| b.default_state);
            for _ in 0..layer.height.min(ceiling - y) {
                for x in 0..width {
                    for z in 0..width {
                        chunk.set_block_state(start_x + x, y, start_z + z, state);
                    }
                }
                y += 1;
            }
        }
        if fresh {
            chunk.repeat_flat_column();
        }
        chunk.stage = StagedChunkEnum::Noise;
    }

    pub const fn step_to_surface(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Surface;
    }

    pub const fn step_to_carvers(&self, chunk: &mut ProtoChunk) {
        chunk.snapshot_wg_heightmaps();
        chunk.stage = StagedChunkEnum::Carvers;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::generator::WorldGenerator;

    #[test]
    fn flat_layers_match_individual_writes_and_preserve_existing_columns()
    -> Result<(), &'static str> {
        let layers = [
            ("bedrock", 1),
            ("dirt", 14),
            ("air", 2),
            ("water", 3),
            ("oak_leaves", 1),
            ("unknown_block", 1),
            ("stone", -1),
        ];
        let generator = FlatGenerator::new(
            Seed(0),
            Dimension::OVERWORLD,
            layers
                .iter()
                .map(|&(block, height)| FlatLayer {
                    block: block.to_owned(),
                    height,
                })
                .collect(),
            "plains".to_owned(),
        );
        let source = WorldGenerator::Flat(Box::new(generator));
        let WorldGenerator::Flat(generator) = &source else {
            return Err("flat generator required");
        };
        for reused in [false, true] {
            let mut actual = ProtoChunk::new(-2, 5, &source);
            let mut expected = ProtoChunk::new(-2, 5, &source);
            let min_y = i32::from(actual.bottom_y());
            if reused {
                for chunk in [&mut actual, &mut expected] {
                    chunk.set_block_state(-18, min_y + 25, 91, Block::STONE.default_state);
                    chunk.set_block_state(-26, min_y + 15, 82, Block::STONE.default_state);
                }
            }
            assert_eq!(actual.has_empty_columns(), !reused);
            generator.step_to_noise(&mut actual);
            for x in -32..-16 {
                for z in 80..96 {
                    let mut y = min_y;
                    for (block, height) in layers {
                        let state = Block::from_name(block)
                            .map_or(Block::AIR.default_state, |b| b.default_state);
                        for _ in 0..height {
                            expected.set_block_state(x, y, z, state);
                            y += 1;
                        }
                    }
                }
            }
            assert_eq!(actual.flat_block_map, expected.flat_block_map);
            assert_eq!(
                actual.flat_surface_height_map,
                expected.flat_surface_height_map
            );
            assert_eq!(
                actual.flat_ocean_floor_height_map,
                expected.flat_ocean_floor_height_map
            );
            assert_eq!(
                actual.flat_motion_blocking_height_map,
                expected.flat_motion_blocking_height_map
            );
            assert_eq!(
                actual.flat_motion_blocking_no_leaves_height_map,
                expected.flat_motion_blocking_no_leaves_height_map
            );
        }
        Ok(())
    }
}

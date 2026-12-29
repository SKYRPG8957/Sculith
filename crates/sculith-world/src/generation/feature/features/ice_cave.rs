//! Decorations for ice caves. Placement modifiers already supply the candidate
//! position, including the floor scan for crystals, snow and crevasses.
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{
    Block, BlockDirection, BlockId, BlockStateId,
    biome::Biome,
    block_properties::{Facing, IceCrystalProperties, SnowProperties},
    tag,
};
use sculith_util::{math::position::BlockPos, random::RandomGenerator};

mod cluster;
mod crevasse;
mod large;

#[cfg(test)]
mod tests;

pub enum IceCaveFeature {
    SnowLayers,
    IceCrystals,
    LargeIcicle,
    IcicleCluster,
    IceCrevasse,
}

impl IceCaveFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        // The placement biome filter applies to the origin. A column may cross
        // into another biome, but never into a missing chunk.
        if !available(chunk, pos)
            || chunk
                .get_biome_for_terrain_gen(pos.0.x, pos.0.y, pos.0.z)
                .id
                != Biome::ICE_CAVES.id
        {
            return false;
        }
        match self {
            Self::SnowLayers | Self::IceCrystals => self.place_on_floor(chunk, pos),
            Self::LargeIcicle => large::place(chunk, random, pos),
            Self::IcicleCluster => cluster::place(chunk, random, pos),
            Self::IceCrevasse => crevasse::place(chunk, random, pos),
        }
    }

    fn place_on_floor<T: GenerationCache>(&self, chunk: &mut T, pos: BlockPos) -> bool {
        if !air(chunk, pos) {
            return false;
        }
        let floor = state(chunk, pos.down());
        let id = floor.to_block_id();
        let placed = match self {
            Self::SnowLayers
                if !id.has_tag(tag::Block::MINECRAFT_CANNOT_SUPPORT_SNOW_LAYER)
                    && (id.has_tag(tag::Block::MINECRAFT_SUPPORT_OVERRIDE_SNOW_LAYER)
                        || floor.to_state().is_side_solid(BlockDirection::Up)
                        || (id == BlockId::SNOW
                            && SnowProperties::from_state_id(floor).layers == 8)) =>
            {
                Block::SNOW.default_state
            }
            Self::IceCrystals if id == BlockId::PACKED_ICE => IceCrystalProperties {
                facing: Facing::Up,
                waterlogged: false,
            }
            .to_state_id(&Block::ICE_CRYSTAL)
            .to_state(),
            _ => return false,
        };
        chunk.set_block_state(&pos.0, placed);
        true
    }
}

fn state<T: GenerationCache>(chunk: &T, pos: BlockPos) -> BlockStateId {
    GenerationCache::get_block_state(chunk, &pos.0)
}

fn air<T: GenerationCache>(chunk: &T, pos: BlockPos) -> bool {
    state(chunk, pos).to_state().is_air()
}

fn available<T: GenerationCache>(chunk: &T, pos: BlockPos) -> bool {
    let p = pos.0;
    (i32::from(chunk.bottom_y())..i32::from(chunk.top_y())).contains(&p.y)
        && chunk.try_get_proto_chunk(p.x >> 4, p.z >> 4).is_some()
}

fn air_or_water(id: BlockStateId) -> bool {
    id.to_state().is_air() || id.to_block_id() == BlockId::WATER
}

// The starting cell counts toward the scan range. A disallowed water cell
// stops the scan without becoming a floor or ceiling.
fn wall<T: GenerationCache>(
    chunk: &T,
    origin: BlockPos,
    step: i32,
    range: i32,
    through_water: bool,
) -> Option<BlockPos> {
    for i in 1..range {
        let pos = origin.add(0, i * step, 0);
        let block = state(chunk, pos);
        if block.to_block_id() == BlockId::WATER && !through_water {
            return None;
        }
        if !air_or_water(block) {
            return Some(pos);
        }
    }
    None
}

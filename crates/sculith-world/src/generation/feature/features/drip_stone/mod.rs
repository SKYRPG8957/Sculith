//! Common column scans and materials for dripstone and sulfur spikes.
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{
    Block, BlockDirection, BlockId, BlockState,
    block_properties::{PointedDripstoneLikeProperties, SpeleothemThickness, VerticalDirection},
    tag::{self, Taggable},
};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

pub mod cluster;
pub mod large;
pub mod small;

#[cfg(test)]
mod tests;

pub struct Base {
    pub block: &'static Block,
    pub replaceable: &'static [u16],
}

impl Base {
    fn supports(&self, id: BlockId) -> bool {
        self.block.id == id || self.replaceable.contains(&id.as_u16())
    }

    fn replace<T: GenerationCache>(&self, chunk: &mut T, pos: BlockPos) -> bool {
        if !self.replaceable.contains(&block(chunk, pos).as_u16()) {
            return false;
        }
        set(chunk, pos, self.block.default_state);
        true
    }
}

pub struct Speleothem {
    pub base: Base,
    pub pointed: &'static Block,
}

impl Speleothem {
    fn grow<T: GenerationCache>(
        &self,
        chunk: &mut T,
        root: BlockPos,
        direction: BlockDirection,
        height: i32,
        merged: bool,
    ) {
        if height <= 0 || !self.base.supports(block(chunk, root)) {
            return;
        }
        let vertical_direction = if direction == BlockDirection::Down {
            VerticalDirection::Down
        } else {
            VerticalDirection::Up
        };
        let mut pos = root;
        for remaining in (1..=height).rev() {
            pos = pos.offset(direction.to_offset());
            let properties = PointedDripstoneLikeProperties {
                vertical_direction,
                waterlogged: has_water(chunk, pos),
                thickness: match remaining {
                    1 if merged => SpeleothemThickness::TipMerge,
                    1 => SpeleothemThickness::Tip,
                    2 => SpeleothemThickness::Frustum,
                    _ if remaining == height => SpeleothemThickness::Base,
                    _ => SpeleothemThickness::Middle,
                },
            };
            set(chunk, pos, properties.to_state_id(self.pointed).to_state());
        }
    }
}

pub(super) fn block<T: GenerationCache>(chunk: &T, pos: BlockPos) -> BlockId {
    GenerationCache::get_block_state(chunk, &pos.0).to_block_id()
}

fn has_water<T: GenerationCache>(chunk: &T, pos: BlockPos) -> bool {
    chunk
        .get_fluid_and_fluid_state(&pos.0)
        .0
        .has_tag(&tag::Fluid::MINECRAFT_WATER)
}

fn set<T: GenerationCache>(chunk: &mut T, pos: BlockPos, state: &BlockState) {
    // A standalone ProtoChunk masks horizontal coordinates on write. Never
    // turn a missing neighbour into a placement on the opposite chunk edge.
    if (i32::from(chunk.bottom_y())..i32::from(chunk.top_y())).contains(&pos.0.y)
        && chunk
            .try_get_proto_chunk(pos.0.x >> 4, pos.0.z >> 4)
            .is_some()
    {
        chunk.set_block_state(&pos.0, state);
    }
}

const fn empty_or_water(id: BlockId) -> bool {
    matches!(
        id,
        BlockId::AIR | BlockId::CAVE_AIR | BlockId::VOID_AIR | BlockId::WATER
    )
}

struct Column {
    floor: Option<i32>,
    ceiling: Option<i32>,
}

fn scan<T: GenerationCache>(
    chunk: &T,
    pos: BlockPos,
    range: i32,
    boundary: impl Fn(BlockId) -> bool,
) -> Option<Column> {
    if !empty_or_water(block(chunk, pos)) {
        return None;
    }
    // The origin counts toward the search range. A non-replaceable wall
    // stops a scan even when it cannot serve as a support.
    let edge = |step| {
        for distance in 1..range {
            let candidate = pos.add(0, step * distance, 0);
            let id = block(chunk, candidate);
            if !empty_or_water(id) {
                return boundary(id).then_some(candidate.0.y);
            }
        }
        None
    };
    let ceiling = edge(1);
    let floor = edge(-1);
    (ceiling.is_some() || floor.is_some()).then_some(Column { floor, ceiling })
}

// These are the float distributions used by the two speleothem families.
// The normal draw must round its product before adding the mean.
pub enum Distribution {
    Constant(f32),
    Uniform {
        min: f32,
        max: f32,
    },
    ClampedNormal {
        mean: f32,
        deviation: f32,
        min: f32,
        max: f32,
    },
}

impl Distribution {
    fn sample(&self, random: &mut RandomGenerator) -> f32 {
        match *self {
            Self::Constant(value) => value,
            Self::Uniform { min, max } => random.next_inbetween_f32(min, max),
            Self::ClampedNormal {
                mean,
                deviation,
                min,
                max,
            } => (mean + random.next_gaussian() as f32 * deviation).clamp(min, max),
        }
    }
}

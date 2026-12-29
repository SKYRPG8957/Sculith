//! Ceiling-only icicles. Empty base replacement tags leave the roof unchanged.
use super::{air, air_or_water, available, state, wall};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{
    Block, BlockId,
    block_properties::{IcicleProperties, SpeleothemThickness, VerticalDirection},
};
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

const RADIUS: i32 = 6;

pub(super) fn hang_icicle<T: GenerationCache>(chunk: &mut T, roof: BlockPos, wanted: i32) -> bool {
    if state(chunk, roof).to_block_id() != BlockId::PACKED_ICE {
        return false;
    }
    let length = (1..=wanted)
        .take_while(|&i| {
            let pos = roof.down_height(i);
            available(chunk, pos) && air(chunk, pos)
        })
        .count() as i32;
    for i in 0..length {
        let props = IcicleProperties {
            attached: i == 0,
            thickness: match length - i {
                1 => SpeleothemThickness::Tip,
                2 => SpeleothemThickness::Frustum,
                _ if i == 0 => SpeleothemThickness::Base,
                _ => SpeleothemThickness::Middle,
            },
            vertical_direction: VerticalDirection::Down,
            waterlogged: false,
        };
        chunk.set_block_state(
            &roof.down_height(i + 1).0,
            props.to_state_id(&Block::ICICLE).to_state(),
        );
    }
    length > 0
}

pub(super) fn place<T: GenerationCache>(
    chunk: &mut T,
    random: &mut RandomGenerator,
    pos: BlockPos,
) -> bool {
    if !air_or_water(state(chunk, pos)) {
        return false;
    }
    let height = random.next_inbetween_i32(3, 5);
    let density = random.next_inbetween_f32(0.3, 0.7);
    for x in -RADIUS..=RADIUS {
        for z in -RADIUS..=RADIUS {
            let origin = pos.add(x, 0, z);
            if !available(chunk, origin) || !air(chunk, origin) {
                continue;
            }
            let Some(roof) = wall(chunk, origin, 1, 32, false) else {
                continue;
            };
            let edge = RADIUS - x.abs().max(z.abs());
            let chance = f64::from(0.1 + (edge.min(3) as f32 / 3.0) * 0.9);
            // Wetness, the floor attempt and tip merging are still sampled
            // even though this preset has no pools or floor growth.
            let _ = random.next_f32();
            let mut length = 0;
            if random.next_f64() < chance && state(chunk, roof).to_block_id() != BlockId::LAVA {
                let _ = random.next_inbetween_i32(2, 3);
                if random.next_f32() <= density {
                    let limit = wall(chunk, origin, -1, 32, false)
                        .map_or(height, |floor| height.min(roof.0.y - floor.0.y - 1));
                    let distance = (x.abs() + z.abs()).min(8);
                    let mean = (limit * (8 - distance)) as f32 / 16.0;
                    let sample = mean + random.next_gaussian() as f32 * 3.0;
                    length = sample.clamp(0.0, limit as f32) as i32;
                }
            }
            let _ = random.next_f64();
            let _ = random.next_bool();
            if length > 0 {
                hang_icicle(chunk, roof, length);
            }
        }
    }
    true
}

use super::{Speleothem, block, empty_or_water};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::BlockDirection;
use sculith_util::{
    math::position::BlockPos,
    random::{RandomGenerator, RandomImpl},
};

pub struct SmallDripstoneFeature {
    pub material: Speleothem,
    pub taller_dripstone: f32,
    pub directional_spread: f32,
    pub spread_radius2: f32,
    pub spread_radius3: f32,
}

impl SmallDripstoneFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if let Some(dir) = self.get_direction(chunk, pos, random) {
            let root_pos = pos.offset(dir.opposite().to_offset());
            self.gen_dripstone_blocks(chunk, root_pos, random);
            let next_pos = pos.offset(dir.to_offset());
            let height = if random.next_f32() < self.taller_dripstone
                && empty_or_water(block(chunk, next_pos))
            {
                2
            } else {
                1
            };
            self.material.grow(chunk, root_pos, dir, height, false);
            return true;
        }
        false
    }

    fn get_direction<T: GenerationCache>(
        &self,
        chunk: &T,
        pos: BlockPos,
        random: &mut RandomGenerator,
    ) -> Option<BlockDirection> {
        let up = self.material.base.supports(block(chunk, pos.up()));
        let down = self.material.base.supports(block(chunk, pos.down()));
        if up && down {
            return if random.next_bool() {
                Some(BlockDirection::Down)
            } else {
                Some(BlockDirection::Up)
            };
        }
        if up {
            return Some(BlockDirection::Down);
        }
        if down {
            return Some(BlockDirection::Up);
        }
        None
    }

    fn gen_dripstone_blocks<T: GenerationCache>(
        &self,
        chunk: &mut T,
        pos: BlockPos,
        random: &mut RandomGenerator,
    ) {
        self.material.base.replace(chunk, pos);
        for dir in BlockDirection::horizontal_worldgen() {
            if random.next_f32() > self.directional_spread {
                continue;
            }
            let pos = pos.offset(dir.to_offset());
            self.material.base.replace(chunk, pos);
            if random.next_f32() > self.spread_radius2 {
                continue;
            }
            let pos = pos.offset(BlockDirection::random(random).to_offset());
            self.material.base.replace(chunk, pos);
            if random.next_f32() > self.spread_radius3 {
                continue;
            }
            let pos = pos.offset(BlockDirection::random(random).to_offset());
            self.material.base.replace(chunk, pos);
        }
    }
}

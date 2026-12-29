use core::f32;

use sculith_data::{BlockDirection, BlockState, BlockStateId};
use sculith_util::{
    math::{lerp, position::BlockPos},
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;
use crate::{generation::rule::RuleTest, world::WorldPortalExt};

pub struct OreFeature {
    pub size: i32,
    pub discard_chance_on_air_exposure: f32,
    pub targets: Vec<OreTarget>,
}

pub struct OreTarget {
    pub target: RuleTest,
    pub state: &'static BlockState,
}

/// Inclusive voxel centres touched by one or more overlapping vein samples.
#[derive(Clone, Copy)]
struct Column {
    low: i32,
    high: i32,
}

impl Column {
    const EMPTY: Self = Self {
        low: i32::MAX,
        high: i32::MIN,
    };

    fn include(&mut self, centre: f64, half_height: f64, bounds: Self) {
        // The surface itself is excluded. Shift from block centres to integer Y
        // before taking the first and last strictly interior coordinates.
        let bottom = ((centre - 0.5 - half_height).floor() as i32 + 1).max(bounds.low);
        let top = ((centre - 0.5 + half_height).ceil() as i32 - 1).min(bounds.high);
        if bottom <= top {
            self.low = self.low.min(bottom);
            self.high = self.high.max(top);
        }
    }
}

struct Vein {
    min_x: i32,
    min_z: i32,
    width: i32,
    y: Column,
    columns: Vec<Column>,
}

impl Vein {
    fn sample(&mut self, x: f64, y: f64, z: f64, radius: f64) {
        let x0 = ((x - radius).floor() as i32).max(self.min_x);
        let x1 = ((x + radius).floor() as i32).min(self.min_x + self.width - 1);
        let z0 = ((z - radius).floor() as i32).max(self.min_z);
        let z1 = ((z + radius).floor() as i32).min(self.min_z + self.width - 1);
        let radius_sq = radius * radius;
        for bx in x0..=x1 {
            let dx = f64::from(bx) + 0.5 - x;
            let cross_section = radius_sq - dx * dx;
            if cross_section <= 0.0 {
                continue;
            }
            let row = (bx - self.min_x) * self.width;
            for bz in z0..=z1 {
                let dz = f64::from(bz) + 0.5 - z;
                let remaining = cross_section - dz * dz;
                if remaining > 0.0 {
                    let index = row + (bz - self.min_z);
                    self.columns[index as usize].include(y, remaining.sqrt(), self.y);
                }
            }
        }
    }
}

impl OreFeature {
    #[expect(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        _block_registry: &dyn WorldPortalExt,
        _min_y: i8,
        _height: u16,
        _feature: sculith_data::placed_feature::PlacedFeature,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        // Vanilla ore configurations have at most 64 samples.
        if !(1..=64).contains(&self.size) {
            return false;
        }
        let angle = f64::from(random.next_f32() * f32::consts::PI);
        let extent = f64::from(self.size) / 8.0;
        let margin = (extent * 0.5 + 0.5).ceil() as i32;
        let half_width = extent.ceil() as i32 + margin;
        let width = 2 * half_width;
        let min_x = pos.0.x - half_width;
        let min_z = pos.0.z - half_width;
        let start_y = pos.0.y + random.next_bounded_i32(3) - 2;
        let end_y = pos.0.y + random.next_bounded_i32(3) - 2;
        let lowest = pos.0.y - 2 - margin;
        // Only columns in the vein's footprint count. A taller block just
        // past either edge must not trigger the radius draws for this attempt.
        if !(min_x..min_x + width).any(|x| {
            (min_z..min_z + width).any(|z| lowest <= chunk.ocean_floor_wg_height_exclusive(x, z))
        }) {
            return false;
        }

        let mut vein = Vein {
            min_x,
            min_z,
            width,
            y: Column {
                low: i32::from(chunk.bottom_y()),
                high: i32::from(chunk.top_y()) - 1,
            },
            columns: vec![Column::EMPTY; (width * width) as usize],
        };
        let dx = angle.sin() * extent;
        let dz = angle.cos() * extent;
        let x = f64::from(pos.0.x);
        let z = f64::from(pos.0.z);
        for index in 0..self.size {
            let t = index as f32 / self.size as f32;
            let scale = random.next_f64() * f64::from(self.size) / 16.0;
            let radius = (f64::from(sculith_util::math::sin(f32::consts::PI * t) + 1.0) * scale)
                .midpoint(1.0);
            vein.sample(
                lerp(f64::from(t), x + dx, x - dx),
                lerp(f64::from(t), f64::from(start_y), f64::from(end_y)),
                lerp(f64::from(t), z + dz, z - dz),
                radius,
            );
        }
        self.place_columns(chunk, random, &vein)
    }

    fn place_columns<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        vein: &Vein,
    ) -> bool {
        // Air exposure consumes random values, so visit each block once in
        // X, Z, Y order, independently of the spheres that touched its column.
        let mut placed = false;
        for (index, span) in vein.columns.iter().enumerate() {
            if span.low > span.high {
                continue;
            }
            let x = vein.min_x + index as i32 / vein.width;
            let z = vein.min_z + index as i32 % vein.width;
            for y in span.low..=span.high {
                let pos = BlockPos::new(x, y, z);
                let state = GenerationCache::get_block_state(chunk, &pos.0);
                let Some(target) = self
                    .targets
                    .iter()
                    .find(|t| t.target.test(state, y, random))
                else {
                    continue;
                };
                if Self::should_not_discard(random, self.discard_chance_on_air_exposure)
                    || !Self::is_exposed_to_air(chunk, &pos)
                {
                    chunk.set_block_state(&pos.0, target.state);
                    placed = true;
                }
            }
        }
        placed
    }

    pub fn should_place<T: GenerationCache>(
        discard_chance: f32,
        chunk: &T,
        state: BlockStateId,
        random: &mut RandomGenerator,
        target: &OreTarget,
        pos: &BlockPos,
    ) -> bool {
        if !target.target.test(state, pos.0.y, random) {
            return false;
        }
        if Self::should_not_discard(random, discard_chance) {
            return true;
        }
        !Self::is_exposed_to_air(chunk, pos)
    }

    pub fn should_not_discard(random: &mut RandomGenerator, chance: f32) -> bool {
        if chance <= 0.0f32 {
            return true;
        }
        if chance >= 1.0f32 {
            return false;
        }
        random.next_f32() >= chance
    }

    pub fn is_exposed_to_air<T: GenerationCache>(chunk: &T, pos: &BlockPos) -> bool {
        for dir in BlockDirection::all() {
            if GenerationCache::get_block_state(chunk, &pos.offset(dir.to_offset()).0)
                .to_state()
                .is_air()
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::Column;

    #[test]
    fn height_gate_uses_exact_footprint_before_consuming_radius_draws() {
        use super::{OreFeature, OreTarget, RuleTest};
        use crate::generation::{
            get_world_gen, proto_chunk::ProtoChunk,
            proto_chunk_test::stage_parity::TestBlockRegistry,
        };
        use sculith_data::{Block, dimension::Dimension, placed_feature::PlacedFeature};
        use sculith_util::{
            math::position::BlockPos,
            random::{RandomGenerator, RandomImpl, worldgen_random::WorldgenRandom},
            world_seed::Seed,
        };

        let generator = get_world_gen(
            Seed(0),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let ore = OreFeature {
            size: 10,
            discard_chance_on_air_exposure: 0.0,
            targets: vec![OreTarget {
                target: RuleTest::AlwaysTrue,
                state: Block::COPPER_ORE.default_state,
            }],
        };
        // A size-ten vein centred on (8, 8) checks [4, 12) on both axes.
        // The lowest eligible ocean-floor height (first free Y) is 66.
        for (x, z, accepted) in [
            (12, 8, false),
            (8, 12, false),
            (12, 12, false),
            (4, 4, true),
            (11, 11, true),
        ] {
            let mut chunk = ProtoChunk::new(0, 0, &generator);
            chunk.set_block_state(x, 65, z, Block::STONE.default_state);
            chunk.snapshot_wg_heightmaps();
            let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(123));
            let mut expected = WorldgenRandom::from_seed(123);
            let _ = expected.next_f32();
            let _ = expected.next_bounded_i32(3);
            let _ = expected.next_bounded_i32(3);
            if accepted {
                for _ in 0..ore.size {
                    let _ = expected.next_f64();
                }
            }
            let placed = ore.generate(
                &mut chunk,
                &TestBlockRegistry,
                -64,
                384,
                PlacedFeature::OreCopper,
                &mut random,
                BlockPos::new(8, 70, 8),
            );
            assert_eq!(placed, accepted, "height column ({x}, {z})");
            assert_eq!(
                random.next_i64(),
                expected.next_i64(),
                "height column ({x}, {z})"
            );
        }
    }

    #[test]
    fn vein_columns_exclude_tangent_voxels_clip_to_build_height_and_merge() {
        let range = Column {
            low: -64,
            high: 319,
        };
        let mut span = Column::EMPTY;
        span.include(32.0, 0.5, range);
        assert!(span.low > span.high);
        span.include(-63.0, 2.5, range);
        assert_eq!((span.low, span.high), (-64, -62));
        span.include(-61.0, 1.0, range);
        assert_eq!((span.low, span.high), (-64, -61));
        span.include(325.0, 1.0, range);
        assert_eq!((span.low, span.high), (-64, -61));
        let mut top = Column::EMPTY;
        top.include(320.0, 1.0, range);
        assert_eq!((top.low, top.high), (319, 319));
    }
}

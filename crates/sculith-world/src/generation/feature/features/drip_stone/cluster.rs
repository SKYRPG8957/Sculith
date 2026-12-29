use super::{Column, Distribution, Speleothem, block, empty_or_water, has_water, scan, set};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{Block, BlockDirection, BlockId, tag};
use sculith_util::{
    math::{clamped_map, int_provider::IntProvider, position::BlockPos},
    random::{RandomGenerator, RandomImpl},
};

pub struct DripstoneClusterFeature {
    pub material: Speleothem,
    pub search_range: i32,
    pub height: IntProvider,
    pub radius: IntProvider,
    pub height_diff: i32,
    pub height_deviation: i32,
    pub layer_thickness: IntProvider,
    pub density: Distribution,
    pub wetness: Distribution,
    pub edge_chance: f32,
    pub edge_distance: i32,
    pub bias_distance: i32,
}

struct Cluster {
    height: i32,
    wetness: f32,
    density: f32,
    radius_x: i32,
    radius_z: i32,
}

impl DripstoneClusterFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        if !empty_or_water(block(chunk, pos)) {
            return false;
        }
        // The two radii are separate draws. Decoration shares one stream
        // across all candidates, including columns which produce no tips.
        let cluster = Cluster {
            height: self.height.get(random),
            wetness: self.wetness.sample(random),
            density: self.density.sample(random),
            radius_x: self.radius.get(random),
            radius_z: self.radius.get(random),
        };
        for dx in -cluster.radius_x..=cluster.radius_x {
            for dz in -cluster.radius_z..=cluster.radius_z {
                self.place_column(chunk, random, pos.add(dx, 0, dz), &cluster, dx, dz);
            }
        }
        true
    }

    fn place_column<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
        cluster: &Cluster,
        dx: i32,
        dz: i32,
    ) {
        let Some(mut column) = scan(chunk, pos, self.search_range, |_| true) else {
            return;
        };
        let at = |y| BlockPos::new(pos.0.x, y, pos.0.z);
        let edge = (cluster.radius_x - dx.abs()).min(cluster.radius_z - dz.abs());
        let chance = f64::from(clamped_map(
            edge as f32,
            0.0,
            self.edge_distance as f32,
            self.edge_chance,
            1.0,
        ));
        let distance = dx.abs() + dz.abs();

        // Roll for the pool and both sides even on open-ended columns.
        if random.next_f32() < cluster.wetness
            && let Some(y) = column.floor
            && self.can_place_pool(chunk, at(y))
        {
            set(chunk, at(y), Block::WATER.default_state);
            column.floor = Some(y - 1);
        }

        let mut upper = if random.next_f64() < chance
            && let Some(y) = column.ceiling
            && block(chunk, at(y)) != BlockId::LAVA
        {
            self.replace_layer(chunk, random, at(y), 1);
            let limit = column
                .floor
                .map_or(cluster.height, |floor| cluster.height.min(y - floor));
            self.sample_height(random, distance, cluster.density, limit)
        } else {
            0
        };
        let mut lower = if random.next_f64() < chance
            && let Some(y) = column.floor
            && block(chunk, at(y)) != BlockId::LAVA
        {
            self.replace_layer(chunk, random, at(y), -1);
            if column.ceiling.is_some() {
                (upper + random.next_inbetween_i32(-self.height_diff, self.height_diff)).max(0)
            } else {
                self.sample_height(random, distance, cluster.density, cluster.height)
            }
        } else {
            0
        };

        (upper, lower) = split_overlap(random, &column, upper, lower);
        if let Some(y) = column.ceiling {
            upper = available_height(chunk, at(y), -1, upper);
        }
        if let Some(y) = column.floor {
            lower = available_height(chunk, at(y), 1, lower);
        }
        let merged = random.next_bool()
            && upper > 0
            && lower > 0
            && column
                .ceiling
                .zip(column.floor)
                .is_some_and(|(top, bottom)| upper + lower == top - bottom - 1);

        if let Some(y) = column.ceiling {
            self.material
                .grow(chunk, at(y), BlockDirection::Down, upper, merged);
        }
        if let Some(y) = column.floor {
            self.material
                .grow(chunk, at(y), BlockDirection::Up, lower, merged);
        }
    }

    fn sample_height(
        &self,
        random: &mut RandomGenerator,
        distance: i32,
        density: f32,
        limit: i32,
    ) -> i32 {
        if random.next_f32() > density {
            return 0;
        }
        let mean = clamped_map(
            f64::from(distance),
            0.0,
            f64::from(self.bias_distance),
            f64::from(limit) / 2.0,
            0.0,
        ) as f32;
        Distribution::ClampedNormal {
            mean,
            deviation: self.height_deviation as f32,
            min: 0.0,
            max: limit as f32,
        }
        .sample(random) as i32
    }

    fn replace_layer<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        root: BlockPos,
        step: i32,
    ) {
        for depth in 0..self.layer_thickness.get(random) {
            if !self
                .material
                .base
                .replace(chunk, root.add(0, step * depth, 0))
            {
                break;
            }
        }
    }

    fn can_place_pool<T: GenerationCache>(&self, chunk: &T, pos: BlockPos) -> bool {
        let id = block(chunk, pos);
        if id == BlockId::WATER
            || id == self.material.base.block.id
            || id == self.material.pointed.id
            || has_water(chunk, pos.up())
        {
            return false;
        }
        let sealed = |p| {
            block(chunk, p).has_tag(tag::Block::MINECRAFT_BASE_STONE_OVERWORLD)
                || has_water(chunk, p)
        };
        BlockDirection::horizontal_worldgen()
            .into_iter()
            .all(|d| sealed(pos.offset(d.to_offset())))
            && sealed(pos.down())
    }
}

fn available_height<T: GenerationCache>(chunk: &T, root: BlockPos, step: i32, wanted: i32) -> i32 {
    (1..=wanted)
        .take_while(|&n| empty_or_water(block(chunk, root.add(0, n * step, 0))))
        .count() as i32
}

fn split_overlap(
    random: &mut RandomGenerator,
    column: &Column,
    upper: i32,
    lower: i32,
) -> (i32, i32) {
    if let Some((top, bottom)) = column.ceiling.zip(column.floor)
        && top - upper <= bottom + lower
    {
        // The split is the first ceiling block. The lower tip ends one
        // block below it, so either side may disappear in a narrow gap.
        let min = (top - upper).max(bottom + 1);
        let max = (bottom + lower).min(top - 1) + 1;
        let split = random.next_inbetween_i32(min, max);
        return (top - split, split - bottom - 1);
    }
    (upper, lower)
}

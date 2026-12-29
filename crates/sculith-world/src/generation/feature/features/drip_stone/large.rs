use super::{Base, Column, Distribution, block, empty_or_water, scan, set};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{Block, BlockId, tag};
use sculith_util::{
    math::{cos, int_provider::IntProvider, position::BlockPos, sin},
    random::{RandomGenerator, RandomImpl},
};

pub struct LargeDripstoneFeature {
    pub base: Base,
    pub search_range: i32,
    pub column_radius: IntProvider,
    pub height_scale: Distribution,
    pub radius_to_height: f32,
    pub stalactite_bluntness: Distribution,
    pub stalagmite_bluntness: Distribution,
    pub wind_speed: Distribution,
    pub min_radius_for_wind: i32,
    pub min_bluntness_for_wind: f32,
}

impl LargeDripstoneFeature {
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let Some(Column {
            floor: Some(floor),
            ceiling: Some(ceiling),
        }) = scan(chunk, pos, self.search_range, |id| {
            self.base.supports(id) || id == BlockId::LAVA
        })
        else {
            return false;
        };
        let gap = ceiling - floor - 1;
        if gap < 4 {
            return false;
        }
        // The cave limits the upper end of the radius distribution. Only
        // its bounds are used, even when the provider itself is clamped.
        let min = self.column_radius.get_min();
        let max =
            ((gap as f32 * self.radius_to_height) as i32).clamp(min, self.column_radius.get_max());
        let radius = random.next_inbetween_i32(min, max);
        let mut upper = Spire {
            root: BlockPos::new(pos.0.x, ceiling - 1, pos.0.z),
            step: -1,
            radius,
            bluntness: self.stalactite_bluntness.sample(random).into(),
            scale: self.height_scale.sample(random).into(),
        };
        let mut lower = Spire {
            root: BlockPos::new(pos.0.x, floor + 1, pos.0.z),
            step: 1,
            radius,
            bluntness: self.stalagmite_bluntness.sample(random).into(),
            scale: self.height_scale.sample(random).into(),
        };
        let wind = if radius >= self.min_radius_for_wind
            && upper.bluntness >= f64::from(self.min_bluntness_for_wind)
            && lower.bluntness >= f64::from(self.min_bluntness_for_wind)
        {
            let speed = self.wind_speed.sample(random);
            let angle = random.next_inbetween_f32(0.0, std::f32::consts::PI);
            Wind {
                origin_y: pos.0.y,
                max_offset: 16 - radius,
                dx: f64::from(cos(angle) * speed),
                dz: f64::from(sin(angle) * speed),
            }
        } else {
            Wind::default()
        };
        // Both roots must see the original cave, before either spire grows.
        let upper_fits = upper.find_root(chunk, &wind);
        let lower_fits = lower.find_root(chunk, &wind);
        if upper_fits {
            upper.place(chunk, random, &wind, self.base.block);
        }
        if lower_fits {
            lower.place(chunk, random, &wind, self.base.block);
        }
        true
    }
}

#[derive(Default)]
struct Wind {
    origin_y: i32,
    max_offset: i32,
    dx: f64,
    dz: f64,
}

impl Wind {
    fn offset(&self, pos: BlockPos) -> BlockPos {
        if self.max_offset <= 0 {
            return pos;
        }
        let delta = f64::from(self.origin_y - pos.0.y);
        let shift =
            |speed: f64| ((speed * delta).floor() as i32).clamp(-self.max_offset, self.max_offset);
        pos.add(shift(self.dx), 0, shift(self.dz))
    }
}

struct Spire {
    root: BlockPos,
    step: i32,
    radius: i32,
    bluntness: f64,
    scale: f64,
}

impl Spire {
    fn height(&self, distance: f32) -> i32 {
        const SHAPE: f64 = 0.384;
        let radius = f64::from(self.radius);
        let t = f64::from(distance).max(self.bluntness) / radius * SHAPE;
        let profile = 0.75 * t.powf(4.0 / 3.0) - t.powf(2.0 / 3.0) - (1.0 / 3.0) * t.ln();
        ((self.scale * profile).max(0.0) / SHAPE * radius) as i32
    }

    fn find_root<T: GenerationCache>(&mut self, chunk: &T, wind: &Wind) -> bool {
        while self.radius > 1 {
            for depth in 0..self.height(0.0).min(10) {
                let candidate = self.root.add(0, -self.step * depth, 0);
                if block(chunk, candidate) == BlockId::LAVA {
                    return false;
                }
                if embedded(chunk, wind.offset(candidate), self.radius) {
                    self.root = candidate;
                    return true;
                }
            }
            self.radius /= 2;
        }
        false
    }

    fn place<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        wind: &Wind,
        base: &Block,
    ) {
        for dx in -self.radius..=self.radius {
            for dz in -self.radius..=self.radius {
                let distance = ((dx * dx + dz * dz) as f32).sqrt();
                if distance > self.radius as f32 {
                    continue;
                }
                let mut height = self.height(distance);
                if height <= 0 {
                    continue;
                }
                if f64::from(random.next_f32()) < 0.2 {
                    height = (height as f32 * random.next_inbetween_f32(0.8, 1.0)) as i32;
                }
                let origin = self.root.add(dx, 0, dz);
                let limit = if self.step > 0 {
                    chunk.top_block_wg_height_exclusive(origin.0.x, origin.0.z)
                } else {
                    i32::MAX
                };
                let mut filled = false;
                for offset in 0..height {
                    let pos = origin.add(0, offset * self.step, 0);
                    if pos.0.y >= limit {
                        break;
                    }
                    let target = wind.offset(pos);
                    let id = block(chunk, target);
                    if open(id) {
                        set(chunk, target, base.default_state);
                        filled = true;
                    } else if filled && id.has_tag(tag::Block::MINECRAFT_BASE_STONE_OVERWORLD) {
                        break;
                    }
                }
            }
        }
    }
}

const fn open(id: BlockId) -> bool {
    empty_or_water(id) || matches!(id, BlockId::LAVA)
}

fn embedded<T: GenerationCache>(chunk: &T, center: BlockPos, radius: i32) -> bool {
    if open(block(chunk, center)) {
        return false;
    }
    let radius = radius as f32;
    let mut angle = 0.0;
    while angle < std::f32::consts::TAU {
        let dx = (cos(angle) * radius) as i32;
        let dz = (sin(angle) * radius) as i32;
        if open(block(chunk, center.add(dx, 0, dz))) {
            return false;
        }
        angle += 6.0 / radius;
    }
    true
}

//! Paired packed-ice spires. Wind offsets a whole horizontal slice, while
//! the surface height limit belongs to the unshifted column.
use super::{air_or_water, available, state, wall};
use crate::generation::proto_chunk::GenerationCache;
use sculith_data::{Block, BlockId, BlockStateId, tag};
use sculith_util::{
    math::{cos, position::BlockPos, sin},
    random::{RandomGenerator, RandomImpl},
};
use std::f32::consts::{PI, TAU};

struct Wind {
    y: i32,
    max: i32,
    x_speed: f64,
    z_speed: f64,
}

impl Wind {
    fn offset(&self, pos: BlockPos) -> BlockPos {
        let dy = f64::from(self.y - pos.0.y);
        let drift = |speed: f64| ((dy * speed).floor() as i32).clamp(-self.max, self.max);
        pos.add(drift(self.x_speed), 0, drift(self.z_speed))
    }
}

struct Spire {
    root: BlockPos,
    step: i32,
    radius: i32,
    bluntness: f64,
    scale: f64,
}

fn open(id: BlockStateId) -> bool {
    air_or_water(id) || id.to_block_id() == BlockId::LAVA
}

fn embedded<T: GenerationCache>(chunk: &T, center: BlockPos, radius: i32) -> bool {
    if !available(chunk, center) || open(state(chunk, center)) {
        return false;
    }
    let radius = radius as f32;
    let mut angle = 0.0;
    while angle < TAU {
        let point = center.add(
            (cos(angle) * radius) as i32,
            0,
            (sin(angle) * radius) as i32,
        );
        if !available(chunk, point) || open(state(chunk, point)) {
            return false;
        }
        angle += 6.0 / radius;
    }
    true
}

impl Spire {
    fn height(&self, distance: f32) -> i32 {
        // The tip is flattened before normalizing by the current root radius.
        let radius = f64::from(self.radius);
        let t = f64::from(distance).max(self.bluntness) / radius * 0.384;
        let profile = 0.75 * t.powf(4.0 / 3.0) - t.powf(2.0 / 3.0) - (1.0 / 3.0) * t.ln();
        ((self.scale * profile).max(0.0) / 0.384 * radius) as i32
    }

    fn anchor<T: GenerationCache>(&mut self, chunk: &T, wind: &Wind) -> bool {
        while self.radius > 1 {
            for i in 0..self.height(0.0).min(10) {
                let center = self.root.add(0, -self.step * i, 0);
                if state(chunk, center).to_block_id() == BlockId::LAVA {
                    return false;
                }
                if embedded(chunk, wind.offset(center), self.radius) {
                    self.root = center;
                    return true;
                }
            }
            self.radius /= 2;
        }
        false
    }

    fn grow<T: GenerationCache>(&self, chunk: &mut T, random: &mut RandomGenerator, wind: &Wind) {
        for x in -self.radius..=self.radius {
            for z in -self.radius..=self.radius {
                let distance = ((x * x + z * z) as f32).sqrt();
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
                let base = self.root.add(x, 0, z);
                if !available(chunk, base) {
                    continue;
                }
                if self.step > 0 {
                    let top = chunk.top_block_wg_height_exclusive(base.0.x, base.0.z);
                    height = height.min(top - base.0.y);
                }
                let mut started = false;
                for y in 0..height {
                    let pos = wind.offset(base.add(0, self.step * y, 0));
                    if !available(chunk, pos) {
                        break;
                    }
                    let id = state(chunk, pos);
                    if open(id) {
                        chunk.set_block_state(&pos.0, Block::PACKED_ICE.default_state);
                        started = true;
                    } else if started
                        && id
                            .to_block_id()
                            .has_tag(tag::Block::MINECRAFT_BASE_STONE_OVERWORLD)
                    {
                        break;
                    }
                }
            }
        }
    }
}

pub(super) fn place<T: GenerationCache>(
    chunk: &mut T,
    random: &mut RandomGenerator,
    pos: BlockPos,
) -> bool {
    if !air_or_water(state(chunk, pos)) {
        return false;
    }
    let end = |step| {
        wall(chunk, pos, step, 30, true).filter(|&p| {
            let id = state(chunk, p).to_block_id();
            id == BlockId::LAVA || id.has_tag(tag::Block::MINECRAFT_LARGE_ICICLE_REPLACEABLE)
        })
    };
    let (Some(roof), Some(floor)) = (end(1), end(-1)) else {
        return false;
    };
    let gap = roof.0.y - floor.0.y - 1;
    if gap < 4 {
        return false;
    }
    let limit = ((gap as f32 * 0.33) as i32).clamp(3, 16);
    let radius = random.next_inbetween_i32(3, limit);
    let mut upper = Spire {
        root: roof.down(),
        step: -1,
        radius,
        bluntness: f64::from(random.next_inbetween_f32(0.3, 0.9)),
        scale: f64::from(random.next_inbetween_f32(0.4, 2.0)),
    };
    let mut lower = Spire {
        root: floor.up(),
        step: 1,
        radius,
        bluntness: f64::from(random.next_inbetween_f32(0.4, 1.0)),
        scale: f64::from(random.next_inbetween_f32(0.4, 2.0)),
    };
    let (x_speed, z_speed) =
        if radius >= 4 && upper.bluntness.min(lower.bluntness) >= f64::from(0.6f32) {
            let speed = random.next_inbetween_f32(0.0, 0.3);
            let angle = random.next_inbetween_f32(0.0, PI);
            (f64::from(speed * cos(angle)), f64::from(speed * sin(angle)))
        } else {
            (0.0, 0.0)
        };
    let wind = Wind {
        y: pos.0.y,
        max: 16 - radius,
        x_speed,
        z_speed,
    };
    // Resolve both anchors against the undisturbed terrain.
    let top = upper.anchor(chunk, &wind);
    let bottom = lower.anchor(chunk, &wind);
    if top {
        upper.grow(chunk, random, &wind);
    }
    if bottom {
        lower.grow(chunk, random, &wind);
    }
    true
}

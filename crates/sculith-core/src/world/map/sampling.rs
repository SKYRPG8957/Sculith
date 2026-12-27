//! The colour buffer is shared by both editions. Only a player exploring the
//! source world reveals terrain. An unloaded column leaves the previous ink intact.
use super::{MapData, Player, World};
use sculith_data::map_color::MapColor;
use sculith_util::math::vector2::Vector2;
use sculith_world::chunk::ChunkHeightmapType;

struct Surface {
    color: u8,
    elevation: f64,
    depth: f64,
}

impl Surface {
    fn shade(&self, previous: Option<f64>, size: i32, odd: bool) -> u8 {
        if self.color == 0 {
            return 0;
        }
        let ink = if self.color == MapColor::WATER.id {
            let depth = self.depth * 0.1 + if odd { 0.2 } else { 0. };
            if depth < 0.5 {
                2
            } else {
                u8::from(depth <= 0.9)
            }
        } else {
            let slope = (self.elevation - previous.unwrap_or(self.elevation)) * 4.0
                / f64::from(size + 4)
                + if odd { 0.2 } else { -0.2 };
            if slope > 0.6 {
                2
            } else {
                u8::from(slope >= -0.6)
            }
        };
        self.color * 4 + ink
    }
}

fn sample(world: &World, x: i32, z: i32, size: i32) -> Option<Surface> {
    // One aligned map pixel never crosses a chunk boundary (1,2,4,8,16).
    let pos = Vector2::new(x >> 4, z >> 4);
    if (x + size - 1) >> 4 != pos.x || (z + size - 1) >> 4 != pos.y {
        return None;
    }
    world.level.read_chunk_sync(&pos, |chunk| {
        if world.dimension.has_ceiling {
            let noise = x.wrapping_add(z.wrapping_mul(231_871));
            let noise = noise
                .wrapping_mul(noise)
                .wrapping_mul(31_287_121)
                .wrapping_add(noise.wrapping_mul(11));
            return Surface {
                color: if (noise >> 20) & 1 == 0 {
                    MapColor::DIRT.id
                } else {
                    MapColor::STONE.id
                },
                elevation: 100.,
                depth: 0.,
            };
        }
        let bottom = world.dimension.min_y;
        let limit = bottom + world.dimension.height - 1;
        let mut colors = [0u16; 64];
        let mut common = 0;
        let mut height = 0;
        let mut water = 0;
        for bx in x..x + size {
            for bz in z..z + size {
                let local_x = (bx & 15) as usize;
                let local_z = (bz & 15) as usize;
                let at = |y: i32| {
                    chunk
                        .section
                        .get_block_absolute_y(local_x, y, local_z)
                        .map_or(0, |state| state.to_block().map_color)
                };
                let mut y = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(ChunkHeightmapType::WorldSurface, bx, bz, bottom);
                if y < bottom || y > limit {
                    y = limit;
                }
                let mut color = at(y);
                while color == 0 && y > bottom {
                    y -= 1;
                    color = at(y);
                }
                height += y;
                if color == MapColor::WATER.id {
                    while y > bottom && at(y - 1) == color {
                        water += 1;
                        y -= 1;
                    }
                }
                let index = usize::from(color);
                if index < colors.len() {
                    colors[index] += 1;
                    if colors[index] > colors[common] {
                        common = index;
                    }
                }
            }
        }
        let count = f64::from(size * size);
        Surface {
            color: common as u8,
            elevation: f64::from(height) / count,
            depth: f64::from(water) / count,
        }
    })
}

impl MapData {
    /// Survey one sixteenth of the columns on each game tick.
    pub fn update(&mut self, player: &Player) {
        let world = player.world();
        let at = player.position();
        let tick = player
            .tick_counter
            .load(std::sync::atomic::Ordering::Relaxed);
        self.survey(
            &world,
            at.x.floor() as i32,
            at.z.floor() as i32,
            tick.rem_euclid(16),
        );
    }

    fn survey(&mut self, world: &World, x: i32, z: i32, phase: i32) {
        if self.locked || !self.belongs_to(world) || !(0..=4).contains(&self.scale) {
            return;
        }
        let size = 1i32 << self.scale;
        let r = if world.dimension.has_ceiling { 64 } else { 128 } / size;
        let mx = x
            .saturating_sub(self.center_x)
            .div_euclid(size)
            .saturating_add(64);
        let mz = z
            .saturating_sub(self.center_z)
            .div_euclid(size)
            .saturating_add(64);
        if !(-r..128 + r).contains(&mx) || !(-r..128 + r).contains(&mz) {
            return;
        }
        for i in (phase..128).step_by(16) {
            if (i - mx).abs() > r {
                continue;
            }
            let Some(wx) = self.center_x.checked_add((i - 64) * size) else {
                continue;
            };
            if !(-30_000_000..30_000_000).contains(&wx) {
                continue;
            }
            let mut last = None;
            for j in (mz - r).max(0)..(mz + r + 1).min(128) {
                let d = (i - mx).pow(2) + (j - mz).pow(2);
                if d >= r * r {
                    continue;
                }
                let Some(wz) = self.center_z.checked_add((j - 64) * size) else {
                    continue;
                };
                if !(-30_000_000..30_000_000).contains(&wz) {
                    continue;
                }
                let Some(surface) = sample(world, wx, wz, size) else {
                    last = None;
                    continue;
                };
                let odd = (i + j) & 1 != 0;
                if d < (r - 2).pow(2) || odd {
                    let color = surface.shade(last, size, odd);
                    self.set_color(i as usize, j as usize, color);
                }
                last = Some(surface.elevation);
            }
        }
        if phase == 15 {
            self.fully_updated = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hills_use_the_palette_shades_and_transparent_air_stays_clear() {
        let mut surface = Surface {
            color: MapColor::COLOR_RED.id,
            elevation: 65.,
            depth: 0.,
        };
        assert_eq!(surface.shade(None, 1, false), 113);
        assert_eq!(surface.shade(Some(63.), 1, false), 114);
        assert_eq!(surface.shade(Some(68.), 1, true), 112);
        surface.color = MapColor::WATER.id;
        assert_eq!(surface.shade(None, 1, false) % 4, 2);
        surface.depth = 12.;
        assert_eq!(surface.shade(None, 1, true) % 4, 0);
        surface.color = 0;
        assert_eq!(surface.shade(None, 1, true), 0);
    }
}

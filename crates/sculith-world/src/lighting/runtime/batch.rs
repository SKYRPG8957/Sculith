//! Resolve overlapping /fill light fronts once, using the final block palette.
//! No chunk is generated here. If an edit cannot be pinned as one bounded volume,
//! the ordinary runtime engine is still responsible for those positions.

use super::DynamicLightEngine;
use crate::chunk::ChunkLight;
use crate::chunk::io::Dirtiable;
use crate::chunk::palette::BlockPalette;
use crate::level::{Level, SyncChunk};
use crate::lighting::{SkyShape, sky_filter};
use sculith_config::lighting::LightingEngineConfig;
use sculith_data::BlockState;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;
use sculith_util::shard_map::TryResult;
use std::sync::{Arc, MutexGuard, RwLockReadGuard};

// A horizontal step always loses at least one level. Full sunlight, by
// contrast, can travel all the way down to the bottom of the dimension.
const EDGE: usize = BlockPalette::SIZE;
const MAX_CELLS: usize = 4 * 1024 * 1024;
const BORDER: u8 = u8::MAX;
const SKY: usize = 0;
const BLOCK: usize = 1;

#[derive(Clone, Copy)]
struct Cell {
    light: [u8; 2],
    opacity: u8,
    emission: u8,
    shape: SkyShape,
}

impl Cell {
    const CLOSED: Self = Self {
        light: [0; 2],
        opacity: BORDER,
        emission: 0,
        shape: SkyShape::Open,
    };

    #[inline]
    const fn from_state(state: &BlockState, light: [u8; 2]) -> Self {
        let (opacity, shape) = sky_filter(state);
        Self {
            light,
            opacity,
            emission: state.luminance,
            shape,
        }
    }

    #[inline]
    fn incoming<const KIND: usize>(self, level: u8, down: bool) -> u8 {
        if KIND == SKY {
            if self.shape == SkyShape::Solid {
                return 0;
            }
            super::sky_at_opacity(level, down, self.opacity)
        } else {
            level.saturating_sub(self.opacity.max(1))
        }
    }
}

struct Volume {
    cells: Vec<Cell>,
    width: usize,
    plane: usize,
    height: usize,
    min_x: i32,
    min_z: i32,
    bottom: i32,
}

struct RegionChunk<'a> {
    chunk: &'a SyncChunk,
    blocks: RwLockReadGuard<'a, Box<[BlockPalette]>>,
    light: MutexGuard<'a, ChunkLight>,
}

impl<'a> RegionChunk<'a> {
    fn pin(chunk: &'a SyncChunk) -> Option<Self> {
        let blocks = chunk.section.block_sections.try_read()?;
        let light = chunk.light_engine.try_lock().ok()?;
        Some(Self {
            chunk,
            blocks,
            light,
        })
    }
}

impl Volume {
    fn new(changes: &[BlockPos], bottom: i32, top: i32) -> Option<Self> {
        let mut lo = changes.first()?.0;
        let mut hi = lo;
        for p in changes {
            lo.x = lo.x.min(p.0.x);
            lo.z = lo.z.min(p.0.z);
            hi.x = hi.x.max(p.0.x);
            hi.z = hi.z.max(p.0.z);
            hi.y = hi.y.max(p.0.y);
        }
        // One complete chunk of padding, then a sentinel cell on every face.
        let min_x = (lo.x >> 4) - 1;
        let min_z = (lo.z >> 4) - 1;
        let span = |low, high: i32| {
            usize::try_from((high >> 4) + 2 - low)
                .ok()?
                .checked_mul(EDGE)?
                .checked_add(2)
        };
        let width = span(min_x, hi.x)?;
        let plane = width.checked_mul(span(min_z, hi.z)?)?;
        let ceiling = hi.y.saturating_add(17).min(top);
        let height = usize::try_from(ceiling.checked_sub(bottom)?).ok()?;
        let len = plane.checked_mul(height.checked_add(2)?)?;
        if height == 0 || len > MAX_CELLS {
            return None;
        }
        let mut cells = vec![Cell::CLOSED; len];
        if ceiling == top {
            for cell in &mut cells[len - plane..] {
                cell.light[SKY] = 15;
            }
        }
        Some(Self {
            cells,
            width,
            plane,
            height,
            min_x,
            min_z,
            bottom,
        })
    }

    const fn index(&self, x: i32, y: i32, z: i32) -> usize {
        (y - self.bottom + 1) as usize * self.plane
            + (z - self.min_z * 16 + 1) as usize * self.width
            + (x - self.min_x * 16 + 1) as usize
    }

    fn pin_chunks(&self, level: &Level) -> Vec<SyncChunk> {
        let nx = (self.width - 2) / EDGE;
        let nz = (self.plane / self.width - 2) / EDGE;
        let mut chunks = Vec::with_capacity(nx * nz);
        for z in 0..nz {
            for x in 0..nx {
                let key = Vector2::new(self.min_x + x as i32, self.min_z + z as i32);
                if let Some(chunk) = level.read_chunk_sync(&key, Arc::clone) {
                    chunks.push(chunk);
                }
            }
        }
        chunks
    }

    fn load(&mut self, view: &RegionChunk<'_>, sky: bool) -> Option<()> {
        if view.chunk.section.min_y > self.bottom {
            return None;
        }
        let start = self.index(view.chunk.x * 16, self.bottom, view.chunk.z * 16);
        for y in 0..self.height {
            let relative = y + (self.bottom - view.chunk.section.min_y) as usize;
            let section = relative / EDGE;
            let blocks = view.blocks.get(section)?;
            let block = view.light.block_light.get(section)?;
            let sunlight = view.light.sky_light.get(section);
            if sky && sunlight.is_none() {
                return None;
            }
            for z in 0..EDGE {
                let i = start + y * self.plane + z * self.width;
                for (x, cell) in self.cells[i..i + EDGE].iter_mut().enumerate() {
                    let state = blocks.get(x, relative % EDGE, z).to_state();
                    *cell = Cell::from_state(
                        state,
                        [
                            sunlight.map_or(0, |s| s.get(x, relative % EDGE, z)),
                            block.get(x, relative % EDGE, z),
                        ],
                    );
                }
            }
        }
        Some(())
    }

    fn publish(&self, view: &mut RegionChunk<'_>, sky: bool) {
        let start = self.index(view.chunk.x * 16, self.bottom, view.chunk.z * 16);
        let mut dirty = false;
        for y in 0..self.height {
            let relative = y + (self.bottom - view.chunk.section.min_y) as usize;
            let section = relative / EDGE;
            let light = &mut *view.light;
            let block = &mut light.block_light[section];
            let mut sunlight = light.sky_light.get_mut(section);
            for z in 0..EDGE {
                let i = start + y * self.plane + z * self.width;
                for (x, cell) in self.cells[i..i + EDGE].iter().enumerate() {
                    if block.get(x, relative % EDGE, z) != cell.light[BLOCK] {
                        block.set(x, relative % EDGE, z, cell.light[BLOCK]);
                        dirty = true;
                    }
                    if sky
                        && let Some(s) = sunlight.as_deref_mut()
                        && s.get(x, relative % EDGE, z) != cell.light[SKY]
                    {
                        s.set(x, relative % EDGE, z, cell.light[SKY]);
                        dirty = true;
                    }
                }
            }
        }
        if dirty {
            view.chunk.mark_dirty(true);
        }
    }

    #[inline]
    const fn neighbors(&self, i: usize) -> [usize; 6] {
        [
            i - self.plane,
            i + self.plane,
            i - 1,
            i + 1,
            i - self.width,
            i + self.width,
        ]
    }

    #[inline]
    fn light_between<const KIND: usize>(&self, from: usize, to: usize) -> u8 {
        let down = from == to + self.plane;
        if KIND == SKY
            && ((down && self.cells[from].shape == SkyShape::Bottom)
                || (to == from + self.plane && self.cells[to].shape == SkyShape::Bottom))
        {
            return 0;
        }
        self.cells[to].incoming::<KIND>(self.cells[from].light[KIND], down)
    }

    /// Remove the old contribution of all sources before relighting. Processing
    /// level 15 first lets a newly uncovered shaft settle in one downward pass.
    fn relight<const KIND: usize>(&mut self, changed: &[usize]) {
        let mut affected = Vec::with_capacity(changed.len());
        for &i in changed {
            affected.push((i, std::mem::take(&mut self.cells[i].light[KIND])));
        }
        let mut next = 0;
        while next < affected.len() {
            let (i, old) = affected[next];
            next += 1;
            if old <= 1 {
                continue;
            }
            for n in self.neighbors(i) {
                let neighbor = &mut self.cells[n];
                let value = neighbor.light[KIND];
                if neighbor.opacity == BORDER || value == 0 {
                    continue;
                }
                if value < old || (KIND == SKY && old == 15 && n == i - self.plane) {
                    neighbor.light[KIND] = 0;
                    affected.push((n, value));
                }
            }
        }

        let mut queues: [Vec<usize>; 16] = std::array::from_fn(|_| Vec::new());
        for (i, _) in affected {
            let cell = self.cells[i];
            let mut value = if KIND == SKY { 0 } else { cell.emission };
            for n in self.neighbors(i) {
                let light = self.cells[n].light[KIND];
                if light > value {
                    value = value.max(self.light_between::<KIND>(n, i));
                }
            }
            self.cells[i].light[KIND] = value;
            if value > 1 {
                queues[usize::from(value)].push(i);
            }
        }
        for level in (2u8..=15).rev() {
            while let Some(i) = queues[usize::from(level)].pop() {
                if self.cells[i].light[KIND] != level {
                    continue;
                }
                for n in self.neighbors(i) {
                    let neighbor = self.cells[n];
                    if neighbor.light[KIND] >= level || neighbor.opacity == BORDER {
                        continue;
                    }
                    let new = self.light_between::<KIND>(i, n);
                    if new > neighbor.light[KIND] {
                        self.cells[n].light[KIND] = new;
                        if new > 1 {
                            queues[usize::from(new)].push(n);
                        }
                    }
                }
            }
        }
    }
}

impl DynamicLightEngine {
    /// Publish an edit's lighting before the fill's final neighbour pass.
    pub fn update_lighting_batch(&self, level: &Arc<Level>, changes: &[BlockPos]) {
        if changes.len() >= 64
            && level.lighting_config == LightingEngineConfig::Default
            && self.try_batch(level, changes).is_some()
        {
            return;
        }
        for &pos in changes {
            self.update_lighting_at(level, pos);
        }
    }

    fn try_batch(&self, level: &Arc<Level>, changes: &[BlockPos]) -> Option<()> {
        let sky = level.world_gen.load().dimension().has_skylight;
        let bottom = if sky {
            self.min_y
        } else {
            let first = changes.iter().map(|p| p.0.y).min()?;
            self.min_y.max(first.saturating_sub(16))
        };
        let Some(mut volume) = Volume::new(changes, bottom, self.max_y) else {
            if changes.len() < 128 {
                return None;
            }
            // A wide or high edit may exceed the scratch limit. Each half still
            // includes the surrounding light halo and sees the preceding write.
            let (a, b) = changes.split_at(changes.len() / 2);
            self.update_lighting_batch(level, a);
            self.update_lighting_batch(level, b);
            return Some(());
        };
        let chunks = volume.pin_chunks(level);
        // Pin loaded palettes and both light layers. Never block while acquiring
        // another chunk's lock. A failed attempt has made no changes.
        let _runtime = self.try_pin_local_update()?;
        let mut views = chunks
            .iter()
            .map(RegionChunk::pin)
            .collect::<Option<Vec<_>>>()?;
        for view in &views {
            volume.load(view, sky)?;
        }
        let mut indices = Vec::with_capacity(changes.len());
        for p in changes {
            if !(self.min_y..self.max_y).contains(&p.0.y) {
                return None;
            }
            let i = volume.index(p.0.x, p.0.y, p.0.z);
            if volume.cells[i].opacity == BORDER {
                return None;
            }
            indices.push(i);
        }
        volume.relight::<BLOCK>(&indices);
        if sky {
            volume.relight::<SKY>(&indices);
        }
        // An Arc keeps the old data alive, not its membership in the level.
        // Revalidate every identity before the first write and pin it through
        // the dirty marks. Never wait on a shard while holding palette guards.
        let mut pins = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            let key = Vector2::new(chunk.x, chunk.z);
            let TryResult::Present(pin) = level.loaded_chunks.try_get(&key) else {
                return None;
            };
            if !Arc::ptr_eq(pin.value(), chunk) {
                return None;
            }
            pins.push(pin);
        }
        for v in &mut views {
            volume.publish(v, sky);
        }
        drop(pins);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::math::vector3::Vector3;

    const AIR: Cell = Cell {
        opacity: 0,
        emission: 0,
        shape: SkyShape::Open,
        light: [15, 0],
    };
    const STONE: Cell = Cell {
        opacity: 15,
        emission: 0,
        shape: SkyShape::Open,
        light: [0, 0],
    };

    #[test]
    fn direct_sky_loses_only_the_opacity_of_a_translucent_surface() {
        let water = Cell { opacity: 1, ..AIR };
        assert_eq!(water.incoming::<SKY>(15, true), 14);
        assert_eq!(water.incoming::<SKY>(15, false), 13);
        assert_eq!(water.incoming::<SKY>(14, true), 12);
        let solid = Cell {
            shape: SkyShape::Solid,
            ..water
        };
        assert_eq!(solid.incoming::<SKY>(15, true), 0);
        assert_eq!(solid.incoming::<BLOCK>(15, true), 14);
    }

    fn room() -> Option<Volume> {
        let mut volume = Volume::new(&[BlockPos(Vector3::new(0, 0, 0))], -32, 16)?;
        for y in -32..16 {
            for x in -16..32 {
                for z in -16..32 {
                    let i = volume.index(x, y, z);
                    volume.cells[i] = AIR;
                }
            }
        }
        Some(volume)
    }

    #[test]
    fn detector_receives_direct_sky_but_shades_the_cell_below() -> Result<(), &'static str> {
        let mut vol = room().ok_or("small test volume unavailable")?;
        let sensor = vol.index(0, 2, 0);
        let below = vol.index(0, 1, 0);
        let above = vol.index(0, 3, 0);
        let state = sculith_data::Block::DAYLIGHT_DETECTOR.default_state;
        vol.cells[sensor] = Cell::from_state(state, [15, 0]);
        vol.relight::<SKY>(&[sensor]);
        assert_eq!(vol.cells[sensor].light[SKY], 15);
        assert_eq!(vol.cells[below].light[SKY], 14);

        vol.cells[above].opacity = 15;
        vol.relight::<SKY>(&[above]);
        assert_eq!(vol.cells[sensor].light[SKY], 14);
        vol.cells[above].opacity = 0;
        vol.relight::<SKY>(&[above]);
        assert_eq!(vol.cells[sensor].light[SKY], 15);
        assert_eq!(vol.cells[below].light[SKY], 14);

        vol.cells[sensor] = AIR;
        vol.relight::<SKY>(&[sensor]);
        assert_eq!(vol.cells[below].light[SKY], 15);
        Ok(())
    }

    #[test]
    fn roof_shades_nearby_columns_and_uncovering_restores_direct_sun() -> Result<(), &'static str> {
        let mut vol = room().ok_or("small test volume unavailable")?;
        let mut roof = Vec::new();
        for x in -8..=8 {
            for z in -8..=8 {
                let i = vol.index(x, 7, z);
                vol.cells[i].opacity = 15;
                roof.push(i);
            }
        }
        vol.relight::<SKY>(&roof);
        for y in [-32, -1, 6] {
            assert_eq!(vol.cells[vol.index(0, y, 0)].light[SKY], 6);
            assert_eq!(vol.cells[vol.index(8, y, 0)].light[SKY], 14);
            assert_eq!(vol.cells[vol.index(9, y, 0)].light[SKY], 15);
        }
        for &i in &roof {
            vol.cells[i].opacity = 0;
        }
        vol.relight::<SKY>(&roof);
        for y in -32..=7 {
            for x in -8..=8 {
                assert_eq!(vol.cells[vol.index(x, y, 0)].light[SKY], 15);
            }
        }
        Ok(())
    }

    #[test]
    fn overlapping_lamps_relight_across_a_chunk_boundary_and_stop_at_walls()
    -> Result<(), &'static str> {
        let mut vol = room().ok_or("small test volume unavailable")?;
        let a = vol.index(-2, 0, 0);
        let b = vol.index(2, 0, 0);
        vol.cells[a].emission = 15;
        vol.cells[b].emission = 12;
        let wall = vol.index(-2, 0, 1);
        vol.cells[wall] = STONE;
        vol.relight::<BLOCK>(&[a, b]);
        assert_eq!(vol.cells[vol.index(0, 0, 0)].light[BLOCK], 13);
        assert_eq!(vol.cells[wall].light[BLOCK], 0);
        vol.cells[a].emission = 0;
        vol.relight::<BLOCK>(&[a]);
        assert_eq!(vol.cells[vol.index(0, 0, 0)].light[BLOCK], 10);
        assert_eq!(vol.cells[a].light[BLOCK], 8);
        assert_eq!(vol.cells[b].light[BLOCK], 12);
        vol.cells[b].emission = 0;
        vol.relight::<BLOCK>(&[b]);
        assert!(vol.cells.iter().all(|c| c.light[BLOCK] == 0));
        Ok(())
    }

    #[test]
    fn oversized_light_volumes_fall_back_before_allocating() {
        let line = [
            BlockPos(Vector3::new(-32768, 0, 0)),
            BlockPos(Vector3::new(-1, 0, 0)),
        ];
        assert!(Volume::new(&line, -64, 320).is_none());
    }
    // Compare an incremental edit with a full recomputation in a room whose
    // only external light is the sky. Corner cases include overlapping sources
    // and partial opacity on either side of a section boundary.
    #[test]
    fn mixed_edits_match_fresh_light_from_all_sources() -> Result<(), &'static str> {
        let mut grid = room().ok_or("test volume")?;
        for turn in 0..8 {
            let mut changed = Vec::new();
            for n in 0..48 {
                let i = grid.index(
                    (n * 17 + turn * 3) % 26 - 6,
                    (n * 19 + turn) % 25 - 15,
                    (n * 13 + turn * 5) % 23 - 5,
                );
                let opacity = [0, 15, 0, 1, 3, 15, 0][(turn + n) as usize % 7];
                let cell = &mut grid.cells[i];
                cell.opacity = opacity;
                cell.emission = if n % 11 == 0 { 13 } else { 0 };
                changed.push(i);
            }
            grid.relight::<SKY>(&changed);
            grid.relight::<BLOCK>(&changed);
            let original = grid.cells.clone();
            let mut every = Vec::new();
            for (i, c) in grid.cells.iter_mut().enumerate() {
                if c.opacity != BORDER {
                    c.light = [0; 2];
                    every.push(i);
                }
            }
            grid.relight::<BLOCK>(&every);
            grid.relight::<SKY>(&every);
            for (a, b) in grid.cells.iter().zip(original) {
                assert_eq!(a.light, b.light);
            }
        }
        Ok(())
    }
}

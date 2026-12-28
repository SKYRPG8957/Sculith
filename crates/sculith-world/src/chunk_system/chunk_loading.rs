use super::{ChunkLevel, ChunkPos, HashMapType, LevelChannel};
use crate::chunk_system::chunk_state::StagedChunkEnum; // Fixed path
use sculith_data::chunk_view_lut::{MAX_CHEBYSHEV_RADIUS, get_chebyshev_ring};
use std::cmp::min;
use std::collections::hash_map::Entry;
use std::fmt::Write;
use std::sync::Arc;
use tracing::debug;

// Generation tickets include a border beyond the view distance. The lookup
// table clamps larger radii to its last ring, which would leave the rest empty.
fn ticket_ring(radius: u8) -> impl Iterator<Item = (i32, i32)> {
    let (offsets, edge) = if radius <= MAX_CHEBYSHEV_RADIUS {
        (get_chebyshev_ring(radius), 0)
    } else {
        (&[][..], i32::from(radius))
    };
    let cached = offsets.iter().map(|&(x, z)| (i32::from(x), i32::from(z)));
    // Rotate one half-open side so every corner appears exactly once.
    cached.chain((-edge..edge).flat_map(move |i| [(-edge, i), (edge, -i), (i, edge), (-i, -edge)]))
}

const fn source_cell(pos: ChunkPos) -> ChunkPos {
    ChunkPos::new(pos.x >> 4, pos.y >> 4)
}

pub struct ChunkLoading {
    pub is_priority_dirty: bool,
    levels_dirty: bool,
    // An upper bound for every live ticket. Removal may leave it wider
    // than necessary, which can only add candidates to the exact test.
    widest_radius: u8,
    source_cells: HashMapType<ChunkPos, Vec<ChunkPos>>,
    distances: Option<(u64, ChunkLevel)>,
    pub pos_level: ChunkLevel,
    // Short-lived readers keep published terrain available without adding
    // simulation tickets or changing the generation priority of its neighbors.
    pub(crate) terrain_readers: HashMapType<ChunkPos, usize>,
    change: HashMapType<ChunkPos, (StagedChunkEnum, StagedChunkEnum)>,
    /// Update through [`Self::add_ticket`] and [`Self::remove_ticket`] to keep the index current.
    pub ticket: HashMapType<ChunkPos, Vec<i8>>,
    pub high_priority: Vec<ChunkPos>,
    pub sender: Arc<LevelChannel>,
}

impl ChunkLoading {
    // pub const FULL_CHUNK_LEVEL: i8 = 33;
    pub const FULL_CHUNK_LEVEL: i8 = 43;
    pub const MAX_LEVEL: i8 = 49; // level 49 will be unloaded.
    fn debug_check_error(&self) -> bool {
        let mut temp = ChunkLevel::default();
        for (ticket_pos, levels) in &self.ticket {
            let Some(&level) = levels.iter().min() else {
                continue;
            };
            for (r, ring_level) in (0..).zip(level..Self::MAX_LEVEL) {
                for (dx, dy) in ticket_ring(r) {
                    let new_pos = ticket_pos.add_raw(dx, dy);
                    let i = temp.entry(new_pos).or_insert(Self::MAX_LEVEL);
                    *i = min(*i, ring_level);
                }
            }
        }
        if temp.len() != self.pos_level.len() {
            debug!("temp: \n{temp:?}");
            debug!("pos_level: \n{:?}", self.pos_level);
        }
        assert_eq!(temp.len(), self.pos_level.len());
        for val in &temp {
            if val
                != self
                    .pos_level
                    .get_key_value(val.0)
                    .expect("key value exists")
            {
                Self::dump_level_debug(
                    &self.high_priority,
                    &self.pos_level,
                    val.0.x - 40,
                    val.0.x + 40,
                    val.0.y - 40,
                    val.0.y + 40,
                );
            }
            assert_eq!(
                val,
                self.pos_level
                    .get_key_value(val.0)
                    .expect("key value exists")
            );
        }
        true
    }
    pub fn dump_level_debug(
        pri: &[ChunkPos],
        map: &ChunkLevel,
        sx: i32,
        tx: i32,
        sy: i32,
        ty: i32,
    ) {
        debug!("high_priority {pri:?}");

        let mut header = "X/Y".to_string();
        for y in sy..=ty {
            let _ = write!(header, "{y:4}");
        }

        let grid: String = (sx..=tx)
            .map(|x| {
                let mut row = format!("{x:3}");
                let mut cols = String::new();
                for y in sy..=ty {
                    let _ = write!(
                        cols,
                        "{:4}",
                        map.get(&ChunkPos::new(x, y)).unwrap_or(&Self::MAX_LEVEL)
                    );
                }
                row.push_str(&cols);
                row
            })
            .collect::<Vec<_>>()
            .join("\n");

        debug!("\nloading level:\n{header}\n{grid}");
    }

    #[inline]
    #[must_use]
    pub const fn get_level_from_view_distance(view_distance: u8) -> i8 {
        Self::FULL_CHUNK_LEVEL.saturating_sub_unsigned(view_distance)
    }

    #[inline]
    #[must_use]
    pub const fn get_level_from_simulation_distance(simulation_distance: u8) -> i8 {
        Self::FULL_CHUNK_LEVEL.saturating_sub_unsigned(simulation_distance)
    }

    pub fn new(sender: Arc<LevelChannel>) -> Self {
        Self {
            is_priority_dirty: true,
            levels_dirty: false,
            distances: None,
            pos_level: ChunkLevel::default(),
            terrain_readers: HashMapType::default(),
            change: HashMapType::default(),
            ticket: HashMapType::default(),
            widest_radius: 0,
            source_cells: HashMapType::default(),
            high_priority: Vec::new(),
            sender,
        }
    }

    fn record_change(&mut self, pos: ChunkPos, old_level: i8, new_level: i8) {
        if old_level == new_level {
            return;
        }
        self.levels_dirty = true;
        if let Some((_, distances)) = &mut self.distances {
            distances.insert(pos, new_level);
            if distances.len() >= self.pos_level.len() {
                self.distances = None;
            }
        }
        let old_stage = StagedChunkEnum::level_to_stage(old_level);
        let new_stage = StagedChunkEnum::level_to_stage(new_level);
        if old_stage == new_stage {
            return;
        }
        match self.change.entry(pos) {
            Entry::Occupied(mut entry) => {
                let i = entry.get_mut();
                debug_assert_eq!(i.1, old_stage);
                if i.0 == new_stage {
                    entry.remove();
                } else {
                    i.1 = new_stage;
                }
            }
            Entry::Vacant(entry) => {
                entry.insert((old_stage, new_stage));
            }
        }
    }

    pub fn send_change(&mut self) {
        // Overlapping views can move the closest column without changing
        // any target stage. The scheduler still needs the new distance levels.
        let priority =
            std::mem::take(&mut self.is_priority_dirty).then(|| self.high_priority.clone());
        if std::mem::take(&mut self.levels_dirty) {
            self.distances = self.sender.publish(
                std::mem::take(&mut self.change),
                &self.pos_level,
                self.distances.take(),
                priority,
            );
        } else if let Some(positions) = priority {
            self.sender.set_priority(positions);
        }
    }

    pub fn add_force_ticket(&mut self, pos: ChunkPos) {
        // debug!("add force ticket at {pos:?}");
        self.high_priority.push(pos);
        self.is_priority_dirty = true;
        self.add_ticket(pos, Self::FULL_CHUNK_LEVEL);
    }

    pub fn remove_force_ticket(&mut self, pos: ChunkPos) {
        // debug!("remove force ticket at {pos:?}");
        if let Some(index) = self.high_priority.iter().position(|x| *x == pos) {
            self.high_priority.remove(index);
        }
        self.is_priority_dirty = true;
        self.remove_ticket(pos, Self::FULL_CHUNK_LEVEL);
    }

    pub fn add_ticket(&mut self, pos: ChunkPos, level: i8) {
        // debug!("add ticket at {pos:?} level {level}");
        debug_assert!(level < Self::MAX_LEVEL);
        let radius = (Self::MAX_LEVEL - 1).abs_diff(level);
        self.widest_radius = self.widest_radius.max(radius);
        match self.ticket.entry(pos) {
            Entry::Occupied(mut vec) => {
                vec.get_mut().push(level);
            }
            Entry::Vacant(empty) => {
                empty.insert(vec![level]);
                self.source_cells
                    .entry(source_cell(pos))
                    .or_default()
                    .push(pos);
            }
        }

        let old = *self.pos_level.get(&pos).unwrap_or(&Self::MAX_LEVEL);
        if old <= level {
            return;
        }

        for (r, ring_level) in (0..).zip(level..Self::MAX_LEVEL) {
            let mut changed = false;
            for (dx, dy) in ticket_ring(r) {
                let p = pos.add_raw(dx, dy);
                match self.pos_level.entry(p) {
                    Entry::Occupied(mut entry) => {
                        let cur = *entry.get();
                        if cur > ring_level {
                            changed = true;
                            *entry.get_mut() = ring_level;
                            self.record_change(p, cur, ring_level);
                        }
                    }
                    Entry::Vacant(entry) => {
                        changed = true;
                        entry.insert(ring_level);
                        self.record_change(p, Self::MAX_LEVEL, ring_level);
                    }
                }
            }
            // Every shortest path to a farther cell crosses this Chebyshev
            // ring. If a closer ticket covers every cell, it also covers the rest.
            if !changed {
                break;
            }
        }
        debug_assert!(self.debug_check_error());
    }

    // Each cell spans 16 by 16 ticket centers. The sum of both radii
    // bounds all possible replacements, including wider generation tickets.
    fn overlapping_sources(&self, pos: ChunkPos, range: u8) -> Vec<(ChunkPos, i32)> {
        let last_loaded = Self::MAX_LEVEL - 1;
        let limit = i32::from(range) + i32::from(self.widest_radius);
        let lo = source_cell(ChunkPos::new(
            pos.x.saturating_sub(limit),
            pos.y.saturating_sub(limit),
        ));
        let hi = source_cell(ChunkPos::new(
            pos.x.saturating_add(limit),
            pos.y.saturating_add(limit),
        ));
        let mut nearby_tickets = Vec::new();
        let mut visit = |source: ChunkPos, levels: &[i8]| {
            let distance = source.x.abs_diff(pos.x).max(source.y.abs_diff(pos.y));
            if distance > limit as u32 {
                return;
            }
            let Some(&min_level) = levels.iter().min() else {
                return;
            };
            if distance <= u32::from(range) + u32::from(last_loaded.abs_diff(min_level)) {
                nearby_tickets.push((source, i32::from(min_level)));
            }
        };
        let cells = ((hi.x - lo.x + 1) * (hi.y - lo.y + 1)) as usize;
        // Avoid a second hash lookup per source in small or tightly packed worlds.
        if self.ticket.len() <= 4 * cells || self.source_cells.len() <= cells {
            for (&source, levels) in &self.ticket {
                visit(source, levels);
            }
        } else {
            for x in lo.x..=hi.x {
                for y in lo.y..=hi.y {
                    if let Some(positions) = self.source_cells.get(&ChunkPos::new(x, y)) {
                        for p in positions {
                            if let Some(levels) = self.ticket.get(p) {
                                visit(*p, levels);
                            }
                        }
                    }
                }
            }
        }

        nearby_tickets
    }

    pub fn remove_ticket(&mut self, pos: ChunkPos, level: i8) {
        // debug!("remove ticket at {pos:?} level {level}");
        debug_assert!(level < Self::MAX_LEVEL);
        let Some(vec) = self.ticket.get_mut(&pos) else {
            // warn!("No ticket found at {pos:?}");
            return;
        };
        let Some(index) = vec.iter().position(|x| *x == level) else {
            // warn!("No ticket found at {pos:?}");
            return;
        };
        vec.remove(index);
        let source = *vec.iter().min().unwrap_or(&Self::MAX_LEVEL);
        if vec.is_empty() {
            self.ticket.remove(&pos);
            if let Entry::Occupied(mut cell) = self.source_cells.entry(source_cell(pos)) {
                let positions = cell.get_mut();
                if let Some(i) = positions.iter().position(|p| *p == pos) {
                    positions.swap_remove(i);
                }
                if positions.is_empty() {
                    cell.remove();
                }
            }
            if self.ticket.is_empty() {
                self.widest_radius = 0;
            }
        }

        let old_level = *self.pos_level.get(&pos).unwrap_or(&Self::MAX_LEVEL);
        if level != old_level || source == level {
            debug_assert!(self.debug_check_error());
            return;
        }

        let range = (Self::MAX_LEVEL - 1).abs_diff(old_level);

        let nearby_tickets = self.overlapping_sources(pos, range);

        for (r, removed_contrib) in (0..).zip(old_level..Self::MAX_LEVEL) {
            let mut changed = false;
            for (dx, dy) in ticket_ring(r) {
                let p = pos.add_raw(dx, dy);
                let Entry::Occupied(mut cell) = self.pos_level.entry(p) else {
                    continue;
                };
                if *cell.get() != removed_contrib {
                    continue;
                }
                // Centers can overlap while the opposite edges are more
                // than 127 chunks apart. Keep distances wide until clamped.
                let mut new_level = i32::from(Self::MAX_LEVEL);
                for &(t_pos, t_level) in &nearby_tickets {
                    let dist = (p.x - t_pos.x).abs().max((p.y - t_pos.y).abs());
                    new_level = new_level.min(t_level + dist);
                    if new_level == i32::from(removed_contrib) {
                        break;
                    }
                }
                let new_level = new_level as i8;
                if new_level != removed_contrib {
                    changed = true;
                    if new_level == Self::MAX_LEVEL {
                        cell.remove();
                    } else {
                        cell.insert(new_level);
                    }
                    self.record_change(p, removed_contrib, new_level);
                }
            }
            // Any shortest path outward crosses this ring. An unchanged
            // ring still has a source at least as close for every farther cell.
            if !changed {
                break;
            }
        }
        debug_assert!(self.debug_check_error());
    }
}

#[test]
#[expect(clippy::print_stdout)]
fn test() {
    let mut a = ChunkLoading::new(Arc::new(LevelChannel::new()));

    a.add_ticket((0, 0).into(), 44);
    a.add_ticket((0, 1).into(), 44);
    a.remove_ticket((0, 0).into(), 44);

    a.add_ticket((0, 0).into(), 30);
    a.add_ticket((0, 10).into(), 25);
    a.add_ticket((10, 10).into(), 26);
    a.add_ticket((10, 10).into(), 26);
    a.remove_ticket((0, 0).into(), 30);
    a.remove_ticket((0, 10).into(), 25);
    a.remove_ticket((10, 10).into(), 26);
    a.remove_ticket((10, 10).into(), 26);
    a.add_ticket((-72, 457).into(), 24);
    a.add_ticket((-72, 455).into(), 33);
    a.add_ticket((-72, 456).into(), 24);
    a.remove_ticket((-72, 457).into(), 24);
    a.add_ticket((-72, 455).into(), 24);

    a.add_ticket((-59, 495).into(), 33);
    a.add_ticket((-51, 504).into(), 24);

    a.remove_ticket((-51, 504).into(), 24);

    let sx = -59;
    let tx = -51;
    let sy = 495;
    let ty = 504;
    {
        let mut header = "X/Y".to_string();
        for y in sy..=ty {
            let _ = write!(header, "{y:4}");
        }

        let grid: String = (sx..=tx)
            .map(|x| {
                let mut row = format!("{x:3}");
                for y in sy..=ty {
                    let level = a
                        .pos_level
                        .get(&ChunkPos::new(x, y))
                        .unwrap_or(&ChunkLoading::MAX_LEVEL);

                    let _ = write!(row, "{level:4}");
                }
                row
            })
            .collect::<Vec<_>>()
            .join("\n");

        println!("\nloading level:\n{header}\n{grid}");
    }
}

#[test]
fn ticket_cells_preserve_wider_overlaps_and_release_the_last_source() {
    let mut loading = ChunkLoading::new(Arc::new(LevelChannel::new()));
    // Force the spatial lookup even when the largest ticket spans four cells per axis.
    for x in 1..=96 {
        loading.add_ticket(ChunkPos::new(32 * x, 16), 48);
    }
    let narrow = ChunkPos::new(-1, -16);
    let wide = ChunkPos::new(-19, -34);
    let corner = ChunkPos::new(-3, -18);
    loading.add_ticket(narrow, 46);
    loading.add_ticket(wide, 48);
    loading.add_ticket(wide, 32);
    loading.add_ticket(wide, 32);
    loading.remove_ticket(wide, 32);
    loading.remove_ticket(narrow, 46);
    assert_eq!(loading.pos_level.get(&corner), Some(&48));
    assert!(!loading.pos_level.contains_key(&narrow));
    assert!(loading.debug_check_error());
    loading.remove_ticket(wide, 32);
    assert!(!loading.pos_level.contains_key(&corner));
    assert_eq!(loading.pos_level.get(&wide), Some(&48));
    loading.remove_ticket(wide, 48);
    for x in 1..=96 {
        loading.remove_ticket(ChunkPos::new(32 * x, 16), 48);
    }
    assert!(loading.pos_level.is_empty());
    assert!(loading.source_cells.is_empty());
    assert_eq!(loading.widest_radius, 0);
}

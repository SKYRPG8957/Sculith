use super::{ChunkLevel, ChunkPos, HashMapType, LevelChannel};
use crate::chunk_system::chunk_state::StagedChunkEnum; // Fixed path
use std::cmp::min;
use std::collections::hash_map::Entry;
use std::fmt::Write;
use std::sync::Arc;
use tracing::debug;

pub struct ChunkLoading {
    pub is_priority_dirty: bool,
    levels_dirty: bool,
    distances: Option<(u64, ChunkLevel)>,
    pub pos_level: ChunkLevel,
    change: HashMapType<ChunkPos, (StagedChunkEnum, StagedChunkEnum)>,
    pub ticket: HashMapType<ChunkPos, Vec<i8>>, // TODO lifetime & id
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
            let range = (Self::MAX_LEVEL - level - 1).max(0) as u8;
            for r in 0..=range {
                let ring_level = level + r as i8;
                for &(dx, dy) in sculith_data::chunk_view_lut::get_chebyshev_ring(r) {
                    let new_pos = ticket_pos.add_raw(dx as i32, dy as i32);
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
        Self::FULL_CHUNK_LEVEL - (view_distance as i8)
    }

    #[inline]
    #[must_use]
    pub const fn get_level_from_simulation_distance(simulation_distance: u8) -> i8 {
        Self::FULL_CHUNK_LEVEL - (simulation_distance as i8)
    }

    pub fn new(sender: Arc<LevelChannel>) -> Self {
        Self {
            is_priority_dirty: true,
            levels_dirty: false,
            distances: None,
            pos_level: ChunkLevel::default(),
            change: HashMapType::default(),
            ticket: HashMapType::default(),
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
        match self.ticket.entry(pos) {
            Entry::Occupied(mut vec) => {
                vec.get_mut().push(level);
            }
            Entry::Vacant(empty) => {
                empty.insert(vec![level]);
            }
        }

        let old = *self.pos_level.get(&pos).unwrap_or(&Self::MAX_LEVEL);
        if old <= level {
            return;
        }

        let max_range = (Self::MAX_LEVEL - level - 1).max(0) as u8;
        for r in 0..=max_range {
            let ring_level = level + r as i8;
            for &(dx, dy) in sculith_data::chunk_view_lut::get_chebyshev_ring(r) {
                let p = pos.add_raw(dx as i32, dy as i32);
                match self.pos_level.entry(p) {
                    Entry::Occupied(mut entry) => {
                        let cur = *entry.get();
                        if cur > ring_level {
                            *entry.get_mut() = ring_level;
                            self.record_change(p, cur, ring_level);
                        }
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(ring_level);
                        self.record_change(p, Self::MAX_LEVEL, ring_level);
                    }
                }
            }
        }
        debug_assert!(self.debug_check_error());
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
        }

        let old_level = *self.pos_level.get(&pos).unwrap_or(&Self::MAX_LEVEL);
        if level != old_level || source == level {
            debug_assert!(self.debug_check_error());
            return;
        }

        let range = (Self::MAX_LEVEL - old_level - 1).max(0) as u8;

        let last_loaded = Self::MAX_LEVEL - 1;
        let outer_radius = u32::from(last_loaded.abs_diff(i8::MIN));
        let nearby_tickets: Vec<(ChunkPos, i8)> = self
            .ticket
            .iter()
            .filter_map(|(&t_pos, levels)| {
                // Stay in the ticket table for distant sources. Even the
                // lowest representable level cannot reach a disjoint view.
                let separation = t_pos.x.abs_diff(pos.x).max(t_pos.y.abs_diff(pos.y));
                if separation > u32::from(range) + outer_radius {
                    return None;
                }
                let &min_lvl = levels.iter().min()?;
                let t_range = u32::from(last_loaded.abs_diff(min_lvl));
                (separation <= u32::from(range) + t_range).then_some((t_pos, min_lvl))
            })
            .collect();

        for r in 0..=range {
            let removed_contrib = old_level + r as i8;
            for &(dx, dy) in sculith_data::chunk_view_lut::get_chebyshev_ring(r) {
                let p = pos.add_raw(dx as i32, dy as i32);
                let Entry::Occupied(mut cell) = self.pos_level.entry(p) else {
                    continue;
                };
                if *cell.get() != removed_contrib {
                    continue;
                }
                let mut new_level = Self::MAX_LEVEL;
                for &(t_pos, t_level) in &nearby_tickets {
                    let dist = (p.x - t_pos.x).abs().max((p.y - t_pos.y).abs()) as i8;
                    new_level = new_level.min(t_level + dist);
                }
                if new_level != removed_contrib {
                    if new_level == Self::MAX_LEVEL {
                        cell.remove();
                    } else {
                        cell.insert(new_level);
                    }
                    self.record_change(p, removed_contrib, new_level);
                }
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

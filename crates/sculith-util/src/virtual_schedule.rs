//! Bounded, deterministic scheduling and interest queries for virtual objects.
//!
//! The host owns world access, transport state, and native leases. Poll this
//! scheduler once per monotonic host tick; it never simulates or loads chunks.
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use super::{spatial_batch::local_squared_offsets, virtual_objects::Position};

pub const MAX_OBJECTS: usize = 4096;
pub const MAX_STEPS_PER_TICK: usize = 128;
pub const MAX_NEARBY_RESULTS: usize = 128;
pub const MAX_NEARBY_RADIUS: u16 = 256;
const WORLD_BORDER: u32 = 30_000_000;
const CELL_SIZE: i32 = 32;
const QUERY_BATCH: usize = 32;
// Each candidate lies in a grid cell intersecting the query's outer bounds.
const _: () = assert!(MAX_NEARBY_RADIUS as i32 + CELL_SIZE <= i16::MAX as i32);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ObjectKey {
    pub world: u128,
    pub id: u128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Importance {
    /// Respond every host tick.
    High,
    Normal,
    Low,
    Dormant,
    /// Do not issue virtual work while an embedding host owns a native actor.
    Suspended,
}

impl Importance {
    #[must_use]
    pub const fn interval_ticks(self) -> Option<u64> {
        match self {
            Self::High => Some(1),
            Self::Normal => Some(4),
            Self::Low => Some(20),
            Self::Dormant => Some(100),
            Self::Suspended => None,
        }
    }

    fn deadline(self, tick: u64) -> Option<u64> {
        self.interval_ticks()
            .and_then(|interval| tick.checked_add(interval))
    }
}

/// Load observed by the plugin's optional simulation worker. This does not
/// alter world tick rate or any native actor rules.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimulationPressure {
    Normal,
    Busy,
}

fn adaptive_importance(
    current: Importance,
    distance: Option<u32>,
    pressure: SimulationPressure,
) -> Importance {
    let Some(distance) = distance else {
        return Importance::Dormant;
    };
    let (near, outer) = match pressure {
        SimulationPressure::Normal => (64, 128),
        SimulationPressure::Busy => (32, 96),
    };
    let near_exit = if current == Importance::Normal { 16 } else { 0 };
    let outer_exit = if current == Importance::Dormant {
        0
    } else {
        32
    };
    if distance <= near + near_exit {
        Importance::Normal
    } else if distance <= outer + outer_exit {
        Importance::Low
    } else {
        Importance::Dormant
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduleError {
    UnknownObject,
    DuplicateObject,
    Capacity,
    InvalidPosition,
    InvalidRadius,
    AlreadyPolled,
    ClockRegressed,
    GenerationExhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScheduledWork {
    pub key: ObjectKey,
    tick: u64,
    generation: u64,
}

impl ScheduledWork {
    #[must_use]
    pub const fn tick(&self) -> u64 {
        self.tick
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Nearby {
    /// Nearest first; equal distances are ordered by ID.
    pub objects: Vec<ObjectKey>,
    /// Number inside the radius before applying the result cap.
    pub total_matches: usize,
}

/// Snapshot of outstanding scheduler work, without scanning virtual objects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueueStatus {
    /// All registered objects, including parked and native-owned objects.
    pub registered: usize,
    /// All queued deadlines, including deadlines in the future.
    pub scheduled: usize,
    /// Oldest unissued deadline at or before the last successful poll.
    pub currently_due_since: Option<u64>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Cell {
    world: u128,
    x: i32,
    z: i32,
}

impl Cell {
    const fn from_position(world: u128, x: i32, z: i32) -> Self {
        Self {
            world,
            x: x.div_euclid(CELL_SIZE),
            z: z.div_euclid(CELL_SIZE),
        }
    }
}

#[derive(Clone, Copy)]
struct Record {
    position: Position,
    importance: Importance,
    adaptive: bool,
    due: Option<u64>,
    issued_at: Option<u64>,
    generation: u64,
}

/// One entry per object in each index; reconfiguration never builds up
/// stale deadlines or duplicated occupants.
pub struct VirtualSchedule {
    records: BTreeMap<ObjectKey, Record>,
    due: BTreeSet<(u64, ObjectKey)>,
    // Store horizontal positions here so a proximity query doesn't have to
    // do a second tree lookup into the cold scheduling records for each hit.
    cells: BTreeMap<Cell, BTreeMap<u128, [i32; 2]>>,
    limit: usize,
    last_poll: Option<u64>,
    generation: u64,
}

impl VirtualSchedule {
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            records: BTreeMap::new(),
            due: BTreeSet::new(),
            cells: BTreeMap::new(),
            limit: if limit < MAX_OBJECTS {
                limit
            } else {
                MAX_OBJECTS
            },
            last_poll: None,
            generation: 0,
        }
    }

    pub fn register(
        &mut self,
        key: ObjectKey,
        position: Position,
        importance: Importance,
    ) -> Result<(), ScheduleError> {
        validate_position(position.x, position.z)?;
        let full = self.records.len() >= self.limit;
        let Entry::Vacant(entry) = self.records.entry(key) else {
            return Err(ScheduleError::DuplicateObject);
        };
        if full {
            return Err(ScheduleError::Capacity);
        }
        let due = importance.deadline(self.last_poll.unwrap_or(0));
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or(ScheduleError::GenerationExhausted)?;
        entry.insert(Record {
            position,
            importance,
            adaptive: false,
            due,
            issued_at: None,
            generation: self.generation,
        });
        self.cells
            .entry(Cell::from_position(key.world, position.x, position.z))
            .or_default()
            .insert(key.id, [position.x, position.z]);
        if let Some(due) = due {
            self.due.insert((due, key));
        }
        Ok(())
    }

    /// Update the index after the host commits a position change.
    pub fn relocate(&mut self, key: ObjectKey, position: Position) -> Result<(), ScheduleError> {
        validate_position(position.x, position.z)?;
        let entry = self
            .records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        let previous = std::mem::replace(&mut entry.position, position);
        if [previous.x, previous.z] == [position.x, position.z] {
            return Ok(());
        }
        let old = Cell::from_position(key.world, previous.x, previous.z);
        let new = Cell::from_position(key.world, position.x, position.z);
        if old != new {
            self.remove_cell_key(old, key.id);
        }
        self.cells
            .entry(new)
            .or_default()
            .insert(key.id, [position.x, position.z]);
        Ok(())
    }

    /// Rebase an object's next deadline using the most recent poll. An
    /// unchanged importance never resets queued work.
    pub fn set_importance(
        &mut self,
        key: ObjectKey,
        importance: Importance,
    ) -> Result<(), ScheduleError> {
        let entry = self
            .records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        if entry.importance != importance {
            if let Some(due) = entry.due {
                self.due.remove(&(due, key));
            }
            entry.importance = importance;
            entry.issued_at = None;
            entry.due = importance.deadline(self.last_poll.unwrap_or(0));
            if let Some(due) = entry.due {
                self.due.insert((due, key));
            }
        }
        Ok(())
    }

    /// Cadence is fixed unless the plugin explicitly opts this ID in for the
    /// current worker session. High and native Suspended remain protected.
    pub fn enable_adaptive(&mut self, key: ObjectKey) -> Result<(), ScheduleError> {
        self.records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?
            .adaptive = true;
        Ok(())
    }

    /// Consider one known distance/pressure sample. `None` means confirmed
    /// no observer, not unavailable data. Demotion applies only after already
    /// queued work; cadence changes cannot cancel wakes or starve an object.
    pub fn adapt_importance(
        &mut self,
        key: ObjectKey,
        distance: Option<u32>,
        pressure: SimulationPressure,
    ) -> Result<bool, ScheduleError> {
        let entry = self
            .records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        if !entry.adaptive || matches!(entry.importance, Importance::High | Importance::Suspended) {
            return Ok(false);
        }
        let next = adaptive_importance(entry.importance, distance, pressure);
        if next == entry.importance {
            return Ok(false);
        }
        entry.importance = next;
        // A parked object stays parked; a wake already due at the next poll
        // always wins over a sampled cadence change.
        if let Some(due) = entry.due
            && let Some(deadline) = next.deadline(self.last_poll.unwrap_or(0))
            && deadline < due
        {
            self.due.remove(&(due, key));
            entry.due = Some(deadline);
            self.due.insert((deadline, key));
        }
        Ok(true)
    }

    /// Remove an idle object's next deadline without dropping its interest
    /// position or configured cadence. Its next event can rearm it.
    pub fn park_idle(&mut self, key: ObjectKey) -> Result<(), ScheduleError> {
        let entry = self
            .records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        if let Some(due) = entry.due.take() {
            self.due.remove(&(due, key));
        }
        entry.issued_at = None;
        Ok(())
    }

    /// Wake at the next host poll at the earliest. Multiple events coalesce
    /// without increasing queue size or bypassing the normal tick budget.
    /// A native lease (Suspended) cannot be awakened by an event.
    pub fn wake(&mut self, key: ObjectKey) -> Result<bool, ScheduleError> {
        let entry = self
            .records
            .get_mut(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        let Some(deadline) = self.last_poll.unwrap_or(0).checked_add(1) else {
            return Ok(false);
        };
        if entry.importance.interval_ticks().is_none()
            || entry.due.is_some_and(|due| due <= deadline)
        {
            return Ok(false);
        }
        if let Some(old) = entry.due.replace(deadline) {
            self.due.remove(&(old, key));
        }
        self.due.insert((deadline, key));
        Ok(true)
    }

    pub fn remove(&mut self, key: ObjectKey) -> Result<(), ScheduleError> {
        let entry = self
            .records
            .remove(&key)
            .ok_or(ScheduleError::UnknownObject)?;
        if let Some(due) = entry.due {
            self.due.remove(&(due, key));
        }
        self.remove_cell_key(
            Cell::from_position(key.world, entry.position.x, entry.position.z),
            key.id,
        );
        Ok(())
    }

    /// Inspect load without polling or consuming work.
    #[must_use]
    pub fn queue_status(&self) -> QueueStatus {
        QueueStatus {
            registered: self.records.len(),
            scheduled: self.due.len(),
            currently_due_since: self.last_poll.and_then(|tick| {
                self.due
                    .first()
                    .map(|&(deadline, _)| deadline)
                    .filter(|&deadline| deadline <= tick)
            }),
        }
    }

    /// Issue at most the per-tick budget. Overdue objects run oldest-first;
    /// none gets multiple catch-up steps in a single poll after a stall.
    /// Claim tickets in this poll and apply them using current transport
    /// revisions. A rejected terrain sample still costs one step.
    pub fn take_due(
        &mut self,
        tick: u64,
        limit: usize,
    ) -> Result<Vec<ScheduledWork>, ScheduleError> {
        if let Some(previous) = self.last_poll {
            if tick < previous {
                return Err(ScheduleError::ClockRegressed);
            }
            if tick == previous {
                return Err(ScheduleError::AlreadyPolled);
            }
        }
        self.last_poll = Some(tick);
        let limit = limit.min(MAX_STEPS_PER_TICK);
        let mut work = Vec::new();
        for _ in 0..limit {
            let Some(&(deadline, key)) = self.due.first() else {
                break;
            };
            if deadline > tick {
                break;
            }
            self.due.pop_first();
            if let Some(entry) = self.records.get_mut(&key) {
                entry.issued_at = Some(tick);
                entry.due = entry.importance.deadline(tick);
                if let Some(next) = entry.due {
                    self.due.insert((next, key));
                }
                work.push(ScheduledWork {
                    key,
                    tick,
                    generation: entry.generation,
                });
            }
        }
        Ok(work)
    }

    /// Reject tickets invalidated by suspension, removal, ID reuse or the
    /// next poll. This check does not consume a ticket or replace a transport
    /// record's revision check.
    #[must_use]
    pub fn is_current(&self, work: ScheduledWork) -> bool {
        self.last_poll == Some(work.tick)
            && self.records.get(&work.key).is_some_and(|entry| {
                entry.generation == work.generation && entry.issued_at == Some(work.tick)
            })
    }

    /// Consume a ticket before stepping the object. Reusing a claimed
    /// ticket returns false and cannot spend the step a second time.
    pub fn claim(&mut self, work: ScheduledWork) -> bool {
        if self.last_poll != Some(work.tick) {
            return false;
        }
        let Some(entry) = self.records.get_mut(&work.key) else {
            return false;
        };
        if entry.generation != work.generation || entry.issued_at != Some(work.tick) {
            return false;
        }
        entry.issued_at = None;
        true
    }

    /// Bounded horizontal circle query within exactly one world. It scans
    /// intersecting occupied cells only and can inspect at most `MAX_OBJECTS`
    /// candidates, keeping at most the capped result count in memory.
    pub fn nearby(
        &self,
        world: u128,
        center: [i32; 2],
        radius: u16,
        limit: usize,
    ) -> Result<Nearby, ScheduleError> {
        self.nearby_with(world, center, radius, limit, local_squared_offsets)
    }

    fn nearby_with(
        &self,
        world: u128,
        center: [i32; 2],
        radius: u16,
        limit: usize,
        distances: impl Fn(&[[i16; 2]], &mut [u32]),
    ) -> Result<Nearby, ScheduleError> {
        let [x, z] = center;
        validate_position(x, z)?;
        if radius > MAX_NEARBY_RADIUS {
            return Err(ScheduleError::InvalidRadius);
        }
        let dist_limit = u32::from(radius).pow(2);
        let radius = i32::from(radius);
        let min = Cell::from_position(world, x - radius, z - radius);
        let max = Cell::from_position(world, x + radius, z + radius);
        let limit = limit.min(MAX_NEARBY_RESULTS);
        let mut nearest = BTreeSet::new();
        let mut total_matches = 0;
        let mut candidates = (min.x..=max.x).flat_map(|row| {
            let start = Cell { x: row, ..min };
            let end = Cell { x: row, ..max };
            self.cells.range(start..=end).flat_map(|(_, cells)| cells)
        });
        let mut ids = [0; QUERY_BATCH];
        let mut offsets = [[0; 2]; QUERY_BATCH];
        let mut squared = [0; QUERY_BATCH];
        loop {
            let mut count = 0;
            for ((stored, offset), (&id, &[px, pz])) in
                ids.iter_mut().zip(&mut offsets).zip(candidates.by_ref())
            {
                *stored = id;
                // Under the cell/radius invariant, each signed axis offset
                // is at most MAX_NEARBY_RADIUS + CELL_SIZE - 1 in magnitude.
                *offset = [(px - x) as i16, (pz - z) as i16];
                count += 1;
            }
            if count == 0 {
                break;
            }
            distances(&offsets[..count], &mut squared[..count]);
            for (&id, &distance) in ids[..count].iter().zip(&squared[..count]) {
                if distance <= dist_limit {
                    total_matches += 1;
                    let candidate = (distance, id);
                    if nearest.len() < limit {
                        nearest.insert(candidate);
                    } else if nearest.last().is_some_and(|farthest| candidate < *farthest) {
                        nearest.pop_last();
                        nearest.insert(candidate);
                    }
                }
            }
        }
        Ok(Nearby {
            objects: nearest
                .into_iter()
                .map(|(_, id)| ObjectKey { world, id })
                .collect(),
            total_matches,
        })
    }

    fn remove_cell_key(&mut self, cell: Cell, id: u128) {
        if let Entry::Occupied(mut entry) = self.cells.entry(cell) {
            entry.get_mut().remove(&id);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

const fn validate_position(x: i32, z: i32) -> Result<(), ScheduleError> {
    if x.unsigned_abs() > WORLD_BORDER || z.unsigned_abs() > WORLD_BORDER {
        Err(ScheduleError::InvalidPosition)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST_WORLD: u128 = 12;
    const OTHER_WORLD: u128 = 99;

    const fn key(id: u128) -> ObjectKey {
        ObjectKey {
            world: FIRST_WORLD,
            id,
        }
    }

    const fn position(x: i32, z: i32) -> Position {
        Position { x, y: 65, z }
    }

    #[test]
    fn pressure_reports_oldest_due_without_consuming_queue_or_counting_future_work()
    -> Result<(), ScheduleError> {
        let mut schedule = VirtualSchedule::new(MAX_OBJECTS);
        for id in 1..=MAX_OBJECTS as u128 {
            schedule.register(key(id), position(0, 0), Importance::High)?;
        }
        let before = schedule.queue_status();
        assert_eq!(before.scheduled, MAX_OBJECTS);
        assert_eq!(before.currently_due_since, None);
        let mut seen = BTreeSet::new();
        for tick in 1..=32 {
            for work in schedule.take_due(tick, MAX_STEPS_PER_TICK)? {
                assert!(seen.insert(work.key));
                assert!(schedule.claim(work));
            }
            if tick < 32 {
                assert_eq!(schedule.queue_status().currently_due_since, Some(1));
            }
        }
        assert_eq!(seen.len(), MAX_OBJECTS);
        assert_eq!(schedule.queue_status().currently_due_since, Some(2));
        for object in seen {
            schedule.park_idle(object)?;
        }
        assert_eq!(schedule.queue_status().registered, MAX_OBJECTS);
        assert_eq!(schedule.queue_status().scheduled, 0);
        assert_eq!(schedule.queue_status().currently_due_since, None);
        Ok(())
    }

    #[test]
    fn budgets_are_global_and_overdue_deadlines_are_fair_across_polls() -> Result<(), ScheduleError>
    {
        let mut schedule = VirtualSchedule::new(MAX_OBJECTS + 1);
        for id in (1..=129).rev() {
            schedule.register(key(id), position(0, 0), Importance::High)?;
        }
        let foreign = ObjectKey {
            world: OTHER_WORLD,
            id: 1,
        };
        schedule.register(foreign, position(0, 0), Importance::High)?;
        let first = schedule.take_due(10_000, usize::MAX)?;
        assert_eq!(first.len(), MAX_STEPS_PER_TICK);
        assert_eq!(first.first().map(|work| work.key), Some(key(1)));
        assert_eq!(first.last().map(|work| work.key), Some(key(128)));
        assert_eq!(
            schedule.take_due(10_000, 1),
            Err(ScheduleError::AlreadyPolled)
        );
        assert_eq!(
            schedule.take_due(9_999, 1),
            Err(ScheduleError::ClockRegressed)
        );
        let second = schedule.take_due(10_001, 2)?;
        let keys: Vec<_> = second.iter().map(|work| work.key).collect();
        assert_eq!(keys, [key(129), foreign]);
        assert!(first.into_iter().all(|work| !schedule.is_current(work)));
        assert_eq!(
            schedule.take_due(10_002, 1)?.first().map(|work| work.key),
            Some(key(1))
        );
        Ok(())
    }

    #[test]
    fn budget_and_cadence_bound_state_and_reuse_invalidates_work() -> Result<(), ScheduleError> {
        let mut schedule = VirtualSchedule::new(3);
        let high = key(1);
        let normal = key(2);
        let low = key(3);
        schedule.register(high, position(0, 0), Importance::High)?;
        schedule.register(normal, position(0, 0), Importance::Normal)?;
        schedule.register(low, position(0, 0), Importance::Low)?;
        assert_eq!(
            schedule.register(low, position(0, 0), Importance::High),
            Err(ScheduleError::DuplicateObject)
        );
        assert_eq!(
            schedule.register(key(4), position(0, 0), Importance::High),
            Err(ScheduleError::Capacity)
        );
        let one = schedule.take_due(1, 3)?;
        let [one] = one.as_slice() else {
            return Err(ScheduleError::UnknownObject);
        };
        assert_eq!(one.key, high);
        assert!(schedule.is_current(*one));
        schedule.set_importance(high, Importance::Suspended)?;
        assert!(!schedule.is_current(*one));
        assert!(schedule.take_due(3, 3)?.is_empty());

        let at_four = schedule.take_due(4, 3)?;
        let [at_four] = at_four.as_slice() else {
            return Err(ScheduleError::UnknownObject);
        };
        assert_eq!(at_four.key, normal);
        schedule.remove(normal)?;
        schedule.register(normal, position(5, 5), Importance::Dormant)?;
        assert!(!schedule.is_current(*at_four));

        assert!(schedule.take_due(19, 3)?.is_empty());
        let at_twenty = schedule.take_due(20, 3)?;
        assert_eq!(at_twenty.len(), 1);
        assert_eq!(at_twenty.first().map(|work| work.key), Some(low));
        assert_eq!(schedule.take_due(104, 3)?.len(), 2);
        assert!(schedule.take_due(u64::MAX, 3)?.len() <= 2);
        Ok(())
    }

    #[test]
    fn negative_cell_boundary_and_relocation_do_not_leak_between_worlds()
    -> Result<(), ScheduleError> {
        let mut schedule = VirtualSchedule::new(8);
        let foreign = ObjectKey {
            world: OTHER_WORLD,
            id: 1,
        };
        schedule.register(foreign, position(-32, -32), Importance::High)?;
        schedule.register(key(5), position(-33, -32), Importance::High)?;
        schedule.register(key(1), position(-31, -32), Importance::High)?;
        schedule.register(key(2), position(-32, -32), Importance::Suspended)?;
        schedule.register(key(3), position(-31, -31), Importance::Normal)?;

        let nearby = schedule.nearby(FIRST_WORLD, [-32, -32], 1, 2)?;
        assert_eq!(nearby.objects, [key(2), key(1)]);
        assert_eq!(nearby.total_matches, 3);
        let foreign_query = schedule.nearby(OTHER_WORLD, [-32, -32], 1, 5)?;
        assert_eq!(foreign_query.objects, [foreign]);

        schedule.relocate(key(2), position(-64, -33))?;
        schedule.remove(key(1))?;
        assert_eq!(
            schedule.nearby(FIRST_WORLD, [-32, -32], 1, 5)?.objects,
            [key(5)]
        );
        assert_eq!(
            schedule.nearby(FIRST_WORLD, [-64, -33], 0, 5)?.objects,
            [key(2)]
        );
        assert_eq!(
            schedule.nearby(FIRST_WORLD, [i32::MIN, 0], 0, 1),
            Err(ScheduleError::InvalidPosition)
        );
        assert_eq!(
            schedule.nearby(FIRST_WORLD, [0, 0], MAX_NEARBY_RADIUS + 1, 1),
            Err(ScheduleError::InvalidRadius)
        );
        Ok(())
    }

    #[test]
    fn dense_live_query_matches_scalar_and_reference_after_relocation() -> Result<(), ScheduleError>
    {
        use crate::spatial_batch::scalar_squared_offsets;

        let mut schedule = VirtualSchedule::new(512);
        let mut seed = 0x92a1_eecdu32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as i32 % 41 - 20
        };
        let center = [-(WORLD_BORDER as i32) + 21, -(WORLD_BORDER as i32) + 21];
        for id in 0..255u128 {
            for world in [FIRST_WORLD, OTHER_WORLD] {
                schedule.register(
                    ObjectKey { world, id },
                    position(center[0] + next(), center[1] + next()),
                    Importance::High,
                )?;
            }
        }
        // A y-only change, a horizontal change within a cell, and a
        // cross-cell change must all retain exactly one indexed entry.
        let p = position(center[0] - 1, center[1]);
        schedule.relocate(key(1), p)?;
        schedule.relocate(key(1), Position { y: -50, ..p })?;
        schedule.relocate(key(1), position(center[0] - 2, center[1]))?;
        schedule.relocate(key(2), position(center[0] + 128, center[1] + 128))?;
        schedule.remove(key(3))?;
        for radius in [0, 1, 5, 30, 128, 256] {
            for cap in [0, 1, 16, MAX_NEARBY_RESULTS + 1] {
                let live = schedule.nearby(FIRST_WORLD, center, radius, cap)?;
                let scalar = schedule.nearby_with(
                    FIRST_WORLD,
                    center,
                    radius,
                    cap,
                    scalar_squared_offsets,
                )?;
                let mut reference: Vec<_> = schedule
                    .records
                    .iter()
                    .filter_map(|(&key, record)| {
                        let d = i64::from(record.position.x - center[0]).pow(2)
                            + i64::from(record.position.z - center[1]).pow(2);
                        (key.world == FIRST_WORLD && d <= i64::from(radius).pow(2))
                            .then_some((d, key))
                    })
                    .collect();
                reference.sort_unstable();
                assert_eq!(live, scalar);
                assert_eq!(live.total_matches, reference.len());
                assert_eq!(
                    live.objects,
                    reference
                        .into_iter()
                        .take(cap.min(MAX_NEARBY_RESULTS))
                        .map(|(_, key)| key)
                        .collect::<Vec<_>>()
                );
            }
        }
        let longest = std::cell::Cell::new(0);
        let live = schedule.nearby_with(FIRST_WORLD, center, 128, 1, |offsets, out| {
            longest.set(longest.get().max(offsets.len()));
            local_squared_offsets(offsets, out);
        })?;
        assert!(live.total_matches > QUERY_BATCH);
        assert_eq!(longest.get(), QUERY_BATCH);
        Ok(())
    }

    #[test]
    fn nearby_caps_outputs_and_does_not_grow_indexes_past_the_object_limit()
    -> Result<(), ScheduleError> {
        let mut schedule = VirtualSchedule::new(usize::MAX);
        for id in (0..MAX_OBJECTS as u128).rev() {
            schedule.register(key(id), position(0, 0), Importance::Dormant)?;
        }
        assert_eq!(
            schedule.register(
                key(MAX_OBJECTS as u128),
                position(0, 0),
                Importance::Dormant
            ),
            Err(ScheduleError::Capacity)
        );
        let nearby = schedule.nearby(FIRST_WORLD, [0, 0], 0, usize::MAX)?;
        assert_eq!(nearby.total_matches, MAX_OBJECTS);
        assert_eq!(nearby.objects.len(), MAX_NEARBY_RESULTS);
        assert_eq!(nearby.objects.first(), Some(&key(0)));
        assert_eq!(
            nearby.objects.last(),
            Some(&key(MAX_NEARBY_RESULTS as u128 - 1))
        );
        let count_only = schedule.nearby(FIRST_WORLD, [0, 0], 0, 0)?;
        assert!(count_only.objects.is_empty());
        assert_eq!(count_only.total_matches, MAX_OBJECTS);
        assert_eq!(schedule.due.len(), MAX_OBJECTS);
        assert_eq!(schedule.cells.len(), 1);
        Ok(())
    }

    #[test]
    fn scheduler_drives_actual_virtual_transport_without_an_extra_step() -> Result<(), String> {
        use crate::virtual_objects::{Outcome, VirtualObjects};

        let mut schedule = VirtualSchedule::new(1);
        let mut objects = VirtualObjects::new(1);
        let object = key(6);
        let origin = position(0, 0);
        let revision = objects
            .register(object.id, origin)
            .and_then(|revision| objects.route(object.id, revision, [2, 0]))
            .map_err(|error| format!("{error:?}"))?;
        schedule
            .register(object, origin, Importance::High)
            .map_err(|error| format!("{error:?}"))?;
        let work = schedule
            .take_due(50, 128)
            .map_err(|error| format!("{error:?}"))?;
        let [work] = work.as_slice() else {
            return Err("expected exactly one transport step after a stall".into());
        };
        assert_eq!(work.tick(), 50);
        assert!(schedule.is_current(*work));
        assert!(schedule.claim(*work));
        assert!(!schedule.claim(*work));
        let next = objects
            .step(work.key.id, revision, |x, z| {
                (x == 1 && z == 0).then_some(65)
            })
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(next.outcome, Outcome::Moving);
        schedule
            .relocate(work.key, next.position)
            .map_err(|error| format!("{error:?}"))?;
        let found = schedule
            .nearby(FIRST_WORLD, [1, 0], 0, 1)
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(found.objects, [object]);
        assert_eq!(schedule.take_due(50, 1), Err(ScheduleError::AlreadyPolled));
        Ok(())
    }
}

#[cfg(test)]
mod adaptive_tests {
    use super::*;

    #[test]
    fn adapts_only_opted_in_objects_without_rearming_parked_or_postponing_events()
    -> Result<(), ScheduleError> {
        let mut schedule = VirtualSchedule::new(4);
        let id = |id| ObjectKey { world: 1, id };
        let pos = Position { x: 0, y: 60, z: 0 };
        schedule.register(id(1), pos, Importance::Normal)?;
        schedule.register(id(2), pos, Importance::High)?;
        schedule.register(id(3), pos, Importance::Suspended)?;
        assert!(!schedule.adapt_importance(id(1), None, SimulationPressure::Busy)?);
        schedule.enable_adaptive(id(1))?;
        schedule.enable_adaptive(id(2))?;
        schedule.enable_adaptive(id(3))?;
        assert!(!schedule.adapt_importance(id(2), None, SimulationPressure::Busy)?);
        assert!(!schedule.adapt_importance(id(3), Some(0), SimulationPressure::Normal)?);
        schedule.park_idle(id(1))?;
        assert!(schedule.adapt_importance(id(1), None, SimulationPressure::Busy)?);
        assert_eq!(schedule.take_due(1, 2)?[0].key, id(2));
        assert!(schedule.wake(id(1))?);
        assert!(!schedule.wake(id(1))?);
        assert!(schedule.adapt_importance(id(1), Some(10), SimulationPressure::Normal)?);
        assert!(!schedule.adapt_importance(id(1), Some(75), SimulationPressure::Normal)?);
        assert!(schedule.adapt_importance(id(1), Some(81), SimulationPressure::Normal)?);
        let next = schedule.take_due(2, 1)?;
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].key, id(1));
        assert!(schedule.claim(next[0]));
        assert!(!schedule.claim(next[0]));
        assert_eq!(schedule.take_due(3, 8)?[0].key, id(2));
        Ok(())
    }
}

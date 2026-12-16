//! Bounded, terrain-cache-driven movement for plugin-owned virtual game objects.
//!
//! This module cannot open a chunk: the only external dependency of a movement
//! step is a read-only surface sampler supplied by the embedding world.
use crate::virtual_motion::{GroundDelay, GroundMotion, GroundProfile};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const WORLD_BORDER: u32 = 30_000_000;
const HARD_LIMIT: usize = 4096;
const MAX_METADATA_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Position {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Idle,
    TerrainUnknown,
    Moving,
    Arrived,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Update {
    pub position: Position,
    pub revision: u64,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroundUpdate {
    pub update: Update,
    /// If part of a safe prefix was accepted, the next cell can still delay movement.
    pub delay: Option<GroundDelay>,
    pub advanced_cells: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActiveLease {
    pub position: Position,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectStatus {
    pub position: Position,
    pub revision: u64,
    pub attached: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    UnknownId,
    DuplicateId,
    Capacity,
    InvalidPosition,
    StaleRevision,
    NotVirtual,
    NotMaterialized,
    RevisionExhausted,
    MetadataTooLarge,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Record {
    position: Position,
    revision: u64,
    destination: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spatial_destination: Option<Position>,
    active: bool,
    #[serde(default, skip_serializing_if = "GroundMotion::is_resting")]
    ground_motion: GroundMotion,
}

/// Logical state for one world/dimension; no native actor is owned here.
/// The caller must create a real actor only while holding its current lease.
#[derive(Clone, Deserialize, Serialize)]
pub struct VirtualObjects {
    records: BTreeMap<u128, Record>,
    #[serde(default)]
    metadata: BTreeMap<u128, Vec<u8>>,
    limit: usize,
    revision: u64,
}

impl VirtualObjects {
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            records: BTreeMap::new(),
            metadata: BTreeMap::new(),
            limit,
            revision: 0,
        }
    }

    pub fn register(&mut self, id: u128, position: Position) -> Result<u64, Error> {
        validate(position.x, position.z)?;
        if self.records.contains_key(&id) {
            return Err(Error::DuplicateId);
        }
        if self.records.len() >= self.limit.min(HARD_LIMIT) {
            return Err(Error::Capacity);
        }
        let revision = self.issue_revision()?;
        self.records.insert(
            id,
            Record {
                position,
                revision,
                destination: None,
                spatial_destination: None,
                active: false,
                ground_motion: GroundMotion::default(),
            },
        );
        Ok(revision)
    }

    pub fn route(&mut self, id: u128, revision: u64, goal: [i32; 2]) -> Result<u64, Error> {
        validate(goal[0], goal[1])?;
        self.change(id, revision, false, |entry| {
            entry.destination = Some(goal);
            entry.spatial_destination = None;
            entry.ground_motion = GroundMotion::default();
        })
        .map(|entry| entry.revision)
    }

    /// Route a plugin-owned object in explicit XYZ space. These waypoints are
    /// not subject to terrain height, collision checks, or chunk loading.
    pub fn route_spatial(&mut self, id: u128, revision: u64, goal: Position) -> Result<u64, Error> {
        validate(goal.x, goal.z)?;
        self.change(id, revision, false, |entry| {
            entry.destination = None;
            entry.spatial_destination = Some(goal);
            entry.ground_motion = GroundMotion::default();
        })
        .map(|entry| entry.revision)
    }

    /// Replace the explicit XYZ position without consulting any terrain.
    pub fn relocate(&mut self, id: u128, revision: u64, position: Position) -> Result<u64, Error> {
        validate(position.x, position.z)?;
        self.change(id, revision, false, |entry| {
            entry.position = position;
            entry.ground_motion = GroundMotion::default();
        })
        .map(|entry| entry.revision)
    }

    /// Check an unleased idle object without cloning state or sampling terrain.
    pub(crate) fn idle_update(&self, id: u128, revision: u64) -> Result<Option<Update>, Error> {
        let entry = self.checked(id, revision, false)?;
        Ok(
            (entry.destination.is_none() && entry.spatial_destination.is_none())
                .then(|| update(entry, Outcome::Idle)),
        )
    }

    /// Advances one logical step. An explicit XYZ route never calls the
    /// sampler. A surface route stops on unknown terrain without loading it.
    pub fn step(
        &mut self,
        id: u128,
        revision: u64,
        surface_at: impl FnOnce(i32, i32) -> Option<i32>,
    ) -> Result<Update, Error> {
        let mut entry = self.checked(id, revision, false)?;
        if let Some(goal) = entry.spatial_destination {
            let from = entry.position;
            entry.position = Position {
                x: one_toward(from.x, goal.x),
                y: one_toward(from.y, goal.y),
                z: one_toward(from.z, goal.z),
            };
            let outcome = if entry.position == goal {
                entry.spatial_destination = None;
                Outcome::Arrived
            } else {
                Outcome::Moving
            };
            entry.revision = self.issue_revision()?;
            self.records.insert(id, entry);
            return Ok(update(entry, outcome));
        }
        let Some([x, z]) = entry.destination else {
            return Ok(update(entry, Outcome::Idle));
        };
        let from = entry.position;
        let mut next = from;
        next.x += (x - from.x).signum();
        next.z += (z - from.z).signum();
        if next != from {
            let Some(surface) = surface_at(next.x, next.z) else {
                return Ok(update(entry, Outcome::TerrainUnknown));
            };
            next.y = surface;
        }
        let arrived = next.x == x && next.z == z;
        if arrived {
            entry.destination = None;
        }
        entry.position = next;
        entry.ground_motion = GroundMotion::default();
        entry.revision = self.issue_revision()?;
        self.records.insert(id, entry);
        Ok(update(
            entry,
            if arrived {
                Outcome::Arrived
            } else {
                Outcome::Moving
            },
        ))
    }

    /// Advances an opt-in prop or cart over a cached surface, never through
    /// an unobserved intermediate cell. This is not a collision query.
    pub fn step_grounded(
        &mut self,
        id: u128,
        revision: u64,
        profile: GroundProfile,
        mut surface_at: impl FnMut(i32, i32) -> Option<i32>,
    ) -> Result<GroundUpdate, Error> {
        let mut entry = self.checked(id, revision, false)?;
        let Some(goal) = entry.destination else {
            return Ok(ground_update(entry, Outcome::Idle, None, 0));
        };
        let start = entry.position;
        validate(start.x, start.z)?;
        validate(goal[0], goal[1])?;
        let (available, motion) = profile.available(entry.ground_motion);
        let mut advanced = 0;
        let mut delay = None;
        for _ in 0..available {
            if [entry.position.x, entry.position.z] == goal {
                break;
            }
            let mut next = cardinal_step(entry.position, goal);
            let Some(surface) = surface_at(next.x, next.z) else {
                delay = Some(GroundDelay::TerrainUnknown);
                break;
            };
            if !profile.allows_grade(entry.position.y, surface) {
                delay = Some(GroundDelay::GradeBlocked);
                break;
            }
            next.y = surface;
            entry.position = next;
            advanced += 1;
        }
        let arrived = [entry.position.x, entry.position.z] == goal;
        if advanced == 0 && !arrived && delay.is_some() {
            let outcome = if delay == Some(GroundDelay::TerrainUnknown) {
                Outcome::TerrainUnknown
            } else {
                Outcome::Idle
            };
            return Ok(ground_update(entry, outcome, delay, 0));
        }
        let outcome = if arrived {
            entry.destination = None;
            Outcome::Arrived
        } else if entry.position == start {
            delay = Some(GroundDelay::Accelerating);
            Outcome::Idle
        } else {
            Outcome::Moving
        };
        entry.ground_motion = if arrived || (delay.is_some() && advanced != 0) {
            GroundMotion::default()
        } else {
            motion
        };
        entry.revision = self.issue_revision()?;
        self.records.insert(id, entry);
        Ok(ground_update(entry, outcome, delay, advanced))
    }

    /// Acquires the only allowed materialization lease. On a failed host spawn,
    /// return the lease with `dematerialize` and the unchanged position.
    pub fn materialize(&mut self, id: u128, revision: u64) -> Result<ActiveLease, Error> {
        let entry = self.change(id, revision, false, |entry| {
            entry.active = true;
            entry.ground_motion = GroundMotion::default();
        })?;
        Ok(ActiveLease {
            position: entry.position,
            revision: entry.revision,
        })
    }

    /// Write a checkpoint of an attached host's pinned pose so a restart can
    /// recover it even if native removal was not acknowledged. The current
    /// lease still owns the actor: changing the pose does not issue a revision.
    pub fn checkpoint_active_pose(
        &mut self,
        id: u128,
        lease: u64,
        position: Position,
    ) -> Result<(), Error> {
        validate(position.x, position.z)?;
        let mut entry = self.checked(id, lease, true)?;
        if entry.position != position {
            entry.position = position;
            self.records.insert(id, entry);
        }
        Ok(())
    }

    /// Return a lease only after the native actor is gone and its state is captured.
    pub fn dematerialize(
        &mut self,
        id: u128,
        lease: u64,
        position: Position,
    ) -> Result<u64, Error> {
        validate(position.x, position.z)?;
        self.change(id, lease, true, |entry| {
            entry.position = position;
            entry.active = false;
        })
        .map(|entry| entry.revision)
    }

    #[must_use]
    pub fn status(&self, id: u128) -> Option<ObjectStatus> {
        self.records.get(&id).map(|record| ObjectStatus {
            position: record.position,
            revision: record.revision,
            attached: record.active,
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = (u128, ObjectStatus)> + '_ {
        self.records.iter().map(|(&id, record)| {
            (
                id,
                ObjectStatus {
                    position: record.position,
                    revision: record.revision,
                    attached: record.active,
                },
            )
        })
    }

    #[must_use]
    pub fn data(&self, id: u128) -> Option<&[u8]> {
        self.records.get(&id)?;
        Some(self.metadata.get(&id).map_or(&[], Vec::as_slice))
    }

    pub fn set_data(&mut self, id: u128, revision: u64, data: Vec<u8>) -> Result<u64, Error> {
        if data.len() > MAX_METADATA_BYTES {
            return Err(Error::MetadataTooLarge);
        }
        let changed = self.change(id, revision, false, |_| ())?;
        if data.is_empty() {
            self.metadata.remove(&id);
        } else {
            self.metadata.insert(id, data);
        }
        Ok(changed.revision)
    }

    pub fn remove(&mut self, id: u128, revision: u64) -> Result<(), Error> {
        self.checked(id, revision, false)?;
        self.records.remove(&id);
        self.metadata.remove(&id);
        Ok(())
    }

    pub(crate) fn is_valid_checkpoint(&self) -> bool {
        let mut revisions = BTreeSet::new();
        self.records.len() <= self.limit.min(HARD_LIMIT)
            && self
                .metadata
                .iter()
                .all(|(id, data)| self.records.contains_key(id) && data.len() <= MAX_METADATA_BYTES)
            && self.records.values().all(|entry| {
                revisions.insert(entry.revision)
                    && self.valid_arrival(entry.revision, entry.position)
                    && entry.ground_motion.is_valid()
                    && (!(entry.active || entry.destination.is_none())
                        || entry.ground_motion.is_resting())
                    && entry
                        .destination
                        .is_none_or(|[x, z]| validate(x, z).is_ok())
                    && entry.spatial_destination.is_none_or(|goal| {
                        entry.destination.is_none() && validate(goal.x, goal.z).is_ok()
                    })
            })
    }

    pub(crate) const fn valid_arrival(&self, revision: u64, position: Position) -> bool {
        revision > 0 && revision <= self.revision && validate(position.x, position.z).is_ok()
    }

    fn issue_revision(&mut self) -> Result<u64, Error> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or(Error::RevisionExhausted)?;
        Ok(self.revision)
    }

    fn checked(&self, id: u128, revision: u64, active: bool) -> Result<Record, Error> {
        let entry = self.records.get(&id).copied().ok_or(Error::UnknownId)?;
        if entry.revision != revision {
            return Err(Error::StaleRevision);
        }
        if entry.active != active {
            return Err(if active {
                Error::NotMaterialized
            } else {
                Error::NotVirtual
            });
        }
        Ok(entry)
    }

    fn change(
        &mut self,
        id: u128,
        revision: u64,
        active: bool,
        apply: impl FnOnce(&mut Record),
    ) -> Result<Record, Error> {
        let mut entry = self.checked(id, revision, active)?;
        apply(&mut entry);
        entry.revision = self.issue_revision()?;
        self.records.insert(id, entry);
        Ok(entry)
    }
}

const fn validate(x: i32, z: i32) -> Result<(), Error> {
    if x.unsigned_abs() <= WORLD_BORDER && z.unsigned_abs() <= WORLD_BORDER {
        Ok(())
    } else {
        Err(Error::InvalidPosition)
    }
}

const fn cardinal_step(mut position: Position, goal: [i32; 2]) -> Position {
    let dx = goal[0] - position.x;
    let dz = goal[1] - position.z;
    if dx.abs() >= dz.abs() {
        position.x += dx.signum();
    } else {
        position.z += dz.signum();
    }
    position
}

const fn ground_update(
    entry: Record,
    outcome: Outcome,
    delay: Option<GroundDelay>,
    advanced_cells: u8,
) -> GroundUpdate {
    GroundUpdate {
        update: update(entry, outcome),
        delay,
        advanced_cells,
    }
}

const fn one_toward(value: i32, target: i32) -> i32 {
    if value < target {
        value + 1
    } else if value > target {
        value - 1
    } else {
        value
    }
}

const fn update(entry: Record, outcome: Outcome) -> Update {
    Update {
        position: entry.position,
        revision: entry.revision,
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: u128 = 17;
    const START: Position = Position { x: 0, y: 1, z: 0 };

    #[test]
    fn travel_uses_summary_and_arrival_occurs_only_once() -> Result<(), Error> {
        let mut objects = VirtualObjects::new(1);
        let mut revision = objects.register(ID, START)?;
        revision = objects.route(ID, revision, [2, 0])?;
        let mut seen = Vec::new();
        let first = objects.step(ID, revision, |x, z| {
            seen.push((x, z));
            Some(65)
        })?;
        assert_eq!(first.position, Position { x: 1, y: 65, z: 0 });
        assert_eq!(seen, vec![(1, 0)]);
        assert_eq!(first.outcome, Outcome::Moving);
        let arrived = objects.step(ID, first.revision, |_, _| Some(66))?;
        assert_eq!(arrived.outcome, Outcome::Arrived);
        let idle = objects.step(ID, arrived.revision, |_, _| None)?;
        assert_eq!(idle.outcome, Outcome::Idle);
        assert_eq!(idle.position, Position { x: 2, y: 66, z: 0 });
        Ok(())
    }

    #[test]
    fn grounded_motion_accelerates_and_arrives_exactly_once() -> Result<(), String> {
        use crate::virtual_motion::SUBBLOCKS;
        let profile = GroundProfile::new(SUBBLOCKS, SUBBLOCKS / 4, 1, 2)
            .map_err(|error| format!("{error:?}"))?;
        let mut objects = VirtualObjects::new(1);
        let mut revision = objects
            .register(ID, START)
            .and_then(|revision| objects.route(ID, revision, [2, 0]))
            .map_err(|error| format!("{error:?}"))?;
        let mut samples = Vec::new();
        for expected in [
            (Outcome::Idle, Some(GroundDelay::Accelerating), 0),
            (Outcome::Idle, Some(GroundDelay::Accelerating), 0),
            (Outcome::Moving, None, 1),
            (Outcome::Arrived, None, 1),
            (Outcome::Idle, None, 0),
        ] {
            let result = objects
                .step_grounded(ID, revision, profile, |x, z| {
                    samples.push((x, z));
                    Some(START.y)
                })
                .map_err(|error| format!("{error:?}"))?;
            revision = result.update.revision;
            assert_eq!(
                (result.update.outcome, result.delay, result.advanced_cells),
                expected
            );
        }
        assert_eq!(samples, [(1, 0), (2, 0)]);
        Ok(())
    }

    #[test]
    fn grounded_motion_stops_at_first_missing_or_steep_cell() -> Result<(), String> {
        use crate::virtual_motion::{MAX_CELLS_PER_STEP, SUBBLOCKS};
        let speed = SUBBLOCKS * u16::from(MAX_CELLS_PER_STEP);
        let profile =
            GroundProfile::new(speed, speed, 1, 2).map_err(|error| format!("{error:?}"))?;
        let mut objects = VirtualObjects::new(1);
        let revision = objects
            .register(ID, START)
            .and_then(|revision| objects.route(ID, revision, [4, 4]))
            .map_err(|error| format!("{error:?}"))?;
        let mut samples = Vec::new();
        let first = objects
            .step_grounded(ID, revision, profile, |x, z| {
                samples.push((x, z));
                (x < 2).then_some(START.y)
            })
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(first.advanced_cells, 2);
        assert_eq!(first.update.position, Position { x: 1, y: 1, z: 1 });
        assert_eq!(first.delay, Some(GroundDelay::TerrainUnknown));
        assert_eq!(samples, [(1, 0), (1, 1), (2, 1)]);
        assert!(objects.is_valid_checkpoint());

        let blocked = objects
            .step_grounded(ID, first.update.revision, profile, |_, _| Some(i32::MIN))
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(blocked.delay, Some(GroundDelay::GradeBlocked));
        assert_eq!(blocked.update.revision, first.update.revision);
        let mut count = 0;
        let next = objects
            .step_grounded(ID, blocked.update.revision, profile, |_, _| {
                count += 1;
                Some(START.y)
            })
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(count, MAX_CELLS_PER_STEP);
        assert_eq!(next.advanced_cells, MAX_CELLS_PER_STEP);
        assert_eq!(next.update.position, Position { x: 3, y: 1, z: 3 });
        Ok(())
    }

    #[test]
    fn missing_summary_does_not_advance_and_lease_preserves_latest_position() -> Result<(), Error> {
        let mut objects = VirtualObjects::new(1);
        let original = objects.register(ID, START)?;
        let current = objects.route(ID, original, [2, 0])?;
        let miss = objects.step(ID, current, |_, _| None)?;
        assert_eq!(miss.outcome, Outcome::TerrainUnknown);
        assert_eq!(miss.position, START);
        assert_eq!(miss.revision, current);
        assert_eq!(objects.materialize(ID, original), Err(Error::StaleRevision));
        let moved = Position { x: 10, y: 9, z: 10 };
        let changed = objects.relocate(ID, current, moved)?;
        let lease = objects.materialize(ID, changed)?;
        assert_eq!(lease.position, moved);
        assert_eq!(
            objects.materialize(ID, lease.revision),
            Err(Error::NotVirtual)
        );
        assert_eq!(
            objects.step(ID, lease.revision, |_, _| Some(2)),
            Err(Error::NotVirtual)
        );
        let refreshed = objects.dematerialize(ID, lease.revision, moved)?;
        assert_eq!(
            objects.dematerialize(ID, lease.revision, START),
            Err(Error::StaleRevision)
        );
        assert!(refreshed > lease.revision);
        Ok(())
    }
}

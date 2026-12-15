//! Binds plugin-owned virtual game objects to a single world's cached terrain.
use sculith_util::{
    virtual_journal::{Arrival, ArrivalId, JournalError, VirtualJournal},
    virtual_motion::GroundProfile,
    virtual_objects::{ActiveLease, Error, GroundUpdate, Position, Update, VirtualObjects},
    virtual_schedule::{
        Importance, MAX_OBJECTS, Nearby, ObjectKey, ScheduleError, VirtualSchedule,
    },
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

use super::{CachedTerrainSnapshot, World};

/// Immutable, reusable read frame. Capturing it doesn't open a chunk.
pub struct VirtualTerrainFrame {
    world: Uuid,
    terrain: Option<CachedTerrainSnapshot>,
    captured_at: Instant,
}

impl VirtualTerrainFrame {
    #[must_use]
    pub fn capture(world: &World) -> Self {
        Self {
            world: world.uuid,
            terrain: world.cached_terrain_snapshot(),
            captured_at: Instant::now(),
        }
    }

    /// Caches may outlive the worker. Don't use a held frame as current terrain.
    #[must_use]
    pub fn surface_y(&self, x: i32, z: i32) -> Option<i32> {
        if self.captured_at.elapsed() > Duration::from_secs(2) {
            return None;
        }
        self.terrain.as_ref()?.sample(x, z).map(|sample| sample.y)
    }
}

pub struct VirtualTransport {
    world: Uuid,
    objects: VirtualObjects,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportError {
    WrongWorld,
    Objects(Error),
}

impl VirtualTransport {
    #[must_use]
    pub const fn for_world(world: &World, capacity: usize) -> Self {
        Self {
            world: world.uuid,
            objects: VirtualObjects::new(capacity),
        }
    }

    /// Authoring, revision edits and the real actor lease are owned by the plugin.
    pub const fn objects_mut(&mut self) -> &mut VirtualObjects {
        &mut self.objects
    }

    /// Advance through summary data without mutation of the world or cache.
    /// Use one captured frame for a batch in the same world.
    pub fn step(
        &mut self,
        frame: &VirtualTerrainFrame,
        id: u128,
        revision: u64,
    ) -> Result<Update, TransportError> {
        if self.world != frame.world {
            return Err(TransportError::WrongWorld);
        }
        self.objects
            .step(id, revision, |x, z| frame.surface_y(x, z))
            .map_err(TransportError::Objects)
    }

    /// Opt-in ground motion using only the captured approximate surface.
    pub fn step_grounded(
        &mut self,
        frame: &VirtualTerrainFrame,
        id: u128,
        revision: u64,
        profile: GroundProfile,
    ) -> Result<GroundUpdate, TransportError> {
        if self.world != frame.world {
            return Err(TransportError::WrongWorld);
        }
        self.objects
            .step_grounded(id, revision, profile, |x, z| frame.surface_y(x, z))
            .map_err(TransportError::Objects)
    }
}

#[derive(Debug)]
pub enum ScheduledTransportError {
    WrongWorld,
    StaleHostLease,
    Journal(JournalError),
    Schedule(ScheduleError),
}

impl From<JournalError> for ScheduledTransportError {
    fn from(value: JournalError) -> Self {
        Self::Journal(value)
    }
}

impl From<ScheduleError> for ScheduledTransportError {
    fn from(value: ScheduleError) -> Self {
        Self::Schedule(value)
    }
}

/// Restart token for one durably leased native actor. Use the logical object
/// ID and lease revision to match the host's actor, not a session runtime ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostLease {
    world: Uuid,
    namespace: u128,
    id: u128,
    lease: ActiveLease,
}

impl HostLease {
    #[must_use]
    pub const fn id(&self) -> u128 {
        self.id
    }

    #[must_use]
    pub const fn lease(&self) -> ActiveLease {
        self.lease
    }
}

/// Result of inspecting the authoritative host registry or save data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostObservation {
    /// Host has not established whether the actor exists; keep the lease.
    Unknown,
    /// Host still owns the actor; keep the lease unchanged.
    Present,
    /// Host authoritatively established no native actor remains. Persist the
    /// final position before allowing virtual motion again. A cache miss or
    /// an unloaded chunk is not evidence that the actor is gone.
    Removed {
        position: Position,
        importance: Importance,
    },
}

/// Worker-owned simulation with a durable outbox.
///
/// A tick consumes an immutable terrain frame and makes at most one atomic
/// checkpoint per batch. Never
/// put this worker or its synchronous storage operations on a live world tick.
pub struct ScheduledTransport {
    world: Uuid,
    namespace: u128,
    journal: VirtualJournal,
    schedule: VirtualSchedule,
}

impl ScheduledTransport {
    pub fn open(
        world: &World,
        checkpoint: PathBuf,
        stable_namespace: u128,
        capacity: usize,
    ) -> Result<Self, ScheduledTransportError> {
        Self::open_for_world(world.uuid, checkpoint, stable_namespace, capacity)
    }

    fn open_for_world(
        world: Uuid,
        checkpoint: PathBuf,
        stable_namespace: u128,
        capacity: usize,
    ) -> Result<Self, ScheduledTransportError> {
        let journal = VirtualJournal::open(checkpoint, stable_namespace, capacity)?;
        let mut schedule = VirtualSchedule::new(MAX_OBJECTS);
        for (id, object) in journal.objects()?.iter() {
            let importance = if object.attached {
                Importance::Suspended
            } else {
                Importance::Normal
            };
            schedule.register(
                ObjectKey {
                    world: world.as_u128(),
                    id,
                },
                object.position,
                importance,
            )?;
        }
        Ok(Self {
            world,
            namespace: stable_namespace,
            journal,
            schedule,
        })
    }

    const fn key(&self, id: u128) -> ObjectKey {
        ObjectKey {
            world: self.world.as_u128(),
            id,
        }
    }

    pub fn register(
        &mut self,
        id: u128,
        position: Position,
        importance: Importance,
    ) -> Result<u64, ScheduledTransportError> {
        let key = self.key(id);
        self.schedule.register(key, position, importance)?;
        match self.journal.register(id, position) {
            Ok(revision) => Ok(revision),
            Err(err) => {
                let _ = self.schedule.remove(key);
                Err(err.into())
            }
        }
    }

    pub fn route(
        &mut self,
        id: u128,
        revision: u64,
        goal: [i32; 2],
    ) -> Result<u64, ScheduledTransportError> {
        Ok(self.journal.route(id, revision, goal)?)
    }

    pub fn relocate(
        &mut self,
        id: u128,
        revision: u64,
        position: Position,
    ) -> Result<u64, ScheduledTransportError> {
        let revision = self.journal.relocate(id, revision, position)?;
        self.schedule.relocate(self.key(id), position)?;
        Ok(revision)
    }

    pub fn set_data(
        &mut self,
        id: u128,
        revision: u64,
        data: Vec<u8>,
    ) -> Result<u64, ScheduledTransportError> {
        Ok(self.journal.set_data(id, revision, data)?)
    }

    pub fn materialize(
        &mut self,
        id: u128,
        revision: u64,
    ) -> Result<ActiveLease, ScheduledTransportError> {
        let lease = self.journal.materialize(id, revision)?;
        self.schedule
            .set_importance(self.key(id), Importance::Suspended)?;
        Ok(lease)
    }

    pub fn dematerialize(
        &mut self,
        id: u128,
        lease: u64,
        position: Position,
        importance: Importance,
    ) -> Result<u64, ScheduledTransportError> {
        let revision = self.journal.dematerialize(id, lease, position)?;
        self.schedule.relocate(self.key(id), position)?;
        self.schedule.set_importance(self.key(id), importance)?;
        Ok(revision)
    }

    /// Lists active leases for a serialized host recovery worker. Restored
    /// leases stay suspended until explicitly returned.
    pub fn active_leases(&self) -> Result<Vec<HostLease>, ScheduledTransportError> {
        Ok(self
            .journal
            .objects()?
            .iter()
            .filter(|(_, object)| object.attached)
            .map(|(id, object)| HostLease {
                world: self.world,
                namespace: self.namespace,
                id,
                lease: ActiveLease {
                    position: object.position,
                    revision: object.revision,
                },
            })
            .collect())
    }

    /// Reconcile the exact lease with host evidence. The host must serialize
    /// this operation against actor creation/removal and supply its authoritative
    /// observation, not merely a lookup from currently loaded chunks.
    pub fn reconcile_host_lease(
        &mut self,
        ticket: HostLease,
        observation: HostObservation,
    ) -> Result<Option<u64>, ScheduledTransportError> {
        if self.world != ticket.world {
            return Err(ScheduledTransportError::WrongWorld);
        }
        if self.namespace != ticket.namespace
            || !self
                .journal
                .objects()?
                .status(ticket.id)
                .is_some_and(|status| status.attached && status.revision == ticket.lease.revision)
        {
            return Err(ScheduledTransportError::StaleHostLease);
        }
        if let HostObservation::Removed {
            position,
            importance,
        } = observation
        {
            return self
                .dematerialize(ticket.id, ticket.lease.revision, position, importance)
                .map(Some);
        }
        Ok(None)
    }

    pub fn nearby(
        &self,
        center: [i32; 2],
        radius: u16,
        limit: usize,
    ) -> Result<Nearby, ScheduledTransportError> {
        Ok(self
            .schedule
            .nearby(self.world.as_u128(), center, radius, limit)?)
    }

    pub fn pending_arrivals(&self) -> Result<&[Arrival], ScheduledTransportError> {
        Ok(self.journal.pending()?)
    }

    pub fn acknowledge_arrival(&mut self, id: ArrivalId) -> Result<bool, ScheduledTransportError> {
        Ok(self.journal.acknowledge(id)?)
    }

    pub fn tick(
        &mut self,
        frame: &VirtualTerrainFrame,
        tick: u64,
        work_budget: usize,
    ) -> Result<Vec<(u128, Update)>, ScheduledTransportError> {
        let work = self.collect_work(frame, tick, work_budget)?;
        let updates = self
            .journal
            .step_batch(&work, |x, z| frame.surface_y(x, z))?;
        for &(id, update) in &updates {
            self.schedule.relocate(self.key(id), update.position)?;
        }
        Ok(updates)
    }

    /// Run a batch with one opted-in ground profile on the storage worker.
    /// Like `tick`, consumes this scheduler's single poll for the host tick.
    pub fn tick_grounded(
        &mut self,
        frame: &VirtualTerrainFrame,
        tick: u64,
        work_budget: usize,
        profile: GroundProfile,
    ) -> Result<Vec<(u128, GroundUpdate)>, ScheduledTransportError> {
        let work = self.collect_work(frame, tick, work_budget)?;
        let updates = self
            .journal
            .step_grounded_batch(&work, profile, |x, z| frame.surface_y(x, z))?;
        for &(id, update) in &updates {
            self.schedule
                .relocate(self.key(id), update.update.position)?;
        }
        Ok(updates)
    }

    fn collect_work(
        &mut self,
        frame: &VirtualTerrainFrame,
        tick: u64,
        work_budget: usize,
    ) -> Result<Vec<(u128, u64)>, ScheduledTransportError> {
        if self.world != frame.world {
            return Err(ScheduledTransportError::WrongWorld);
        }
        let mut work = Vec::new();
        let objects = self.journal.objects()?;
        for job in self.schedule.take_due(tick, work_budget)? {
            if self.schedule.claim(job)
                && let Some(object) = objects.status(job.key.id)
                && !object.attached
            {
                work.push((job.key.id, object.revision));
            }
        }
        Ok(work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_requires_authoritative_absence_before_rescheduling()
    -> Result<(), ScheduledTransportError> {
        let directory =
            std::env::temp_dir().join(format!("sculith-recover-host-{}", std::process::id()));
        std::fs::create_dir_all(&directory).map_err(JournalError::Storage)?;
        let checkpoint = directory.join("journal.json");
        let world = Uuid::from_u128(24);
        let start = Position { x: 0, y: 64, z: 0 };
        let mut engine = ScheduledTransport::open_for_world(world, checkpoint.clone(), 500, 8)?;
        let final_position = Position {
            x: 32,
            y: 81,
            z: -4,
        };
        let rev = engine.register(9, start, Importance::Normal)?;
        let rev = engine.route(9, rev, [final_position.x, final_position.z])?;
        let first = engine.materialize(9, rev)?;
        drop(engine);

        let mut engine = ScheduledTransport::open_for_world(world, checkpoint, 500, 8)?;
        let leases = engine.active_leases()?;
        assert_eq!(leases.len(), 1);
        let found = leases[0];
        assert_eq!((found.id(), found.lease()), (9, first));
        let frame = VirtualTerrainFrame {
            world,
            terrain: None,
            captured_at: Instant::now(),
        };
        for (tick, observation) in [(1, HostObservation::Unknown), (2, HostObservation::Present)] {
            assert_eq!(engine.reconcile_host_lease(found, observation)?, None);
            assert!(engine.tick(&frame, tick, 1)?.is_empty());
        }
        let mut wrong_world = found;
        wrong_world.world = Uuid::from_u128(11);
        assert!(matches!(
            engine.reconcile_host_lease(wrong_world, HostObservation::Unknown),
            Err(ScheduledTransportError::WrongWorld)
        ));
        let mut wrong_namespace = found;
        wrong_namespace.namespace += 1;
        assert!(matches!(
            engine.reconcile_host_lease(wrong_namespace, HostObservation::Unknown),
            Err(ScheduledTransportError::StaleHostLease)
        ));
        let recovered = engine.reconcile_host_lease(
            found,
            HostObservation::Removed {
                position: final_position,
                importance: Importance::High,
            },
        )?;
        assert!(recovered.is_some());
        assert!(engine.active_leases()?.is_empty());
        assert_eq!(
            engine
                .nearby([final_position.x, final_position.z], 0, 1)?
                .total_matches,
            1
        );
        assert_eq!(engine.nearby([start.x, start.z], 0, 1)?.total_matches, 0);
        let updates = engine.tick(&frame, 3, 1)?;
        assert_eq!(updates.len(), 1);
        let (id, update) = updates[0];
        assert_eq!(id, 9);
        assert_eq!(update.position, final_position);
        assert_eq!(
            update.outcome,
            sculith_util::virtual_objects::Outcome::Arrived
        );
        let next = engine.materialize(9, update.revision)?;
        assert_ne!(first.revision, next.revision);
        assert!(matches!(
            engine.reconcile_host_lease(found, HostObservation::Unknown),
            Err(ScheduledTransportError::StaleHostLease)
        ));
        assert_eq!(engine.active_leases()?[0].lease, next);
        drop(engine);
        std::fs::remove_dir_all(&directory).map_err(JournalError::Storage)?;
        Ok(())
    }
}

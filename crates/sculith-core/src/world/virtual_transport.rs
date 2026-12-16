//! Binds plugin-owned virtual game objects to a single world's cached terrain.
use sculith_util::{
    virtual_journal::{Arrival, ArrivalId, JournalError, VirtualJournal},
    virtual_motion::GroundProfile,
    virtual_objects::{
        ActiveLease, Error, GroundUpdate, Outcome, Position, Update, VirtualObjects,
    },
    virtual_schedule::{
        Importance, MAX_OBJECTS, Nearby, ObjectKey, QueueStatus, ScheduleError, SimulationPressure,
        VirtualSchedule,
    },
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

use super::{CachedTerrainSnapshot, World};

const MAX_TERRAIN_FRAME_AGE: Duration = Duration::from_secs(2);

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
        if self.captured_at.elapsed() > MAX_TERRAIN_FRAME_AGE {
            return None;
        }
        self.terrain
            .as_ref()?
            .sample_for_simulation(x, z, MAX_TERRAIN_FRAME_AGE)
            .map(|sample| sample.y)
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
    pub const fn world(&self) -> Uuid {
        self.world
    }

    #[must_use]
    pub const fn namespace(&self) -> u128 {
        self.namespace
    }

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

/// Result of one host activation request carrying a durable lease ticket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostActivation {
    /// The native actor was installed and associated with this exact ticket.
    Active,
    /// No actor was installed or can later appear from this request.
    ConfirmedAbsent { importance: Importance },
    /// Activation may have taken effect; do not retry or schedule the object.
    Unknown,
}

/// Lifecycle bridge implemented by a trusted plugin that owns native actors.
/// Use it only from a serialized worker, not a world tick or network thread.
/// Host operations must use their normal world-safe dispatch, must not load or
/// generate chunks, and must identify actors by world, namespace, ID and lease
/// revision. Never claim removal solely because an actor is not loaded.
pub trait HostActorLifecycle {
    /// Preflight only; must never create, remove or change an actor.
    fn ready(&mut self, world: Uuid, id: u128, position: Position) -> bool;

    /// Install exactly one native actor for the ticket, or explicitly say that
    /// the result cannot yet be established. Persistent actors also need a
    /// plugin-owned identity in their save data for recovery.
    fn activate(&mut self, ticket: HostLease, data: &[u8]) -> HostActivation;

    /// Recover only on authoritative evidence for this exact ticket.
    fn observe(&mut self, ticket: HostLease) -> HostObservation;

    /// Stop the native actor, capture its last position and confirm no saved
    /// or queued copy can reappear before returning `Removed`.
    fn separate(&mut self, ticket: HostLease) -> HostObservation;
}

/// Optional host capability for lossless detach over the native-removal crash
/// gap. Pin the validated actor's movement on the host-safe executor before
/// returning its actual final pose. Returning `None` makes no removal attempt.
/// Keep the actor pinned until removal, or explicitly abandon the attempt.
/// Still use authoritative registry/save evidence after restart; a missing
/// unloaded entity is not proof of removal.
pub trait CheckpointedHostLifecycle: HostActorLifecycle {
    fn pin_separation_pose(&mut self, ticket: HostLease) -> Option<Position>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostAttach {
    /// No native operation was attempted; the virtual object can still move.
    Deferred,
    Active(HostLease),
    /// Never retry with this result. Reconcile the same ticket via observation.
    Pending(HostLease),
    RolledBack {
        revision: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostRecovery {
    pub present: usize,
    pub unknown: usize,
    pub returned: usize,
}

/// Worker-owned simulation with a durable outbox.
///
/// A tick consumes an immutable terrain frame and makes at most one atomic
/// checkpoint per batch. Never put this worker or its synchronous storage operations on a live world tick.
pub struct ScheduledTransport {
    world: Uuid,
    namespace: u128,
    journal: VirtualJournal,
    schedule: VirtualSchedule,
    event_driven: bool,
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

    /// Open at plugin startup and reconcile durable leases against the host
    /// registry. An unavailable host leaves affected actors suspended until
    /// another worker reconciliation; it does not block virtual-only entries.
    pub fn open_with_host(
        world: &World,
        checkpoint: PathBuf,
        stable_namespace: u128,
        capacity: usize,
        host: &mut impl HostActorLifecycle,
    ) -> Result<(Self, HostRecovery), ScheduledTransportError> {
        let mut worker = Self::open(world, checkpoint, stable_namespace, capacity)?;
        let recovery = worker.recover_with_host(host)?;
        Ok((worker, recovery))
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
            event_driven: false,
        })
    }

    /// Opt in to parking idle or finished virtual objects between external
    /// events. Motion and unresolved terrain continue at their normal cadence.
    /// Enable again after reopening; sleeping is not persisted.
    pub const fn enable_event_driven(&mut self) {
        self.event_driven = true;
    }

    /// Coalesce an external plugin event into normal scheduled work. This is
    /// an ID-specific notification, not a global wake or a native activation.
    pub fn notify_virtual_event(&mut self, id: u128) -> Result<bool, ScheduledTransportError> {
        if !self.event_driven {
            return Ok(false);
        }
        Ok(self.schedule.wake(self.key(id))?)
    }

    /// Inspect this worker's backlog without advancing the tick or reading terrain.
    #[must_use]
    pub fn queue_status(&self) -> QueueStatus {
        self.schedule.queue_status()
    }

    /// Explicitly opt one plugin-owned virtual object into adaptive cadence.
    /// This setting is local to the worker and must be applied after restart.
    pub fn enable_adaptive_simulation(&mut self, id: u128) -> Result<(), ScheduledTransportError> {
        Ok(self.schedule.enable_adaptive(self.key(id))?)
    }

    /// Supply a known nearest observer distance in blocks and measured plugin
    /// work pressure. Do not call for unknown observations.
    pub fn update_adaptive_interest(
        &mut self,
        id: u128,
        distance: Option<u32>,
        pressure: SimulationPressure,
    ) -> Result<bool, ScheduledTransportError> {
        Ok(self
            .schedule
            .adapt_importance(self.key(id), distance, pressure)?)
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
        let revision = self.journal.route(id, revision, goal)?;
        self.notify_virtual_event(id)?;
        Ok(revision)
    }

    /// Persist an explicit XYZ route. Advance with `tick` or
    /// `tick_with_optional_terrain`, not the grounded-only poll.
    pub fn route_spatial(
        &mut self,
        id: u128,
        revision: u64,
        goal: Position,
    ) -> Result<u64, ScheduledTransportError> {
        let revision = self.journal.route_spatial(id, revision, goal)?;
        self.notify_virtual_event(id)?;
        Ok(revision)
    }

    /// Persist a direct XYZ coordinate edit and update its spatial index,
    /// even if the world's terrain cache has not been built.
    pub fn relocate(
        &mut self,
        id: u128,
        revision: u64,
        position: Position,
    ) -> Result<u64, ScheduledTransportError> {
        let revision = self.journal.relocate(id, revision, position)?;
        self.schedule.relocate(self.key(id), position)?;
        self.notify_virtual_event(id)?;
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

    /// Commit the virtual-to-native fence first. Never let a host install a
    /// native actor while virtual polling can still advance the same object.
    pub fn activate_with_host(
        &mut self,
        host: &mut impl HostActorLifecycle,
        id: u128,
        revision: u64,
    ) -> Result<HostAttach, ScheduledTransportError> {
        let Some(status) = self.journal.objects()?.status(id) else {
            return Err(ScheduledTransportError::StaleHostLease);
        };
        if status.attached || status.revision != revision {
            return Err(ScheduledTransportError::StaleHostLease);
        }
        if !host.ready(self.world, id, status.position) {
            return Ok(HostAttach::Deferred);
        }
        let lease = self.materialize(id, revision)?;
        let ticket = self.host_lease(id, lease);
        let data = self.journal.data(id)?.unwrap_or_default();
        match host.activate(ticket, data) {
            HostActivation::Active => Ok(HostAttach::Active(ticket)),
            HostActivation::Unknown => Ok(HostAttach::Pending(ticket)),
            HostActivation::ConfirmedAbsent { importance } => self
                .dematerialize(id, lease.revision, lease.position, importance)
                .map(|revision| HostAttach::RolledBack { revision }),
        }
    }

    /// Stop only the host actor associated with the exact current lease.
    /// Virtual scheduling resumes only if that host verifies it is absent.
    pub fn separate_with_host(
        &mut self,
        host: &mut impl HostActorLifecycle,
        ticket: HostLease,
    ) -> Result<Option<u64>, ScheduledTransportError> {
        self.validate_host_lease(ticket)?;
        self.reconcile_host_lease(ticket, host.separate(ticket))
    }

    /// Pin and persist final native coordinates before allowing host removal.
    /// If the process stops between physical removal and its acknowledgement,
    /// recovery sees the pinned position on the still-attached lease ticket.
    pub fn separate_checkpointed_host(
        &mut self,
        host: &mut impl CheckpointedHostLifecycle,
        ticket: HostLease,
    ) -> Result<Option<u64>, ScheduledTransportError> {
        self.validate_host_lease(ticket)?;
        let Some(position) = host.pin_separation_pose(ticket) else {
            return Ok(None);
        };
        self.journal
            .checkpoint_active_pose(ticket.id, ticket.lease.revision, position)?;
        self.schedule.relocate(self.key(ticket.id), position)?;
        let pinned = self.host_lease(
            ticket.id,
            ActiveLease {
                position,
                ..ticket.lease
            },
        );
        match host.separate(pinned) {
            HostObservation::Removed { importance, .. } => self.reconcile_host_lease(
                pinned,
                HostObservation::Removed {
                    position,
                    importance,
                },
            ),
            HostObservation::Unknown | HostObservation::Present => Ok(None),
        }
    }

    /// Reconcile startup or interrupted work off-thread, at most once for each
    /// durable active lease per call (bounded by MAX_OBJECTS).
    pub fn recover_with_host(
        &mut self,
        host: &mut impl HostActorLifecycle,
    ) -> Result<HostRecovery, ScheduledTransportError> {
        let mut recovery = HostRecovery::default();
        for ticket in self.active_leases()? {
            let observation = host.observe(ticket);
            self.reconcile_host_lease(ticket, observation)?;
            match observation {
                HostObservation::Present => recovery.present += 1,
                HostObservation::Unknown => recovery.unknown += 1,
                HostObservation::Removed { .. } => recovery.returned += 1,
            }
        }
        Ok(recovery)
    }

    const fn host_lease(&self, id: u128, lease: ActiveLease) -> HostLease {
        HostLease {
            world: self.world,
            namespace: self.namespace,
            id,
            lease,
        }
    }

    /// Lists active leases for a serialized host recovery worker. Restored
    /// leases stay suspended until explicitly returned.
    pub fn active_leases(&self) -> Result<Vec<HostLease>, ScheduledTransportError> {
        Ok(self
            .journal
            .objects()?
            .iter()
            .filter(|(_, object)| object.attached)
            .map(|(id, object)| {
                self.host_lease(
                    id,
                    ActiveLease {
                        position: object.position,
                        revision: object.revision,
                    },
                )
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
        self.validate_host_lease(ticket)?;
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

    fn validate_host_lease(&self, ticket: HostLease) -> Result<(), ScheduledTransportError> {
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
        Ok(())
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
        self.tick_with_optional_terrain(Some(frame), tick, work_budget)
    }

    /// Advance spatial routes even when no terrain frame exists. Ground
    /// routes continue to wait for real samples, rather than guessing height.
    pub fn tick_with_optional_terrain(
        &mut self,
        frame: Option<&VirtualTerrainFrame>,
        tick: u64,
        work_budget: usize,
    ) -> Result<Vec<(u128, Update)>, ScheduledTransportError> {
        if frame.is_some_and(|frame| self.world != frame.world) {
            return Err(ScheduledTransportError::WrongWorld);
        }
        let work = self.collect_work(tick, work_budget)?;
        let updates = self
            .journal
            .step_batch(&work, |x, z| frame.and_then(|frame| frame.surface_y(x, z)))?;
        for &(id, update) in &updates {
            self.schedule.relocate(self.key(id), update.position)?;
            if self.event_driven && matches!(update.outcome, Outcome::Idle | Outcome::Arrived) {
                self.schedule.park_idle(self.key(id))?;
            }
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
        if self.world != frame.world {
            return Err(ScheduledTransportError::WrongWorld);
        }
        let work = self.collect_work(tick, work_budget)?;
        let updates = self
            .journal
            .step_grounded_batch(&work, profile, |x, z| frame.surface_y(x, z))?;
        for &(id, update) in &updates {
            self.schedule
                .relocate(self.key(id), update.update.position)?;
            if self.event_driven
                && (update.update.outcome == Outcome::Arrived
                    || update.update.outcome == Outcome::Idle && update.delay.is_none())
            {
                self.schedule.park_idle(self.key(id))?;
            }
        }
        Ok(updates)
    }

    fn collect_work(
        &mut self,
        tick: u64,
        work_budget: usize,
    ) -> Result<Vec<(u128, u64)>, ScheduledTransportError> {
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
    fn coordinate_edits_and_spatial_routes_work_without_any_terrain()
    -> Result<(), ScheduledTransportError> {
        let checkpoint =
            std::env::temp_dir().join(format!("sculith-cold-xyz-{}.json", std::process::id()));
        let world = Uuid::from_u128(25);
        let start = Position {
            x: -2,
            y: 80,
            z: -1,
        };
        let via = Position {
            x: 48,
            y: 129,
            z: -20,
        };
        let finish = Position {
            x: 50,
            y: 130,
            z: -22,
        };
        let mut worker = ScheduledTransport::open_for_world(world, checkpoint.clone(), 501, 8)?;
        let rev = worker.register(11, start, Importance::High)?;
        let rev = worker.relocate(11, rev, via)?;
        assert_eq!(worker.nearby([start.x, start.z], 0, 1)?.total_matches, 0);
        assert_eq!(worker.nearby([via.x, via.z], 0, 1)?.total_matches, 1);
        worker.route_spatial(11, rev, finish)?;
        let ground = worker.register(12, start, Importance::High)?;
        worker.route(12, ground, [start.x + 1, start.z])?;
        let first = worker.tick_with_optional_terrain(None, 1, 2)?;
        assert_eq!(
            first[0].1.position,
            Position {
                x: 49,
                y: 130,
                z: -21
            }
        );
        assert_eq!(
            first[1].1.outcome,
            sculith_util::virtual_objects::Outcome::TerrainUnknown
        );
        assert_eq!(first[1].1.position, start);
        drop(worker);
        let mut worker = ScheduledTransport::open_for_world(world, checkpoint.clone(), 501, 8)?;
        let end = worker.tick_with_optional_terrain(None, 4, 2)?;
        assert_eq!(end[0].1.position, finish);
        assert_eq!(
            end[0].1.outcome,
            sculith_util::virtual_objects::Outcome::Arrived
        );
        assert_eq!(worker.pending_arrivals()?.len(), 1);
        let again = worker.tick_with_optional_terrain(None, 8, 2)?;
        assert_eq!(
            again[0].1.outcome,
            sculith_util::virtual_objects::Outcome::Idle
        );
        assert_eq!(worker.pending_arrivals()?.len(), 1);
        drop(worker);
        std::fs::remove_file(checkpoint).map_err(JournalError::Storage)?;
        Ok(())
    }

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

    #[test]
    fn coordinator_fences_materialization_then_recovers_and_separates()
    -> Result<(), ScheduledTransportError> {
        struct Host {
            ready: bool,
            activation: HostActivation,
            observation: HostObservation,
            activated: usize,
            separated: usize,
        }

        impl HostActorLifecycle for Host {
            fn ready(&mut self, _world: Uuid, _id: u128, _position: Position) -> bool {
                self.ready
            }

            fn activate(&mut self, ticket: HostLease, data: &[u8]) -> HostActivation {
                assert_eq!(ticket.world(), Uuid::from_u128(44));
                assert_eq!(ticket.namespace(), 222);
                assert_eq!(data, b"owned");
                self.activated += 1;
                self.activation
            }

            fn observe(&mut self, _ticket: HostLease) -> HostObservation {
                self.observation
            }

            fn separate(&mut self, _ticket: HostLease) -> HostObservation {
                self.separated += 1;
                self.observation
            }
        }

        let directory =
            std::env::temp_dir().join(format!("sculith-host-flow-{}", std::process::id()));
        std::fs::create_dir_all(&directory).map_err(JournalError::Storage)?;
        let path = directory.join("journal.json");
        let world = Uuid::from_u128(44);
        let initial = Position { x: 2, y: 80, z: 3 };
        let mut engine = ScheduledTransport::open_for_world(world, path.clone(), 222, 4)?;
        let rev = engine.register(7, initial, Importance::High)?;
        let rev = engine.set_data(7, rev, b"owned".to_vec())?;
        let mut host = Host {
            ready: false,
            activation: HostActivation::Unknown,
            observation: HostObservation::Unknown,
            activated: 0,
            separated: 0,
        };
        assert_eq!(
            engine.activate_with_host(&mut host, 7, rev)?,
            HostAttach::Deferred
        );
        assert_eq!(host.activated, 0);
        assert!(engine.active_leases()?.is_empty());

        host.ready = true;
        let result = engine.activate_with_host(&mut host, 7, rev)?;
        let HostAttach::Pending(ticket) = result else {
            return Err(ScheduledTransportError::StaleHostLease);
        };
        assert_eq!(host.activated, 1);
        assert_eq!(engine.active_leases()?, [ticket]);
        drop(engine);

        let mut engine = ScheduledTransport::open_for_world(world, path.clone(), 222, 4)?;
        let unknown = engine.recover_with_host(&mut host)?;
        assert_eq!(unknown.unknown, 1);
        assert_eq!(engine.active_leases()?, [ticket]);
        host.observation = HostObservation::Present;
        assert_eq!(engine.recover_with_host(&mut host)?.present, 1);
        assert_eq!(engine.separate_with_host(&mut host, ticket)?, None);
        let final_position = Position { x: 99, y: 81, z: 2 };
        host.observation = HostObservation::Removed {
            position: final_position,
            importance: Importance::High,
        };
        let Some(recovered) = engine.separate_with_host(&mut host, ticket)? else {
            return Err(ScheduledTransportError::StaleHostLease);
        };
        assert_eq!(host.separated, 2);
        assert!(engine.active_leases()?.is_empty());
        assert!(matches!(
            engine.separate_with_host(&mut host, ticket),
            Err(ScheduledTransportError::StaleHostLease)
        ));
        assert_eq!(host.separated, 2);
        host.activation = HostActivation::ConfirmedAbsent {
            importance: Importance::High,
        };
        let failed = engine.activate_with_host(&mut host, 7, recovered)?;
        assert!(matches!(failed, HostAttach::RolledBack { revision } if revision > recovered));
        assert_eq!(host.activated, 2);
        drop(engine);
        let engine = ScheduledTransport::open_for_world(world, path, 222, 4)?;
        assert!(engine.active_leases()?.is_empty());
        assert_eq!(engine.nearby([99, 2], 0, 1)?.total_matches, 1);
        std::fs::remove_dir_all(directory).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn event_driven_transport_parks_idle_and_rearms_only_virtual_objects()
    -> Result<(), ScheduledTransportError> {
        let directory =
            std::env::temp_dir().join(format!("sculith-event-wake-{}", std::process::id()));
        std::fs::create_dir_all(&directory).map_err(JournalError::Storage)?;
        let world = Uuid::from_u128(77);
        let start = Position { x: 0, y: 60, z: 0 };
        let mut worker =
            ScheduledTransport::open_for_world(world, directory.join("event.json"), 141, 4)?;
        worker.enable_event_driven();
        let revision = worker.register(2, start, Importance::Low)?;
        let first = worker.tick_with_optional_terrain(None, 20, 1)?;
        assert_eq!(
            first[0].1.outcome,
            sculith_util::virtual_objects::Outcome::Idle
        );
        assert!(worker.tick_with_optional_terrain(None, 200, 1)?.is_empty());
        let goal = Position { x: 1, ..start };
        worker.route_spatial(2, revision, goal)?;
        assert!(!worker.notify_virtual_event(2)?);
        let arrived = worker.tick_with_optional_terrain(None, 201, 1)?;
        assert_eq!(arrived[0].1.position, goal);
        assert_eq!(
            arrived[0].1.outcome,
            sculith_util::virtual_objects::Outcome::Arrived
        );
        assert!(worker.tick_with_optional_terrain(None, 300, 1)?.is_empty());
        assert_eq!(worker.pending_arrivals()?.len(), 1);
        assert!(worker.notify_virtual_event(2)?);
        assert!(!worker.notify_virtual_event(2)?);
        let lease = worker.materialize(2, arrived[0].1.revision)?;
        assert!(!worker.notify_virtual_event(2)?);
        assert!(worker.tick_with_optional_terrain(None, 400, 1)?.is_empty());
        worker.dematerialize(2, lease.revision, goal, Importance::High)?;
        assert_eq!(worker.tick_with_optional_terrain(None, 401, 1)?.len(), 1);
        assert!(worker.tick_with_optional_terrain(None, 450, 1)?.is_empty());
        drop(worker);
        std::fs::remove_dir_all(directory).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn event_driven_ground_routes_retry_active_motion_and_missing_terrain()
    -> Result<(), ScheduledTransportError> {
        let directory =
            std::env::temp_dir().join(format!("sculith-event-ground-{}", std::process::id()));
        std::fs::create_dir_all(&directory).map_err(JournalError::Storage)?;
        let world = Uuid::from_u128(78);
        let profile = GroundProfile::new(256, 128, 1, 1)
            .map_err(|_| ScheduledTransportError::StaleHostLease)?;
        let frame = VirtualTerrainFrame {
            world,
            terrain: None,
            captured_at: Instant::now(),
        };
        let mut worker =
            ScheduledTransport::open_for_world(world, directory.join("event.json"), 142, 4)?;
        worker.enable_event_driven();
        let revision = worker.register(2, Position { x: 0, y: 60, z: 0 }, Importance::High)?;
        worker.route(2, revision, [1, 0])?;
        let accelerating = worker.tick_grounded(&frame, 1, 1, profile)?;
        assert_eq!(accelerating[0].1.update.outcome, Outcome::Idle);
        assert!(accelerating[0].1.delay.is_some());
        assert_eq!(
            worker.tick_grounded(&frame, 2, 1, profile)?[0]
                .1
                .update
                .outcome,
            Outcome::TerrainUnknown
        );
        assert_eq!(
            worker.tick_grounded(&frame, 3, 1, profile)?[0]
                .1
                .update
                .outcome,
            Outcome::TerrainUnknown
        );
        drop(worker);
        std::fs::remove_dir_all(directory).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn checkpointed_separation_preserves_final_pose_after_host_disappears()
    -> Result<(), ScheduledTransportError> {
        struct Host {
            pinned: Option<Position>,
            exists: bool,
            removals: usize,
        }
        impl HostActorLifecycle for Host {
            fn ready(&mut self, _: Uuid, _: u128, _: Position) -> bool {
                true
            }
            fn activate(&mut self, _: HostLease, _: &[u8]) -> HostActivation {
                self.exists = true;
                HostActivation::Active
            }
            fn observe(&mut self, ticket: HostLease) -> HostObservation {
                if self.exists {
                    HostObservation::Present
                } else {
                    HostObservation::Removed {
                        position: ticket.lease().position,
                        importance: Importance::High,
                    }
                }
            }
            fn separate(&mut self, _: HostLease) -> HostObservation {
                self.removals += 1;
                self.exists = false;
                // Native removal happened, but this process never received a
                // definitive acknowledgement before its worker was restarted.
                HostObservation::Unknown
            }
        }
        impl CheckpointedHostLifecycle for Host {
            fn pin_separation_pose(&mut self, _: HostLease) -> Option<Position> {
                self.pinned
            }
        }
        let directory =
            std::env::temp_dir().join(format!("sculith-detach-gap-{}", std::process::id()));
        std::fs::create_dir_all(&directory).map_err(JournalError::Storage)?;
        let path = directory.join("journal.json");
        let world = Uuid::from_u128(444);
        let initial = Position { x: 0, y: 66, z: 0 };
        let final_pose = Position {
            x: 90,
            y: 89,
            z: -44,
        };
        let mut worker = ScheduledTransport::open_for_world(world, path.clone(), 444, 2)?;
        let revision = worker.register(2, initial, Importance::High)?;
        let mut host = Host {
            pinned: None,
            exists: false,
            removals: 0,
        };
        let HostAttach::Active(ticket) = worker.activate_with_host(&mut host, 2, revision)? else {
            return Err(ScheduledTransportError::StaleHostLease);
        };
        assert_eq!(worker.separate_checkpointed_host(&mut host, ticket)?, None);
        assert_eq!(host.removals, 0);
        host.pinned = Some(Position {
            x: i32::MAX,
            ..final_pose
        });
        assert!(
            worker
                .separate_checkpointed_host(&mut host, ticket)
                .is_err()
        );
        assert_eq!(host.removals, 0);
        host.pinned = Some(final_pose);
        assert_eq!(worker.separate_checkpointed_host(&mut host, ticket)?, None);
        assert_eq!(host.removals, 1);
        drop(worker);

        let mut worker = ScheduledTransport::open_for_world(world, path, 444, 2)?;
        let recovered_ticket = worker.active_leases()?[0];
        assert_eq!(recovered_ticket.lease().revision, ticket.lease().revision);
        assert_eq!(recovered_ticket.lease().position, final_pose);
        assert_eq!(worker.recover_with_host(&mut host)?.returned, 1);
        assert!(worker.active_leases()?.is_empty());
        assert_eq!(
            worker
                .nearby([final_pose.x, final_pose.z], 0, 1)?
                .total_matches,
            1
        );
        assert_eq!(
            worker.nearby([initial.x, initial.z], 0, 1)?.total_matches,
            0
        );
        assert!(matches!(
            worker.separate_checkpointed_host(&mut host, ticket),
            Err(ScheduledTransportError::StaleHostLease)
        ));
        assert_eq!(host.removals, 1);
        drop(worker);
        std::fs::remove_dir_all(directory).map_err(JournalError::Storage)?;
        Ok(())
    }
}

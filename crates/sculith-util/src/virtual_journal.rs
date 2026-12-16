//! At-least-once durable arrivals: checkpoint state and pending event IDs together.
//!
//! Receivers must deduplicate by the stable event ID in their own durable transaction.
use crate::{
    virtual_motion::GroundProfile,
    virtual_objects::{
        ActiveLease, Error as ObjectError, GroundUpdate, Outcome, Position, Update, VirtualObjects,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const VERSION: u32 = 1;
const MAX_PENDING: usize = 4096;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
static TEMP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ArrivalId {
    pub namespace: u128,
    pub object: u128,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Arrival {
    pub id: ArrivalId,
    pub position: Position,
}

#[derive(Clone, Deserialize, Serialize)]
struct Checkpoint {
    version: u32,
    namespace: u128,
    objects: VirtualObjects,
    pending: Vec<Arrival>,
}

#[derive(Debug)]
pub enum JournalError {
    Storage(io::Error),
    Format(serde_json::Error),
    InvalidCheckpoint,
    UncertainCommit,
    OutboxFull,
    Object(ObjectError),
}

pub struct VirtualJournal {
    path: PathBuf,
    checkpoint: Checkpoint,
    uncertain: bool,
    _writer_lock: File,
}

impl VirtualJournal {
    /// A journal is single-writer and must use a stable world/scene namespace.
    pub fn open(path: PathBuf, namespace: u128, capacity: usize) -> Result<Self, JournalError> {
        let name = path.file_name().ok_or(JournalError::InvalidCheckpoint)?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        let writer_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_file_name(lock_name))
            .map_err(JournalError::Storage)?;
        writer_lock
            .try_lock()
            .map_err(|err| JournalError::Storage(io::Error::other(err.to_string())))?;
        let checkpoint = match File::open(&path) {
            Ok(file) => read(file, namespace)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Checkpoint {
                version: VERSION,
                namespace,
                objects: VirtualObjects::new(capacity),
                pending: Vec::new(),
            },
            Err(err) => return Err(JournalError::Storage(err)),
        };
        Ok(Self {
            path,
            checkpoint,
            uncertain: false,
            _writer_lock: writer_lock,
        })
    }

    pub fn register(&mut self, id: u128, position: Position) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.register(id, position))
    }

    pub fn route(&mut self, id: u128, revision: u64, goal: [i32; 2]) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.route(id, revision, goal))
    }

    /// Persist an explicit XYZ route without reading any terrain.
    pub fn route_spatial(
        &mut self,
        id: u128,
        revision: u64,
        goal: Position,
    ) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.route_spatial(id, revision, goal))
    }

    pub fn relocate(
        &mut self,
        id: u128,
        revision: u64,
        position: Position,
    ) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.relocate(id, revision, position))
    }

    pub fn set_data(
        &mut self,
        id: u128,
        revision: u64,
        data: Vec<u8>,
    ) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.set_data(id, revision, data))
    }

    pub fn data(&self, id: u128) -> Result<Option<&[u8]>, JournalError> {
        self.ready()?;
        Ok(self.checkpoint.objects.data(id))
    }

    pub fn materialize(&mut self, id: u128, revision: u64) -> Result<ActiveLease, JournalError> {
        self.edit_objects(|objects| objects.materialize(id, revision))
    }

    /// Durably retain a pinned native pose without releasing its lease.
    pub fn checkpoint_active_pose(
        &mut self,
        id: u128,
        lease: u64,
        position: Position,
    ) -> Result<(), JournalError> {
        self.ready()?;
        if self.checkpoint.objects.status(id).is_some_and(|entry| {
            entry.attached && entry.revision == lease && entry.position == position
        }) {
            return Ok(());
        }
        self.edit_objects(|objects| objects.checkpoint_active_pose(id, lease, position))
    }

    pub fn dematerialize(
        &mut self,
        id: u128,
        lease: u64,
        position: Position,
    ) -> Result<u64, JournalError> {
        self.edit_objects(|objects| objects.dematerialize(id, lease, position))
    }

    pub fn remove(&mut self, id: u128, revision: u64) -> Result<(), JournalError> {
        self.edit_objects(|objects| objects.remove(id, revision))
    }

    fn edit_objects<T>(
        &mut self,
        edit: impl FnOnce(&mut VirtualObjects) -> Result<T, ObjectError>,
    ) -> Result<T, JournalError> {
        self.ready()?;
        let mut candidate = self.checkpoint.clone();
        let result = edit(&mut candidate.objects).map_err(JournalError::Object)?;
        self.commit(candidate)?;
        Ok(result)
    }

    pub fn objects(&self) -> Result<&VirtualObjects, JournalError> {
        self.ready()?;
        Ok(&self.checkpoint.objects)
    }

    pub fn step(
        &mut self,
        id: u128,
        revision: u64,
        sample: impl FnMut(i32, i32) -> Option<i32>,
    ) -> Result<Update, JournalError> {
        self.step_batch(&[(id, revision)], sample)?
            .pop()
            .map(|(_, update)| update)
            .ok_or(JournalError::InvalidCheckpoint)
    }

    /// Persist a batch and its outbox in one file replacement. Run on a storage
    /// worker, not a world tick. The sampler must already be memory-only.
    pub fn step_batch(
        &mut self,
        work: &[(u128, u64)],
        mut sample: impl FnMut(i32, i32) -> Option<i32>,
    ) -> Result<Vec<(u128, Update)>, JournalError> {
        self.apply_batch(
            work,
            |idle| idle,
            |objects, id, revision| {
                let update = objects.step(id, revision, &mut sample)?;
                Ok((update, update))
            },
        )
    }

    /// Apply a grounded motion profile on a storage worker. A safe prefix
    /// and any resulting arrival are committed in the same checkpoint.
    pub fn step_grounded_batch(
        &mut self,
        work: &[(u128, u64)],
        profile: GroundProfile,
        mut sample: impl FnMut(i32, i32) -> Option<i32>,
    ) -> Result<Vec<(u128, GroundUpdate)>, JournalError> {
        self.apply_batch(
            work,
            |idle| GroundUpdate {
                update: idle,
                delay: None,
                advanced_cells: 0,
            },
            |objects, id, revision| {
                let update = objects.step_grounded(id, revision, profile, &mut sample)?;
                Ok((update.update, update))
            },
        )
    }

    fn apply_batch<T>(
        &mut self,
        work: &[(u128, u64)],
        idle_result: impl Fn(Update) -> T,
        mut step: impl FnMut(&mut VirtualObjects, u128, u64) -> Result<(Update, T), ObjectError>,
    ) -> Result<Vec<(u128, T)>, JournalError> {
        self.ready()?;
        if work.len() > crate::virtual_schedule::MAX_STEPS_PER_TICK {
            return Err(JournalError::InvalidCheckpoint);
        }
        let mut updates = Vec::with_capacity(work.len());
        // An idle-only poll should not copy every object's state/payload or
        // the pending outbox. Keep the same validation and result ordering.
        for &(id, revision) in work {
            let Some(idle) = self
                .checkpoint
                .objects
                .idle_update(id, revision)
                .map_err(JournalError::Object)?
            else {
                break;
            };
            updates.push((id, idle_result(idle)));
        }
        let remaining = &work[updates.len()..];
        if remaining.is_empty() {
            return Ok(updates);
        }
        let mut candidate = self.checkpoint.clone();
        let mut edited = false;
        for &(id, revision) in remaining {
            let (update, result) =
                step(&mut candidate.objects, id, revision).map_err(JournalError::Object)?;
            if update.outcome == Outcome::Arrived {
                if candidate.pending.len() == MAX_PENDING {
                    return Err(JournalError::OutboxFull);
                }
                candidate.pending.push(Arrival {
                    id: ArrivalId {
                        namespace: self.checkpoint.namespace,
                        object: id,
                        revision: update.revision,
                    },
                    position: update.position,
                });
            }
            edited |= update.revision != revision;
            updates.push((id, result));
        }
        if edited {
            self.commit(candidate)?;
        }
        Ok(updates)
    }

    pub fn pending(&self) -> Result<&[Arrival], JournalError> {
        self.ready()?;
        Ok(&self.checkpoint.pending)
    }

    /// Acknowledge only after the consuming plugin has durably applied this ID.
    pub fn acknowledge(&mut self, id: ArrivalId) -> Result<bool, JournalError> {
        self.ready()?;
        let mut candidate = self.checkpoint.clone();
        let before = candidate.pending.len();
        candidate.pending.retain(|event| event.id != id);
        if candidate.pending.len() == before {
            return Ok(false);
        }
        self.commit(candidate)?;
        Ok(true)
    }

    const fn ready(&self) -> Result<(), JournalError> {
        if self.uncertain {
            Err(JournalError::UncertainCommit)
        } else {
            Ok(())
        }
    }

    fn commit(&mut self, checkpoint: Checkpoint) -> Result<(), JournalError> {
        let bytes = serde_json::to_vec(&checkpoint).map_err(JournalError::Format)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(JournalError::InvalidCheckpoint);
        }
        // On a write/sync error, reopen before further mutations: rename may
        // already have occurred when the directory sync fails.
        if let Err(err) = replace(&self.path, &bytes) {
            self.uncertain = true;
            return Err(JournalError::Storage(err));
        }
        self.checkpoint = checkpoint;
        Ok(())
    }
}

fn read(file: File, namespace: u128) -> Result<Checkpoint, JournalError> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(JournalError::Storage)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(JournalError::InvalidCheckpoint);
    }
    let snapshot: Checkpoint = serde_json::from_slice(&bytes).map_err(JournalError::Format)?;
    if snapshot.version != VERSION
        || snapshot.namespace != namespace
        || !snapshot.objects.is_valid_checkpoint()
        || snapshot.pending.len() > MAX_PENDING
        || !snapshot
            .pending
            .windows(2)
            .all(|pair| pair[0].id.revision < pair[1].id.revision)
        || snapshot.pending.iter().any(|arrival| {
            arrival.id.namespace != namespace
                || !snapshot
                    .objects
                    .valid_arrival(arrival.id.revision, arrival.position)
        })
    {
        return Err(JournalError::InvalidCheckpoint);
    }
    Ok(snapshot)
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        ".sculith-virtual-{}-{}.tmp",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir() -> Result<PathBuf, JournalError> {
        let dir = std::env::temp_dir().join(format!(
            "sculith-journal-test-{}-{}",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).map_err(JournalError::Storage)?;
        Ok(dir)
    }

    #[test]
    fn idle_preflight_does_not_treat_xyz_route_or_native_lease_as_idle() -> Result<(), JournalError>
    {
        let dir = unique_dir()?;
        let position = Position { x: 3, y: 8, z: 6 };
        let mut journal = VirtualJournal::open(dir.join("idle.json"), 23, 3)?;
        let idle = journal.register(1, position)?;
        let spatial = journal.register(2, position)?;
        let spatial = journal.route_spatial(2, spatial, Position { y: 9, ..position })?;
        let native = journal.register(3, position)?;
        let lease = journal.materialize(3, native)?;
        let state = journal.objects()?;
        assert_eq!(
            state.idle_update(1, idle).map_err(JournalError::Object)?,
            Some(Update {
                position,
                revision: idle,
                outcome: Outcome::Idle,
            })
        );
        assert_eq!(state.idle_update(2, spatial), Ok(None));
        assert_eq!(
            state.idle_update(3, lease.revision),
            Err(ObjectError::NotVirtual)
        );
        assert_eq!(
            state.idle_update(1, spatial),
            Err(ObjectError::StaleRevision)
        );
        let result = journal.step_batch(&[(1, idle), (2, spatial)], |_, _| {
            panic!("idle and direct XYZ updates must not sample terrain")
        })?;
        assert_eq!(result[0].1.outcome, Outcome::Idle);
        assert_eq!(result[1].1.outcome, Outcome::Arrived);
        assert_eq!(journal.pending()?.len(), 1);
        drop(journal);
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn idle_batches_keep_checkpoint_and_later_errors_roll_back_motion() -> Result<(), JournalError>
    {
        use crate::virtual_motion::SUBBLOCKS;
        let dir = unique_dir()?;
        let file = dir.join("idle.json");
        let position = Position { x: 3, y: 8, z: 6 };
        let mut journal = VirtualJournal::open(file.clone(), 71, 2)?;
        let idle = journal.register(1, position)?;
        let mover = journal.register(2, position)?;
        let before = fs::read(&file).map_err(JournalError::Storage)?;
        let profile = GroundProfile::new(SUBBLOCKS, SUBBLOCKS, 0, 0)
            .map_err(|_| JournalError::InvalidCheckpoint)?;
        let updates =
            journal.step_grounded_batch(&[(1, idle), (2, mover)], profile, |_, _| None)?;
        assert!(
            updates
                .iter()
                .all(|(_, update)| update.update.outcome == Outcome::Idle)
        );
        assert_eq!(fs::read(&file).map_err(JournalError::Storage)?, before);
        let mover = journal.route_spatial(2, mover, Position { y: 9, ..position })?;
        let before = fs::read(&file).map_err(JournalError::Storage)?;
        assert!(matches!(
            journal.step_batch(&[(1, idle), (2, mover), (1, mover)], |_, _| None),
            Err(JournalError::Object(ObjectError::StaleRevision)),
        ));
        assert_eq!(
            journal.objects()?.status(2).map(|status| status.position),
            Some(position)
        );
        assert!(journal.pending()?.is_empty());
        assert_eq!(fs::read(&file).map_err(JournalError::Storage)?, before);
        drop(journal);
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn restart_keeps_arrival_id_until_durable_ack() -> Result<(), JournalError> {
        let id = u128::MAX - 17;
        let namespace = u128::MAX - 42;
        let dir = unique_dir()?;
        let file = dir.join("checkpoint.json");
        let mut journal = VirtualJournal::open(file.clone(), namespace, 2)?;
        let rev = journal.register(id, Position { x: 0, y: 1, z: 0 })?;
        let rev = journal.route(id, rev, [1, 0])?;
        let rev = journal.set_data(id, rev, b"delivery".to_vec())?;
        let arrival = journal.step(id, rev, |_, _| Some(40))?;
        assert_eq!(arrival.outcome, Outcome::Arrived);
        let expected = ArrivalId {
            namespace,
            object: id,
            revision: arrival.revision,
        };
        drop(journal);

        let mut reopened = VirtualJournal::open(file.clone(), namespace, 2)?;
        assert_eq!(reopened.data(id)?, Some(b"delivery".as_slice()));
        assert!(matches!(
            VirtualJournal::open(file.clone(), namespace, 2),
            Err(JournalError::Storage(_))
        ));
        assert_eq!(
            reopened
                .pending()?
                .iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [expected]
        );
        assert_eq!(
            reopened.step(id, arrival.revision, |_, _| None)?.outcome,
            Outcome::Idle
        );
        assert!(reopened.acknowledge(expected)?);
        drop(reopened);
        assert!(
            VirtualJournal::open(file.clone(), namespace, 2)?
                .pending()?
                .is_empty()
        );
        assert!(matches!(
            VirtualJournal::open(file, 99, 2),
            Err(JournalError::InvalidCheckpoint)
        ));
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn grounded_momentum_and_arrival_share_the_durable_checkpoint() -> Result<(), JournalError> {
        use crate::virtual_motion::{GroundDelay, SUBBLOCKS};

        let dir = unique_dir()?;
        let file = dir.join("grounded.json");
        let mut journal = VirtualJournal::open(file.clone(), 76, 1)?;
        let origin = Position { x: 0, y: 1, z: 0 };
        let revision = journal.register(2, origin)?;
        let revision = journal.route(2, revision, [1, 0])?;
        assert!(
            !fs::read_to_string(&file)
                .map_err(JournalError::Storage)?
                .contains("ground_motion")
        );

        let profile = GroundProfile::new(SUBBLOCKS, SUBBLOCKS / 2, 0, 0)
            .map_err(|_| JournalError::InvalidCheckpoint)?;
        let first = journal.step_grounded_batch(&[(2, revision)], profile, |_, _| None)?;
        let [(_, first)] = first.as_slice() else {
            return Err(JournalError::InvalidCheckpoint);
        };
        assert_eq!(first.delay, Some(GroundDelay::Accelerating));
        assert_eq!(first.update.position, origin);
        assert!(journal.pending()?.is_empty());
        drop(journal);

        let mut journal = VirtualJournal::open(file, 76, 1)?;
        let second =
            journal.step_grounded_batch(&[(2, first.update.revision)], profile, |_, _| Some(1))?;
        let [(_, second)] = second.as_slice() else {
            return Err(JournalError::InvalidCheckpoint);
        };
        assert_eq!(second.update.outcome, Outcome::Arrived);
        assert_eq!(journal.pending()?.len(), 1);
        let event = journal
            .pending()?
            .first()
            .ok_or(JournalError::InvalidCheckpoint)?;
        assert_eq!(
            event.id,
            ArrivalId {
                namespace: 76,
                object: 2,
                revision: second.update.revision
            }
        );
        assert_eq!(event.position, Position { x: 1, y: 1, z: 0 });
        drop(journal);
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn interrupted_materialization_cannot_spawn_a_second_actor_after_restart()
    -> Result<(), JournalError> {
        let dir = unique_dir()?;
        let file = dir.join("checkpoint.json");
        let position = Position { x: 2, y: 5, z: -2 };
        let mut journal = VirtualJournal::open(file.clone(), 42, 1)?;
        let rev = journal.register(19, position)?;
        let lease = journal.materialize(19, rev)?;
        drop(journal);

        let mut reopened = VirtualJournal::open(file, 42, 1)?;
        assert!(matches!(
            reopened.materialize(19, lease.revision),
            Err(JournalError::Object(ObjectError::NotVirtual))
        ));
        // The host reconciles/removes any native actor before returning the lease.
        let revision = reopened.dematerialize(19, lease.revision, position)?;
        assert_eq!(reopened.materialize(19, revision)?.position, position);
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }

    #[test]
    fn failed_checkpoint_never_publishes_candidate_as_live() -> Result<(), JournalError> {
        let dir = unique_dir()?;
        let checkpoint = dir.join("checkpoint");
        let mut journal = VirtualJournal::open(checkpoint.clone(), 42, 2)?;
        fs::create_dir(checkpoint).map_err(JournalError::Storage)?;
        assert!(matches!(
            journal.register(11, Position { x: 1, y: 1, z: 1 }),
            Err(JournalError::Storage(_))
        ));
        assert!(matches!(
            journal.acknowledge(ArrivalId {
                namespace: 42,
                object: 11,
                revision: 1
            }),
            Err(JournalError::UncertainCommit)
        ));
        assert!(matches!(
            journal.pending(),
            Err(JournalError::UncertainCommit)
        ));
        fs::remove_dir_all(dir).map_err(JournalError::Storage)?;
        Ok(())
    }
}

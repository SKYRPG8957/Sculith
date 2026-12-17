use super::{ChunkLevel, ChunkLoading, ChunkPos, HashMapType};
use crate::chunk_system::chunk_state::StagedChunkEnum;
use crate::level::Level;
use std::collections::hash_map::Entry;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

// Small tables fit in cache and are cheaper to copy than to journal.
// Use the preceding publication for the entire interval, even when the
// table crosses this boundary before it is published.
const PATCH_THRESHOLD: usize = 1024;

type Stages = HashMapType<ChunkPos, (StagedChunkEnum, StagedChunkEnum)>;
pub type LevelChange = (Stages, ChunkLevel);
pub(super) type ScheduleChange = (Stages, Distances);

pub(super) enum Distances {
    Replace(ChunkLevel),
    Patch(ChunkLevel),
}

fn apply(levels: &mut ChunkLevel, pos: ChunkPos, level: i8) {
    if level == ChunkLoading::MAX_LEVEL {
        levels.remove(&pos);
    } else {
        levels.insert(pos, level);
    }
}

impl Distances {
    pub(super) fn apply(self, levels: &mut ChunkLevel) {
        match self {
            Self::Replace(all) => *levels = all,
            Self::Patch(delta) => {
                for (pos, level) in delta {
                    apply(levels, pos, level);
                }
            }
        }
    }
}

struct Pending {
    stages: Option<Stages>,
    priority: Option<Vec<ChunkPos>>,
    latest: ChunkLevel,
    changed: ChunkLevel,
    replace: bool,
    version: u64,
}

impl Pending {
    fn merge_stages(&mut self, changes: Stages) {
        let Some(queued) = &mut self.stages else {
            self.stages = Some(changes);
            return;
        };
        for (pos, change) in changes {
            match queued.entry(pos) {
                Entry::Occupied(mut entry) => {
                    let previous = entry.get_mut();
                    debug_assert_eq!(previous.1, change.0);
                    if previous.0 == change.1 {
                        entry.remove();
                    } else {
                        previous.1 = change.1;
                    }
                }
                Entry::Vacant(entry) => {
                    debug_assert_ne!(change.0, change.1);
                    entry.insert(change);
                }
            }
        }
    }

    fn full(&mut self) -> ChunkLevel {
        if self.latest.len() < PATCH_THRESHOLD {
            std::mem::take(&mut self.latest)
        } else {
            self.latest.clone()
        }
    }

    fn snapshot(&mut self) -> (Option<LevelChange>, Option<Vec<ChunkPos>>) {
        let change = self.stages.take().map(|stages| {
            self.changed.clear();
            // The scheduler might not have applied a snapshot consumed separately.
            self.replace = true;
            (stages, self.full())
        });
        (change, self.priority.take())
    }

    fn changes(&mut self) -> (Option<ScheduleChange>, Option<Vec<ChunkPos>>) {
        let change = self.stages.take().map(|stages| {
            let update = if std::mem::take(&mut self.replace) {
                Distances::Replace(self.full())
            } else {
                Distances::Patch(std::mem::take(&mut self.changed))
            };
            (stages, update)
        });
        (change, self.priority.take())
    }
}

pub struct LevelChannel {
    value: Mutex<Pending>,
    pub notify: Condvar,
}

impl Default for LevelChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl LevelChannel {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            value: Mutex::new(Pending {
                stages: None,
                priority: None,
                latest: ChunkLevel::with_hasher(rustc_hash::FxBuildHasher),
                changed: ChunkLevel::with_hasher(rustc_hash::FxBuildHasher),
                replace: false,
                version: 0,
            }),
            notify: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn has_levels(&self) -> bool {
        self.lock().stages.is_some()
    }

    pub fn set_both(&self, new_value: LevelChange, pos: Vec<ChunkPos>) {
        self.replace(new_value, Some(pos));
    }

    pub fn set_level(&self, new_value: LevelChange) {
        self.replace(new_value, None);
    }

    fn replace(&self, (stages, levels): LevelChange, priority: Option<Vec<ChunkPos>>) {
        let mut pending = self.lock();
        pending.merge_stages(stages);
        pending.changed.clear();
        pending.latest = levels;
        pending.version = pending.version.wrapping_add(1);
        pending.replace = true;
        if priority.is_some() {
            pending.priority = priority;
        }
        self.notify.notify_one();
    }

    pub(super) fn publish(
        &self,
        stages: Stages,
        levels: &ChunkLevel,
        updates: Option<(u64, ChunkLevel)>,
        priority: Option<Vec<ChunkPos>>,
    ) -> Option<(u64, ChunkLevel)> {
        let mut pending = self.lock();
        pending.merge_stages(stages);

        // Manual readers still receive a complete snapshot. Scheduler readers
        // normally take just the newest rank per position since the last drain.
        // An independent full publication invalidates a previous loader's base.
        if let Some((base, changed)) = updates
            && base == pending.version
            && !pending.latest.is_empty()
        {
            for (&pos, &level) in &changed {
                apply(&mut pending.latest, pos, level);
            }
            if !pending.replace {
                // A stalled worker may span many disjoint views. A complete
                // snapshot bounds the journal even if every old chunk left.
                if pending.changed.len().saturating_add(changed.len()) >= levels.len() {
                    pending.changed.clear();
                    pending.replace = true;
                } else if pending.changed.is_empty() {
                    pending.changed = changed;
                } else {
                    pending.changed.extend(changed);
                }
            }
        } else {
            pending.changed.clear();
            pending.latest.clone_from(levels);
            pending.replace = true;
        }
        if priority.is_some() {
            pending.priority = priority;
        }
        pending.version = pending.version.wrapping_add(1);
        self.notify.notify_one();
        (levels.len() >= PATCH_THRESHOLD).then(|| (pending.version, ChunkLevel::default()))
    }

    pub fn set_priority(&self, pos: Vec<ChunkPos>) {
        self.lock().priority = Some(pos);
        self.notify.notify_one();
    }

    fn wait(&self, level: &Level) -> MutexGuard<'_, Pending> {
        let mut lock = self.lock();
        while lock.stages.is_none()
            && lock.priority.is_none()
            && !level.should_unload.load(SeqCst)
            && !level.should_save.load(SeqCst)
            && !level.shut_down_chunk_system.load(SeqCst)
        {
            let (new_lock, timeout_res) = self
                .notify
                .wait_timeout(lock, std::time::Duration::from_secs(1))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock = new_lock;
            if timeout_res.timed_out() {
                break;
            }
        }
        lock
    }

    pub fn get(&self) -> (Option<LevelChange>, Option<Vec<ChunkPos>>) {
        self.lock().snapshot()
    }

    pub fn wait_and_get(&self, level: &Arc<Level>) -> (Option<LevelChange>, Option<Vec<ChunkPos>>) {
        self.wait(level).snapshot()
    }

    pub(super) fn changes(&self) -> (Option<ScheduleChange>, Option<Vec<ChunkPos>>) {
        self.lock().changes()
    }

    pub(super) fn wait_for_changes(
        &self,
        level: &Level,
    ) -> (Option<ScheduleChange>, Option<Vec<ChunkPos>>) {
        self.wait(level).changes()
    }

    pub fn notify(&self) {
        drop(self.lock());
        self.notify.notify_one();
    }
}

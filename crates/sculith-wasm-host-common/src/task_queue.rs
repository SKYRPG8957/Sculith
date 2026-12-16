use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    future::Future,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

pub type TaskId = u32;

const MAX_TASKS_PER_PLUGIN: usize = 1024;
const MAX_PENDING_TASKS: usize = 16384;
const MAX_DUE_PER_TICK: usize = 512;

/// Accepted dispatch. Holding a repeating dispatch prevents subsequent ticks
/// from accumulating further copies while its guest invocation is pending.
pub struct ScheduledTask<P> {
    pub plugin: Arc<P>,
    pub handler_id: u32,
    _lease: Option<DispatchLease>,
}

struct DispatchLease(Arc<AtomicBool>);

impl Drop for DispatchLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ScheduleError {
    Disabled,
    Capacity,
    IdsExhausted,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "plugin scheduler is disabled",
            Self::Capacity => "plugin scheduler pending-task limit reached",
            Self::IdsExhausted => "plugin scheduler task identifiers exhausted",
        })
    }
}

impl std::error::Error for ScheduleError {}

struct QueuedTask<P> {
    plugin: Arc<P>,
    handler_id: u32,
    // The atomic is shared by the future entry and the accepted dispatch.
    repeating: Option<(u64, Arc<AtomicBool>)>,
}

struct QueueState<P> {
    by_time: BTreeMap<(u64, TaskId), QueuedTask<P>>,
    deadlines: HashMap<TaskId, u64>,
    by_owner: HashMap<usize, BTreeSet<(u64, TaskId)>>,
    disabled: Vec<Weak<P>>,
    next_id: u64,
}

impl<P> QueueState<P> {
    fn owner(plugin: &Arc<P>) -> usize {
        Arc::as_ptr(plugin).addr()
    }

    fn prune_disabled(&mut self) {
        self.disabled.retain(|entry| entry.strong_count() > 0);
    }

    fn is_disabled(&self, plugin: &Arc<P>) -> bool {
        let owner = Arc::downgrade(plugin);
        self.disabled
            .iter()
            .any(|entry| Weak::ptr_eq(entry, &owner))
    }

    fn insert(&mut self, tick: u64, id: TaskId, task: QueuedTask<P>) {
        self.by_owner
            .entry(Self::owner(&task.plugin))
            .or_default()
            .insert((tick, id));
        self.deadlines.insert(id, tick);
        self.by_time.insert((tick, id), task);
    }

    fn remove(&mut self, tick: u64, id: TaskId) -> Option<QueuedTask<P>> {
        let task = self.by_time.remove(&(tick, id))?;
        self.deadlines.remove(&id);
        let key = Self::owner(&task.plugin);
        if let Some(tasks) = self.by_owner.get_mut(&key) {
            tasks.remove(&(tick, id));
            if tasks.is_empty() {
                self.by_owner.remove(&key);
            }
        }
        Some(task)
    }
}

/// Task lifecycle and ownership are mutated under one synchronous lock; the
/// scheduler never holds that lock while executing or awaiting guest code.
///
/// At most 1,024 pending entries per plugin and 16,384 across the server are
/// accepted. The tick thread processes at most 512 due entries per call.
pub struct TaskQueue<P>(Mutex<QueueState<P>>);

impl<P> Default for TaskQueue<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P> TaskQueue<P> {
    #[must_use]
    pub fn new() -> Self {
        Self(Mutex::new(QueueState {
            by_time: BTreeMap::new(),
            deadlines: HashMap::new(),
            by_owner: HashMap::new(),
            disabled: Vec::new(),
            next_id: 0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, QueueState<P>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds a one-shot task.
    ///
    /// # Errors
    /// The owner has stopped, or the scheduler has reached a resource limit.
    pub fn schedule_delayed_task(
        &self,
        plugin: Arc<P>,
        handler_id: u32,
        delay: u64,
        current_tick: u64,
    ) -> Result<TaskId, ScheduleError> {
        self.schedule(plugin, handler_id, delay, current_tick, None)
    }

    /// Adds a repeating task. A requested period of zero means one tick.
    ///
    /// # Errors
    /// The owner has stopped, or the scheduler has reached a resource limit.
    pub fn schedule_repeating_task(
        &self,
        plugin: Arc<P>,
        handler_id: u32,
        delay: u64,
        period: u64,
        current_tick: u64,
    ) -> Result<TaskId, ScheduleError> {
        self.schedule(plugin, handler_id, delay, current_tick, Some(period.max(1)))
    }

    fn schedule(
        &self,
        plugin: Arc<P>,
        handler_id: u32,
        delay: u64,
        current_tick: u64,
        period: Option<u64>,
    ) -> Result<TaskId, ScheduleError> {
        let mut state = self.lock();
        state.prune_disabled();
        if state.is_disabled(&plugin) {
            return Err(ScheduleError::Disabled);
        }
        if state.by_time.len() >= MAX_PENDING_TASKS
            || state
                .by_owner
                .get(&QueueState::owner(&plugin))
                .map_or(0, BTreeSet::len)
                >= MAX_TASKS_PER_PLUGIN
        {
            return Err(ScheduleError::Capacity);
        }
        let id = u32::try_from(state.next_id).map_err(|_| ScheduleError::IdsExhausted)?;
        state.next_id += 1;
        state.insert(
            current_tick.saturating_add(delay),
            id,
            QueuedTask {
                plugin,
                handler_id,
                repeating: period.map(|period| (period, Arc::new(AtomicBool::new(false)))),
            },
        );
        drop(state);
        Ok(id)
    }

    /// Removes future executions of precisely this owner's task. A dispatched
    /// callback may still complete. Unknown or expired IDs create no state.
    pub fn cancel_task(&self, plugin: &Arc<P>, id: TaskId) -> bool {
        let mut state = self.lock();
        let Some(tick) = state.deadlines.get(&id).copied() else {
            return false;
        };
        if state
            .by_time
            .get(&(tick, id))
            .is_some_and(|task| Arc::ptr_eq(&task.plugin, plugin))
        {
            state.remove(tick, id);
            drop(state);
            return true;
        }
        false
    }

    /// Rejects new scheduling, and releases all pending tasks for this instance.
    pub fn disable_plugin(&self, plugin: &Arc<P>) {
        let mut state = self.lock();
        state.prune_disabled();
        if !state.is_disabled(plugin) {
            state.disabled.push(Arc::downgrade(plugin));
        }
        // Detach this instance's index under the lock. Shutdown work is
        // proportional to its own queue, not the entire server backlog.
        if let Some(tasks) = state.by_owner.remove(&QueueState::owner(plugin)) {
            for (tick, id) in tasks {
                state.remove(tick, id);
            }
        }
    }

    /// Observes a terminal lifecycle without retaining either the plugin or its queue.
    pub async fn clear_after_shutdown(
        queue: Weak<Self>,
        plugin: Weak<P>,
        terminal: impl Future<Output = ()> + Send,
    ) where
        P: Send + Sync,
    {
        terminal.await;
        if let (Some(queue), Some(plugin)) = (queue.upgrade(), plugin.upgrade()) {
            queue.disable_plugin(&plugin);
        }
    }

    /// Accepts due callbacks and places their repeat entries back in the queue
    /// atomically, so cancel and stop always see every pending occurrence.
    pub fn take_due_tasks(&self, current_tick: u64) -> Vec<ScheduledTask<P>> {
        let mut state = self.lock();
        let mut due = Vec::new();
        for _ in 0..MAX_DUE_PER_TICK {
            let Some((&(tick, id), _)) = state.by_time.first_key_value() else {
                break;
            };
            if tick > current_tick {
                break;
            }
            let Some(task) = state.remove(tick, id) else {
                break;
            };
            if let Some((period, running)) = &task.repeating {
                if !running.swap(true, Ordering::AcqRel) {
                    due.push(ScheduledTask {
                        plugin: Arc::clone(&task.plugin),
                        handler_id: task.handler_id,
                        _lease: Some(DispatchLease(Arc::clone(running))),
                    });
                }
                if let Some(tick) = current_tick.checked_add(*period) {
                    state.insert(tick, id, task);
                }
            } else {
                due.push(ScheduledTask {
                    plugin: task.plugin,
                    handler_id: task.handler_id,
                    _lease: None,
                });
            }
        }
        drop(state);
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_far_future_work_releases_the_plugin_reference_immediately()
    -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let plugin = Arc::new("map plugin");
        let id = queue.schedule_delayed_task(Arc::clone(&plugin), 4, 10_000, 1)?;
        assert_eq!(Arc::strong_count(&plugin), 2);
        assert!(queue.cancel_task(&plugin, id));
        assert_eq!(Arc::strong_count(&plugin), 1);
        assert!(!queue.cancel_task(&plugin, id));
        assert!(queue.take_due_tasks(u64::MAX).is_empty());
        Ok(())
    }

    #[test]
    fn repeating_dispatch_remains_cancellable_after_handoff() -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let plugin = Arc::new("map plugin");
        let id = queue.schedule_repeating_task(Arc::clone(&plugin), 1, 0, 0, 4)?;
        assert_eq!(queue.take_due_tasks(4).len(), 1);
        assert!(queue.take_due_tasks(4).is_empty());
        assert!(queue.cancel_task(&plugin, id));
        assert!(queue.take_due_tasks(5).is_empty());
        Ok(())
    }

    #[test]
    fn successful_completion_and_unload_do_not_leave_pending_cancellations()
    -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let first = Arc::new("old plugin instance");
        let replacement = Arc::new("replacement plugin instance");
        let id = queue.schedule_delayed_task(Arc::clone(&first), 1, 0, 1)?;
        assert_eq!(queue.take_due_tasks(1).len(), 1);
        assert!(!queue.cancel_task(&first, id));
        queue.schedule_repeating_task(Arc::clone(&first), 2, 100, 10, 1)?;
        queue.disable_plugin(&first);
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(
            queue.schedule_delayed_task(Arc::clone(&first), 2, 0, 1),
            Err(ScheduleError::Disabled)
        );
        queue.schedule_delayed_task(Arc::clone(&replacement), 3, 0, 1)?;
        assert_eq!(queue.take_due_tasks(1)[0].handler_id, 3);
        Ok(())
    }

    #[test]
    fn repeating_work_never_overlaps_while_the_previous_dispatch_is_held()
    -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let plugin = Arc::new("routine map refresh");
        queue.schedule_repeating_task(plugin, 1, 0, 2, 4)?;
        let running = queue.take_due_tasks(4);
        assert_eq!(running.len(), 1);
        assert!(queue.take_due_tasks(6).is_empty());
        assert!(queue.take_due_tasks(8).is_empty());
        drop(running);
        assert_eq!(queue.take_due_tasks(10).len(), 1);
        Ok(())
    }

    #[test]
    fn capacity_batch_and_owner_limits_leave_room_after_terminal_cleanup()
    -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let first = Arc::new("first");
        let second = Arc::new("second");
        let first_id = queue.schedule_delayed_task(Arc::clone(&first), 99, 0, 1)?;
        for _ in 1..MAX_TASKS_PER_PLUGIN {
            queue.schedule_delayed_task(Arc::clone(&first), 1, 0, 1)?;
        }
        assert!(!queue.cancel_task(&second, first_id));
        assert_eq!(
            queue.schedule_delayed_task(Arc::clone(&first), 1, 0, 1),
            Err(ScheduleError::Capacity)
        );
        queue.schedule_delayed_task(Arc::clone(&second), 2, 0, 1)?;
        let due = queue.take_due_tasks(1);
        assert_eq!(due.len(), MAX_DUE_PER_TICK);
        assert_eq!(due[0].handler_id, 99);
        drop(due);
        queue.disable_plugin(&first);
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(queue.take_due_tasks(1)[0].handler_id, 2);
        Ok(())
    }

    #[test]
    fn owner_index_tracks_cancel_repeat_and_unload_under_mixed_load() -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let plugins: Vec<_> = (0..16).map(Arc::new).collect();
        for owner in &plugins {
            for handler in 0..32 {
                queue.schedule_delayed_task(Arc::clone(owner), handler, 100, 1)?;
            }
        }
        let first = &plugins[0];
        let repeating = queue.schedule_repeating_task(Arc::clone(first), 100, 0, 2, 1)?;
        assert_eq!(queue.take_due_tasks(1).len(), 1);
        assert!(queue.lock().by_owner[&QueueState::owner(first)].contains(&(3, repeating)));
        assert!(queue.cancel_task(first, repeating));
        assert_eq!(queue.lock().by_owner[&QueueState::owner(first)].len(), 32);
        queue.disable_plugin(first);
        assert!(
            !queue
                .lock()
                .by_owner
                .contains_key(&QueueState::owner(first))
        );
        assert_eq!(queue.lock().deadlines.len(), 15 * 32);
        let due = queue.take_due_tasks(101);
        assert_eq!(due.len(), 15 * 32);
        for (i, task) in due.iter().enumerate() {
            assert!(Arc::ptr_eq(&task.plugin, &plugins[1 + i / 32]));
            assert_eq!(task.handler_id, (i % 32) as u32);
        }
        assert!(queue.lock().by_owner.is_empty());
        Ok(())
    }

    #[test]
    fn terminal_observer_releases_queued_work_without_retaining_owner() -> Result<(), ScheduleError>
    {
        let queue = Arc::new(TaskQueue::new());
        let owner = Arc::new("old world");
        queue.schedule_repeating_task(Arc::clone(&owner), 1, 600, 5, 0)?;
        let mut worker = std::pin::pin!(TaskQueue::clear_after_shutdown(
            Arc::downgrade(&queue),
            Arc::downgrade(&owner),
            std::future::ready(()),
        ));
        assert_eq!(Arc::strong_count(&owner), 2);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(worker.as_mut().poll(&mut cx).is_ready());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(
            queue.schedule_delayed_task(owner, 2, 0, 1),
            Err(ScheduleError::Disabled)
        );
        Ok(())
    }

    #[test]
    fn id_exhaustion_never_aliases_an_older_identifier() -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        queue.lock().next_id = u64::from(u32::MAX);
        let plugin = Arc::new("test plugin");
        assert_eq!(
            queue.schedule_delayed_task(Arc::clone(&plugin), 1, 0, 1)?,
            u32::MAX
        );
        assert_eq!(
            queue.schedule_delayed_task(plugin, 1, 0, 1),
            Err(ScheduleError::IdsExhausted)
        );
        Ok(())
    }

    #[test]
    fn far_future_clock_saturates_and_repeat_ends_when_clock_is_exhausted()
    -> Result<(), ScheduleError> {
        let queue = TaskQueue::new();
        let plugin = Arc::new("map plugin");
        queue.schedule_repeating_task(plugin, 1, 20, 20, u64::MAX - 1)?;
        assert!(queue.take_due_tasks(u64::MAX - 1).is_empty());
        assert_eq!(queue.take_due_tasks(u64::MAX).len(), 1);
        assert!(queue.take_due_tasks(u64::MAX).is_empty());
        Ok(())
    }
}

use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use rustc_hash::FxHashSet;
use sculith_util::math::position::BlockPos;

use crate::tick::{MAX_TICK_DELAY, OrderedTick, ScheduledTick};

pub struct ChunkTickScheduler<T> {
    inner: Mutex<Option<Box<ChunkTickSchedulerInner<T>>>>,
    offset: AtomicUsize,
}

struct ChunkTickSchedulerInner<T> {
    tick_queue: [Vec<OrderedTick<T>>; MAX_TICK_DELAY],
    ready: Vec<OrderedTick<T>>,
    queued_ticks: FxHashSet<(BlockPos, T)>,
}

impl<T> Default for ChunkTickSchedulerInner<T> {
    fn default() -> Self {
        Self {
            tick_queue: std::array::from_fn(|_| Vec::new()),
            ready: Vec::new(),
            queued_ticks: FxHashSet::default(),
        }
    }
}

impl<'a, T: std::hash::Hash + Eq> ChunkTickScheduler<&'a T> {
    pub fn step_tick(&self) -> Vec<OrderedTick<&'a T>> {
        self.step_tick_at(None)
    }

    /// Advances one simulation tick at the owning region's local time.
    pub fn step_tick_at(&self, region_tick: Option<u64>) -> Vec<OrderedTick<&'a T>> {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.advance_locked(&mut inner_guard, region_tick);
        Self::take_ready_locked(&mut inner_guard)
    }

    /// Advances the timer ring and returns the first ready value, if any.
    pub fn advance(&self) -> Option<&'a T> {
        self.advance_for_batch(0)
    }

    /// Uses callback priority for a ready batch small enough to run regionally.
    pub fn advance_for_batch(&self, limit: usize) -> Option<&'a T> {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.advance_locked(&mut inner_guard, None);
        let ready = &inner_guard.as_ref()?.ready;
        let next = if ready.len() <= limit {
            ready.iter().min()
        } else {
            ready.first()
        };
        next.map(|tick| tick.value)
    }

    pub(crate) fn apply_ready_batch<R>(
        &self,
        limit: usize,
        apply: impl FnOnce(&[OrderedTick<&'a T>]) -> Option<R>,
    ) -> Option<R> {
        self.apply_and_schedule_ready_batch(limit, |ready| Some((apply(ready)?, Vec::new())))
    }

    /// Applies and consumes the completed prefix of a bounded ready batch.
    pub(crate) fn apply_ready_prefix<R>(
        &self,
        limit: usize,
        apply: impl FnOnce(&[OrderedTick<&'a T>]) -> Option<(usize, R)>,
    ) -> Option<R> {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ready = Self::ordered_ready(&mut inner_guard, limit)?;
        let (completed, result) = apply(ready)?;
        let inner = inner_guard.as_mut()?;
        for tick in inner.ready.drain(..completed) {
            inner.queued_ticks.remove(&(tick.position, tick.value));
        }
        if inner.queued_ticks.is_empty() {
            *inner_guard = None;
        }
        Some(result)
    }

    pub(crate) fn apply_and_schedule_ready_batch<R>(
        &self,
        limit: usize,
        apply: impl FnOnce(&[OrderedTick<&'a T>]) -> Option<(R, Vec<(ScheduledTick<&'a T>, u64)>)>,
    ) -> Option<R> {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ready = Self::ordered_ready(&mut inner_guard, limit)?;
        let (result, scheduled) = apply(ready)?;
        Self::take_ready_locked(&mut inner_guard);
        let offset = self.offset.load(Ordering::Relaxed);
        for (tick, order) in scheduled {
            Self::schedule_locked(&mut inner_guard, &tick, order, offset);
        }
        Some(result)
    }

    fn ordered_ready<'queue>(
        inner: &'queue mut Option<Box<ChunkTickSchedulerInner<&'a T>>>,
        limit: usize,
    ) -> Option<&'queue [OrderedTick<&'a T>]> {
        let ready = &mut inner.as_mut()?.ready;
        if ready.is_empty() || ready.len() > limit {
            return None;
        }
        ready.sort();
        Some(ready)
    }

    /// Takes ready work at the simulation boundary that will execute it.
    pub fn take_ready(&self) -> Vec<OrderedTick<&'a T>> {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::take_ready_locked(&mut inner_guard)
    }

    fn advance_locked(
        &self,
        inner: &mut Option<Box<ChunkTickSchedulerInner<&'a T>>>,
        region_tick: Option<u64>,
    ) {
        let previous_offset = self.offset.load(Ordering::Relaxed);
        let current_offset = region_tick.map_or(previous_offset, |tick| {
            (tick % MAX_TICK_DELAY as u64) as usize
        });
        let next_offset = (current_offset + 1) % MAX_TICK_DELAY;
        self.offset.store(next_offset, Ordering::Relaxed);
        let Some(inner) = inner else {
            return;
        };

        // Rebase queued delays when a chunk inherits a different region clock.
        let shift = (current_offset + MAX_TICK_DELAY - previous_offset) % MAX_TICK_DELAY;
        if shift != 0 {
            inner.tick_queue.rotate_right(shift);
        }
        let due = &mut inner.tick_queue[current_offset];
        if inner.ready.is_empty() {
            std::mem::swap(&mut inner.ready, due);
        } else {
            inner.ready.append(due);
        }
    }

    fn take_ready_locked(
        scheduler: &mut Option<Box<ChunkTickSchedulerInner<&'a T>>>,
    ) -> Vec<OrderedTick<&'a T>> {
        let Some(inner) = scheduler else {
            return Vec::new();
        };
        let due = std::mem::take(&mut inner.ready);
        for tick in &due {
            inner.queued_ticks.remove(&(tick.position, tick.value));
        }
        if inner.queued_ticks.is_empty() {
            *scheduler = None;
        }
        due
    }

    pub fn schedule_tick(&self, tick: &ScheduledTick<&'a T>, sub_tick_order: u64) {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let offset = self.offset.load(Ordering::Relaxed);
        Self::schedule_locked(&mut inner_guard, tick, sub_tick_order, offset);
    }

    pub(crate) fn schedule_tick_if_no_equivalent(
        &self,
        tick: &ScheduledTick<&'a T>,
        equivalent: &'a T,
        sub_tick_order: u64,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner
            .as_ref()
            .is_some_and(|inner| inner.queued_ticks.contains(&(tick.position, equivalent)))
        {
            return;
        }
        let offset = self.offset.load(Ordering::Relaxed);
        Self::schedule_locked(&mut inner, tick, sub_tick_order, offset);
    }

    /// Queues a callback for the next ready drain without advancing the timer ring.
    pub(crate) fn schedule_ready_tick(&self, tick: OrderedTick<&'a T>) {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inner = inner_guard.get_or_insert_with(Box::default);
        if inner.queued_ticks.insert((tick.position, tick.value)) {
            inner.ready.push(tick);
        }
    }

    /// Promotes the saved zero-delay token, keeps a ready token, or inserts a new one.
    pub(crate) fn ensure_ready_tick(&self, tick: OrderedTick<&'a T>) {
        self.ensure_ready_tick_inner(tick, false);
    }

    /// Supersedes the ring delay when an edited block begins using a world countdown.
    pub(crate) fn ensure_ready_tick_replacing_delay(&self, tick: OrderedTick<&'a T>) {
        self.ensure_ready_tick_inner(tick, true);
    }

    fn ensure_ready_tick_inner(&self, tick: OrderedTick<&'a T>, replace_delay: bool) {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inner = inner_guard.get_or_insert_with(Box::default);
        if inner.queued_ticks.insert((tick.position, tick.value)) {
            inner.ready.push(tick);
            return;
        }

        let matches = |queued: &OrderedTick<&T>| {
            queued.position == tick.position && queued.value == tick.value
        };
        let queues = if replace_delay {
            if inner.ready.iter().any(matches) {
                return;
            }
            inner.tick_queue.as_mut_slice()
        } else {
            // Persistence restores ready work at delay zero in the current slot.
            let offset = self.offset.load(Ordering::Relaxed);
            &mut inner.tick_queue[offset..=offset]
        };
        for queue in queues {
            if let Some(index) = queue.iter().position(matches) {
                inner.ready.push(queue.remove(index));
                break;
            }
        }
    }

    pub(crate) fn try_schedule_new_with(
        &self,
        tick: &ScheduledTick<&'a T>,
        order: u64,
        commit: impl FnOnce() -> Option<()>,
    ) -> Option<()> {
        let mut inner = self.inner.try_lock().ok()?;
        if inner
            .as_ref()
            .is_some_and(|inner| inner.queued_ticks.contains(&(tick.position, tick.value)))
        {
            return None;
        }
        commit()?;
        let offset = self.offset.load(Ordering::Relaxed);
        Self::schedule_locked(&mut inner, tick, order, offset);
        Some(())
    }

    fn schedule_locked(
        inner: &mut Option<Box<ChunkTickSchedulerInner<&'a T>>>,
        tick: &ScheduledTick<&'a T>,
        sub_tick_order: u64,
        offset: usize,
    ) {
        let inner = inner.get_or_insert_with(Box::default);
        if inner.queued_ticks.insert((tick.position, tick.value)) {
            let index = (offset + tick.delay as usize) % MAX_TICK_DELAY;

            inner.tick_queue[index].push(OrderedTick {
                priority: tick.priority,
                sub_tick_order,
                position: tick.position,
                value: tick.value,
            });
        }
    }

    pub fn is_scheduled(&self, pos: BlockPos, value: &T) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|inner| inner.queued_ticks.contains(&(pos, value)))
    }

    pub fn clear_area(&self, min: &BlockPos, max: &BlockPos) {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_mut() else {
            return;
        };

        let contains = |position: &BlockPos| {
            position.0.x >= min.0.x
                && position.0.x < max.0.x
                && position.0.y >= min.0.y
                && position.0.y < max.0.y
                && position.0.z >= min.0.z
                && position.0.z < max.0.z
        };

        for queue in &mut inner.tick_queue {
            queue.retain(|tick| !contains(&tick.position));
        }
        inner.ready.retain(|tick| !contains(&tick.position));
        inner
            .queued_ticks
            .retain(|(position, _)| !contains(position));
        let became_empty = inner.queued_ticks.is_empty();

        if became_empty {
            *inner_guard = None;
        }
    }

    pub fn has_ticks(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|inner| !inner.queued_ticks.is_empty())
    }

    #[must_use]
    pub fn to_vec(&self) -> Vec<ScheduledTick<&'a T>> {
        let inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let offset = self.offset.load(Ordering::Relaxed);
        let Some(inner) = inner_guard.as_ref() else {
            return Vec::new();
        };

        let mut res: Vec<_> = inner
            .ready
            .iter()
            .map(|tick| ScheduledTick {
                delay: 0,
                priority: tick.priority,
                position: tick.position,
                value: tick.value,
            })
            .collect();

        for i in 0..MAX_TICK_DELAY {
            let index = (offset + i) % MAX_TICK_DELAY;
            res.extend(inner.tick_queue[index].iter().map(|x| ScheduledTick {
                delay: i as u8,
                priority: x.priority,
                position: x.position,
                value: x.value,
            }));
        }
        res
    }
}

impl<'a, T: std::hash::Hash + Eq + 'static> FromIterator<ScheduledTick<&'a T>>
    for ChunkTickScheduler<&'a T>
{
    fn from_iter<I: IntoIterator<Item = ScheduledTick<&'a T>>>(iter: I) -> Self {
        let scheduler = Self::default();
        let iter = iter.into_iter();

        let (lower, _) = iter.size_hint();
        if lower > 0 {
            let mut inner_guard = scheduler
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let inner = inner_guard.get_or_insert_with(Box::default);
            inner.queued_ticks.reserve(lower);
        }

        for tick in iter {
            scheduler.schedule_tick(&tick, 0);
        }
        scheduler
    }
}

impl<T> Default for ChunkTickScheduler<T> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
            offset: AtomicUsize::new(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tick::TickPriority;
    use sculith_data::Block;

    #[test]
    fn edited_command_block_replaces_only_its_matching_ring_delay() {
        let position = BlockPos::new(12, 64, -3);
        let neighbour = BlockPos::new(13, 64, -3);
        let scheduler = ChunkTickScheduler::default();
        for (position, value, order) in [
            (position, &Block::COMMAND_BLOCK, 2),
            (neighbour, &Block::COMMAND_BLOCK, 3),
            (position, &Block::CHAIN_COMMAND_BLOCK, 4),
        ] {
            scheduler.schedule_tick(
                &ScheduledTick {
                    delay: 1,
                    priority: TickPriority::High,
                    position,
                    value,
                },
                order,
            );
        }
        for _ in 0..2 {
            scheduler.ensure_ready_tick_replacing_delay(OrderedTick::new(
                position,
                &Block::COMMAND_BLOCK,
            ));
        }
        let ready = scheduler.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].position, position);
        assert_eq!(ready[0].priority, TickPriority::High);
        assert_eq!(ready[0].sub_tick_order, 2);
        assert!(scheduler.step_tick().is_empty());
        let later = scheduler.step_tick();
        assert_eq!(later.len(), 2);
        assert_eq!(later[0].position, neighbour);
        assert_eq!(later[1].value, &Block::CHAIN_COMMAND_BLOCK);
    }

    #[test]
    fn command_block_modes_have_distinct_ready_tokens() {
        let position = BlockPos::new(12, 64, -3);
        let scheduler = ChunkTickScheduler::default();
        let commands = [
            (&Block::COMMAND_BLOCK, TickPriority::High, 8),
            (&Block::REPEATING_COMMAND_BLOCK, TickPriority::Normal, 7),
            (&Block::CHAIN_COMMAND_BLOCK, TickPriority::Normal, 9),
        ];
        for (value, priority, order) in commands {
            scheduler.schedule_tick(
                &ScheduledTick {
                    delay: 0,
                    priority,
                    position,
                    value,
                },
                order,
            );
        }
        scheduler.schedule_tick(
            &ScheduledTick {
                delay: 0,
                priority: TickPriority::Normal,
                position,
                value: &Block::STONE,
            },
            6,
        );

        for (block, ..) in commands.into_iter().rev() {
            scheduler.ensure_ready_tick(OrderedTick::new(position, block));
        }
        let mut restored = scheduler.take_ready();
        restored.sort_unstable();
        assert_eq!(
            restored
                .iter()
                .map(|tick| (tick.value, tick.priority, tick.sub_tick_order))
                .collect::<Vec<_>>(),
            commands
        );

        for (block, ..) in commands {
            scheduler.schedule_ready_tick(OrderedTick::new(position, block));
            scheduler.schedule_ready_tick(OrderedTick::new(position, block));
        }
        assert_eq!(
            scheduler
                .take_ready()
                .iter()
                .map(|tick| tick.value)
                .collect::<Vec<_>>(),
            [
                &Block::COMMAND_BLOCK,
                &Block::REPEATING_COMMAND_BLOCK,
                &Block::CHAIN_COMMAND_BLOCK
            ]
        );
        assert!(scheduler.take_ready().is_empty());
        let unrelated = scheduler.step_tick();
        assert_eq!(unrelated.len(), 1);
        assert_eq!(unrelated[0].value, &Block::STONE);
    }

    #[test]
    fn ready_token_restores_without_advancing_unrelated_work() {
        let position = BlockPos::new(12, 64, -3);
        let neighbour = BlockPos::new(13, 64, -3);
        let scheduler: ChunkTickScheduler<_> = [
            ScheduledTick {
                delay: 0,
                priority: TickPriority::High,
                position,
                value: &7,
            },
            ScheduledTick {
                delay: 0,
                priority: TickPriority::Low,
                position: neighbour,
                value: &7,
            },
            ScheduledTick {
                delay: 1,
                priority: TickPriority::Normal,
                position,
                value: &8,
            },
        ]
        .into_iter()
        .collect();
        let replacement = || OrderedTick {
            sub_tick_order: 42,
            ..OrderedTick::new(position, &7)
        };

        scheduler.ensure_ready_tick(replacement());
        scheduler.ensure_ready_tick(replacement());
        scheduler.ensure_ready_tick(OrderedTick::new(position, &8));
        let ready = scheduler.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].position, position);
        assert_eq!(ready[0].value, &7);
        assert_eq!(ready[0].priority, TickPriority::High);
        assert_eq!(ready[0].sub_tick_order, 0);

        let neighbour_tick = scheduler.step_tick();
        assert_eq!(neighbour_tick.len(), 1);
        assert_eq!(neighbour_tick[0].position, neighbour);
        let delayed_tick = scheduler.step_tick();
        assert_eq!(delayed_tick.len(), 1);
        assert_eq!(delayed_tick[0].value, &8);

        scheduler.ensure_ready_tick(replacement());
        let inserted = scheduler.take_ready();
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].sub_tick_order, 42);
        assert!(!scheduler.has_ticks());
    }

    #[test]
    fn ready_continuation_drains_once_without_advancing_delayed_work() {
        let scheduler = ChunkTickScheduler::default();
        let position = BlockPos::new(12, 64, -3);
        scheduler.schedule_tick(
            &ScheduledTick {
                delay: 0,
                priority: TickPriority::High,
                position,
                value: &1,
            },
            3,
        );
        assert_eq!(scheduler.step_tick().len(), 1);
        scheduler.schedule_tick(
            &ScheduledTick {
                delay: 1,
                priority: TickPriority::Normal,
                position,
                value: &2,
            },
            4,
        );

        scheduler.schedule_ready_tick(OrderedTick {
            priority: TickPriority::High,
            sub_tick_order: 5,
            position,
            value: &1,
        });
        scheduler.schedule_ready_tick(OrderedTick::new(position, &1));
        scheduler.schedule_ready_tick(OrderedTick::new(position, &2));
        assert!(scheduler.is_scheduled(position, &1));

        let ready = scheduler.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].value, &1);
        assert_eq!(ready[0].priority, TickPriority::High);
        assert_eq!(ready[0].sub_tick_order, 5);
        assert!(!scheduler.is_scheduled(position, &1));
        assert!(scheduler.take_ready().is_empty());
        assert!(scheduler.step_tick().is_empty());

        let delayed = scheduler.step_tick();
        assert_eq!(delayed.len(), 1);
        assert_eq!(delayed[0].value, &2);
        assert_eq!(delayed[0].sub_tick_order, 4);
        assert!(!scheduler.has_ticks());
    }

    #[test]
    fn ready_continuation_saves_at_zero_delay_and_can_be_cleared() {
        let scheduler = ChunkTickScheduler::default();
        let position = BlockPos::new(12, 64, -3);
        let neighbour = BlockPos::new(13, 64, -3);
        scheduler.schedule_ready_tick(OrderedTick {
            priority: TickPriority::High,
            sub_tick_order: 3,
            position,
            value: &7,
        });

        let saved = scheduler.to_vec();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].delay, 0);
        let restarted: ChunkTickScheduler<_> = saved.into_iter().collect();
        let restored = restarted.step_tick();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].position, position);
        assert_eq!(restored[0].value, &7);
        assert_eq!(restored[0].priority, TickPriority::High);

        scheduler.schedule_ready_tick(OrderedTick::new(neighbour, &7));
        scheduler.clear_area(&position, &BlockPos::new(13, 65, -2));
        assert!(!scheduler.is_scheduled(position, &7));
        let ready = scheduler.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].position, neighbour);
        assert!(!scheduler.has_ticks());
    }

    #[test]
    fn region_clock_changes_carry_pending_delays_and_priority() {
        let mut scheduler = ChunkTickScheduler::default();
        let position = BlockPos::new(12, 64, -3);
        for (value, delay, priority, order) in [
            (&1, 2, TickPriority::High, 4),
            (&2, 2, TickPriority::Normal, 5),
            (&3, 4, TickPriority::Low, 6),
        ] {
            scheduler.schedule_tick(
                &ScheduledTick {
                    delay,
                    priority,
                    position,
                    value,
                },
                order,
            );
        }

        assert!(scheduler.step_tick_at(Some(250)).is_empty());
        assert!(scheduler.step_tick_at(Some(11)).is_empty());
        let mut due = scheduler.step_tick_at(Some(12));
        due.sort_unstable();
        let result: Vec<_> = due
            .iter()
            .map(|tick| (*tick.value, tick.sub_tick_order))
            .collect();
        assert_eq!(result, [(1, 4), (2, 5)]);

        let saved = scheduler.to_vec();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].delay, 1);
        scheduler = saved.into_iter().collect();
        assert!(scheduler.step_tick_at(Some(255)).is_empty());
        let due = scheduler.step_tick_at(Some(256));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].value, &3);
        assert!(!scheduler.has_ticks());
    }

    #[test]
    fn overdue_work_stays_due_while_waiting_for_its_callback() {
        let scheduler = ChunkTickScheduler::default();
        let position = BlockPos::new(12, 64, -3);
        let tick = ScheduledTick {
            delay: 1,
            priority: TickPriority::High,
            position,
            value: &7,
        };
        scheduler.schedule_tick(&tick, 3);
        scheduler.advance();
        assert!(scheduler.take_ready().is_empty());
        for _ in 0..=MAX_TICK_DELAY {
            scheduler.advance();
        }
        assert!(scheduler.is_scheduled(position, &7));
        scheduler.schedule_tick(&tick, 20);

        let stored = scheduler.to_vec();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].delay, 0);
        let restarted: ChunkTickScheduler<_> = stored.into_iter().collect();
        let restored = restarted.step_tick();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].priority, TickPriority::High);
        let ready = scheduler.take_ready();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].sub_tick_order, 3);
        assert!(scheduler.take_ready().is_empty());
        assert!(!scheduler.has_ticks());
    }

    #[test]
    fn clearing_an_area_cancels_due_work_without_touching_its_neighbour() {
        let scheduler = ChunkTickScheduler::default();
        for x in [12, 13] {
            scheduler.schedule_tick(
                &ScheduledTick {
                    delay: 0,
                    priority: TickPriority::Normal,
                    position: BlockPos::new(x, 64, -3),
                    value: &7,
                },
                3,
            );
        }
        scheduler.advance();
        scheduler.clear_area(&BlockPos::new(12, 64, -3), &BlockPos::new(13, 65, -2));
        let still_due = scheduler.take_ready();
        assert_eq!(still_due.len(), 1);
        assert_eq!(still_due[0].position, BlockPos::new(13, 64, -3));
    }
}

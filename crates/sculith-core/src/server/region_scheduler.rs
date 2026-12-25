//! Deadlines and exclusive chunk extents for independently dispatched region jobs.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_util::atomic_cell::AtomicCell;

use crate::world::{RegionChunks, RegionId, RegionLayout};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TickDeadline {
    pub(crate) at: Instant,
    pub(crate) period: Duration,
}

impl TickDeadline {
    pub(crate) fn follows(self, previous: Instant) -> bool {
        self.at
            .checked_duration_since(previous)
            .is_some_and(|elapsed| elapsed >= self.period)
    }

    /// The caller holds the lock for the state this deadline protects.
    pub(crate) fn claim(clock: &AtomicCell<Option<Instant>>, deadline: Option<Self>) -> bool {
        if let Some((next, previous)) = deadline.zip(clock.load())
            && !next.follows(previous)
        {
            return false;
        }
        clock.store(deadline.map(|step| step.at));
        true
    }
}

/// Each recovered step still needs a fresh ownership permit. Limit the age
/// of a missed start and how long a clock can stay late without catching up.
#[derive(Default)]
pub(super) struct TickRecovery {
    previous_period: Duration,
    peak_lag: Duration,
    recovered: u8,
    remaining: u8,
}

impl TickRecovery {
    const MAX_STEPS: u8 = 10;
    const MAX_LAG: Duration = Duration::from_millis(500);

    pub(super) fn pause(&mut self, due: Instant, now: Instant, period: Duration) -> Instant {
        *self = Self::default();
        next_future_deadline(due, now, period)
    }

    pub(super) fn advance(&mut self, due: Instant, now: Instant, period: Duration) -> Instant {
        let late = now.saturating_duration_since(due);
        let previous = std::mem::replace(&mut self.previous_period, period);
        if late < period {
            self.remaining = Self::MAX_STEPS;
            self.peak_lag = Duration::ZERO;
            self.recovered = 0;
            return due + period;
        }
        if previous == period
            && !period.is_zero()
            && late <= Self::MAX_LAG
            && late <= period.saturating_mul(u32::from(Self::MAX_STEPS))
        {
            if self.remaining > 0 {
                self.peak_lag = self.peak_lag.max(late);
            }
            // A second stall may raise the peak before the first one clears.
            // Credit each full period of improvement from that peak only once.
            // Since late >= period, this permits at most MAX_STEPS - 1 extra starts.
            let next_credit = period.saturating_mul(u32::from(self.recovered) + 1);
            if self.peak_lag.saturating_sub(late) >= next_credit {
                self.recovered += 1;
                return due + period;
            }
            if self.remaining > 0 {
                self.remaining -= 1;
                return due + period;
            }
        }
        // A new owner, a new rate, or sustained overload starts from the
        // next aligned boundary. Only an on-time step restores the budget.
        self.remaining = 0;
        self.peak_lag = Duration::ZERO;
        next_future_deadline(due, now, period)
    }
}

fn next_future_deadline(due: Instant, now: Instant, period: Duration) -> Instant {
    let late = now.saturating_duration_since(due);
    let phase = late
        .as_nanos()
        .checked_rem(period.as_nanos())
        .unwrap_or_default();
    now + Duration::from_nanos_u128(period.as_nanos() - phase)
}

pub(super) struct RegionPermit(Arc<AtomicBool>);

impl Drop for RegionPermit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct RegionClock {
    deadline: Instant,
    recovery: TickRecovery,
    waiting: Vec<Arc<AtomicBool>>,
    chunks: RegionChunks,
}

struct Flight {
    chunks: RegionChunks,
    finished: Arc<AtomicBool>,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct RegionSchedule {
    layout: Arc<RegionLayout>,
    clocks: FxHashMap<RegionId, RegionClock>,
    in_flight: Vec<Flight>,
}

impl RegionSchedule {
    fn reconcile(&mut self, layout: Arc<RegionLayout>, now: Instant) {
        self.clocks = layout
            .regions()
            .map(|(owner, chunks)| {
                let deadline = chunks
                    .iter()
                    .filter_map(|&pos| self.layout.owner(pos))
                    .map(|previous| self.clocks[&previous].deadline)
                    .max()
                    .unwrap_or(now);
                (
                    owner,
                    RegionClock {
                        deadline,
                        // A successor inherits exclusion and time, never missed work.
                        recovery: TickRecovery::default(),
                        waiting: Vec::new(),
                        chunks: chunks.clone(),
                    },
                )
            })
            .collect();

        // A predecessor may still be running through several successive topology
        // changes. Wait only where its original chunk extent intersects the new one.
        for flight in &self.in_flight {
            let successors: FxHashSet<_> = flight
                .chunks
                .iter()
                .filter_map(|&chunk| layout.owner(chunk))
                .collect();
            for owner in successors {
                if let Some(clock) = self.clocks.get_mut(&owner) {
                    clock.waiting.push(flight.finished.clone());
                    clock.deadline = clock.deadline.max(flight.deadline);
                }
            }
        }
        self.layout = layout;
    }

    pub(super) fn poll(
        &mut self,
        layout: Arc<RegionLayout>,
        now: Instant,
        period: Duration,
        mut dispatch: impl FnMut(RegionId, RegionChunks, TickDeadline, RegionPermit) -> bool,
    ) -> Option<Instant> {
        self.in_flight
            .retain(|flight| !flight.finished.load(Ordering::Acquire));
        if !Arc::ptr_eq(&layout, &self.layout) {
            self.reconcile(layout, now);
        }
        let mut next = None;
        for (&owner, clock) in &mut self.clocks {
            if clock.deadline <= now {
                clock
                    .waiting
                    .retain(|finished| !finished.load(Ordering::Acquire));
                if !clock.waiting.is_empty() {
                    continue;
                }
                let chunks = clock.chunks.clone();
                let finished = Arc::new(AtomicBool::new(false));
                let deadline = TickDeadline {
                    at: clock.deadline,
                    period,
                };
                if !dispatch(
                    owner,
                    chunks.clone(),
                    deadline,
                    RegionPermit(finished.clone()),
                ) {
                    continue;
                }
                clock.waiting.push(finished.clone());
                clock.deadline = clock.recovery.advance(clock.deadline, now, period);
                self.in_flight.push(Flight {
                    chunks,
                    finished,
                    deadline: clock.deadline,
                });
            }
            next = Some(next.map_or(clock.deadline, |earliest: Instant| {
                earliest.min(clock.deadline)
            }));
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use sculith_util::math::vector2::Vector2;

    use super::*;

    fn layout(regions: &[(RegionId, &[i32])]) -> Arc<RegionLayout> {
        let mut owners = FxHashMap::default();
        let mut extents = FxHashMap::default();
        for &(owner, xs) in regions {
            let chunks: RegionChunks = xs.iter().map(|&x| Vector2::new(x, 0)).collect();
            owners.extend(chunks.iter().map(|&pos| (pos, owner)));
            extents.insert(owner, chunks);
        }
        Arc::new(RegionLayout::from_active(owners, extents))
    }

    #[test]
    fn a_blocked_region_does_not_stop_the_other_regions_step() {
        use std::sync::{atomic::AtomicU64, mpsc};
        let mut schedule = RegionSchedule::default();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let layout = layout(&[(0, &[0]), (1, &[100])]);
        let slow = Arc::new(AtomicU64::new(0));
        let peer = Arc::new(AtomicU64::new(0));
        let (release, pause) = mpsc::sync_channel::<()>(1);
        let (progress, observed) = mpsc::channel();
        let mut pause = Some(pause);
        let mut dispatch = |owner, _chunks, _deadline, permit| {
            let progress = progress.clone();
            let pause = if owner == 0 { pause.take() } else { None };
            let count = if owner == 0 {
                slow.clone()
            } else {
                peer.clone()
            };
            pool.spawn_fifo(move || {
                if let Some(pause) = pause {
                    let _ = pause.recv_timeout(Duration::from_secs(5));
                }
                count.fetch_add(1, Ordering::Relaxed);
                drop(permit);
                let _ = progress.send(owner);
            });
            true
        };
        let start = Instant::now();
        let period = Duration::from_millis(50);
        schedule.poll(layout.clone(), start, period, &mut dispatch);
        assert_eq!(observed.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        schedule.poll(layout, start + period * 2, period, &mut dispatch);
        assert_eq!(observed.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        assert_eq!(slow.load(Ordering::Relaxed), 0);
        assert_eq!(peer.load(Ordering::Relaxed), 2);
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
    }

    #[test]
    fn recovering_worlds_keep_their_scheduled_steps_after_one_or_more_stalls() {
        // Consecutive start delays (ms) from 100-player movement tests.
        // In the last three bursts the worst stall came after recovery started.
        let traces: [&[u64]; 5] = [
            &[334, 339, 321, 290, 259, 225, 187, 151, 128, 97, 65],
            &[330, 325, 300, 271, 241, 229, 209, 175, 150, 129, 108],
            &[111, 107, 269, 275, 265, 437, 433, 393, 350, 307, 263],
            &[237, 209, 187, 162, 155, 473, 465, 455, 416, 375, 338, 296],
            &[132, 307, 282, 261, 228, 193, 154, 257, 227, 185, 149],
        ];
        for trace in traces {
            let start = Instant::now();
            let period = Duration::from_millis(50);
            let mut recovery = TickRecovery::default();
            let mut due = recovery.advance(start, start, period);
            let mut now = due;
            for &lag in trace {
                let dispatch = due + Duration::from_millis(lag);
                assert!(dispatch >= now);
                let next = recovery.advance(due, dispatch, period);
                assert_eq!(next, due + period);
                due = next;
                now = dispatch;
            }
            // Replay short steps until the clock is back on schedule.
            while now >= due {
                now += Duration::from_millis(5);
                let next = recovery.advance(due, now, period);
                assert_eq!(next, due + period);
                due = next;
            }
            assert_eq!(recovery.advance(due, due, period), due + period);
        }
    }

    #[test]
    fn repeated_swings_cannot_refund_the_same_period_twice() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut recovery = TickRecovery::default();
        let mut due = recovery.advance(start, start, period);
        for lag in [4, 3, 4, 3, 4, 3, 4, 3, 4, 3, 4] {
            let next = recovery.advance(due, due + period * lag, period);
            assert_eq!(next, due + period);
            due = next;
        }
        assert_eq!(
            recovery.advance(due, due + period * 3, period),
            due + period * 4
        );
        // Dropping a period after reanchoring cannot revive an exhausted clock.
        due += period * 4;
        assert_eq!(
            recovery.advance(due, due + period, period),
            due + period * 2
        );
    }

    #[test]
    fn progress_cannot_extend_the_age_limit_or_run_forever() {
        let start = Instant::now();
        for period in [Duration::from_millis(50), Duration::from_millis(10)] {
            let mut recovery = TickRecovery::default();
            let mut due = recovery.advance(start, start, period);
            let limit = u32::from(TickRecovery::MAX_STEPS);
            for lag in std::iter::repeat_n(limit, usize::from(TickRecovery::MAX_STEPS))
                .chain((1..limit).rev())
            {
                let next = recovery.advance(due, due + period * lag, period);
                assert_eq!(next, due + period);
                due = next;
            }
            assert_eq!(
                recovery.advance(due, due + period, period),
                due + period * 2
            );
            due = recovery.advance(due + period * 2, due + period * 2, period);
            let stale = due + period * limit + Duration::from_nanos(1);
            assert_eq!(
                recovery.advance(due, stale, period),
                due + period * (limit + 1)
            );
        }
    }

    #[test]
    fn sustained_overload_reanchors_and_needs_an_on_time_step() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut recovery = TickRecovery::default();
        let mut due = recovery.advance(start, start, period);
        for _ in 0..TickRecovery::MAX_STEPS {
            let late = due + period + Duration::from_millis(2);
            let next = recovery.advance(due, late, period);
            assert_eq!(next, due + period);
            due = next;
        }
        for _ in 0..2 {
            let next = recovery.advance(due, due + period + Duration::from_millis(2), period);
            assert_eq!(next, due + period * 2);
            due = next;
        }
        due = recovery.advance(due, due, period);
        assert_eq!(recovery.advance(due, due + period, period), due + period);
    }

    #[test]
    fn network_only_steps_do_not_build_or_replay_simulation_debt() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut recovery = TickRecovery::default();
        let due = recovery.advance(start, start, period);
        let paused = recovery.pause(due, due + period * 2 + Duration::from_millis(1), period);
        assert_eq!(paused, start + period * 4);
        let resumed = recovery.advance(paused, paused + period * 3, period);
        assert_eq!(resumed, start + period * 8);
    }

    #[test]
    fn a_different_tick_rate_cannot_replay_old_deadlines() {
        let start = Instant::now();
        let mut recovery = TickRecovery::default();
        let due = recovery.advance(start, start, Duration::from_millis(50));
        let period = Duration::from_millis(10);
        let late = due + period * 3;
        assert_eq!(recovery.advance(due, late, period), late + period);
    }

    #[test]
    fn a_stable_region_recovers_in_order_only_after_its_permit_returns() {
        let mut schedule = RegionSchedule::default();
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let layout = layout(&[(0, &[0])]);
        let mut held = None;
        let mut steps = Vec::new();
        schedule.poll(layout.clone(), start, period, |_, _, deadline, permit| {
            steps.push(deadline.at);
            held = Some(permit);
            true
        });
        let resumed = start + period * 3;
        let mut poll = |steps: &mut Vec<Instant>| {
            schedule.poll(layout.clone(), resumed, period, |_, _, deadline, _| {
                steps.push(deadline.at);
                true
            })
        };
        assert_eq!(poll(&mut steps), None);
        assert_eq!(steps, [start]);
        drop(held);
        for tick in 1..=3 {
            assert_eq!(poll(&mut steps), Some(start + period * (tick + 1)));
            assert_eq!(steps.len(), tick as usize + 1);
        }
        assert_eq!(poll(&mut steps), Some(start + period * 4));
        assert_eq!(steps, [start, start + period, start + period * 2, resumed]);
    }

    #[test]
    fn an_overdue_job_holds_its_extent_through_a_merge_and_split() {
        let mut schedule = RegionSchedule::default();
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut slow = None;
        let mut turns = Vec::new();

        schedule.poll(
            layout(&[(0, &[0, 1]), (1, &[100])]),
            start,
            period,
            |owner, _, _, permit| {
                if owner == 0 {
                    slow = Some(permit);
                }
                turns.push(owner);
                true
            },
        );
        turns.sort_unstable();
        assert_eq!(turns, [0, 1]);
        turns.clear();

        // Both overlapping successors still wait for the original owner, including
        // the split child whose ID differs. Chunk 100 advances on its own deadline.
        let merged = layout(&[(0, &[0, 1, 2]), (1, &[100])]);
        let split = layout(&[(0, &[0]), (2, &[1, 2]), (1, &[100])]);
        for (periods, layout) in [(3, merged), (4, split.clone())] {
            let now = start + period * periods;
            let next = schedule.poll(layout, now, period, |owner, _, _, _| {
                turns.push(owner);
                true
            });
            assert_eq!(turns, [1]);
            assert_eq!(next, Some(now + period));
            turns.clear();
        }
        drop(slow.take());
        let late = start + period * 4;
        schedule.poll(split, late, period, |owner, _, _, _| {
            turns.push(owner);
            true
        });
        turns.sort_unstable();
        assert_eq!(turns, [0, 2]);
        assert_eq!(schedule.clocks[&0].deadline, late + period);
        assert_eq!(schedule.clocks[&2].deadline, late + period);
    }
}

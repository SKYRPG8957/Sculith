use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;
use sculith_util::host_static::HostStatic;
use uuid::Uuid;

use super::{Server, debug_profiler::DebugTimings};
use crate::world::World;

const WINDOW_BUCKETS: usize = 10;
const BUCKET_MILLIS: u128 = 100;
const SAMPLE: usize = 100;
const HISTORY: u64 = 1200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickDetail {
    pub ticks: u64,
    pub p95_ns: u64,
    pub worst_ns: u64,
    pub peak_ns: u64,
}

#[derive(Default)]
struct Costs {
    count: u64,
    recent: VecDeque<u64>,
    // (ending tick, P95), in descending order. A newer, higher value
    // outlives every lower value it replaces.
    maxima: VecDeque<(u64, u64)>,
    detail: TickDetail,
}

impl Costs {
    fn record(&mut self, cost: Duration) {
        self.count += 1;
        if self.recent.len() == SAMPLE {
            self.recent.pop_front();
        }
        self.recent
            .push_back(u64::try_from(cost.as_nanos()).unwrap_or(u64::MAX));
        self.detail.ticks = self.count.min(HISTORY);
        if self.recent.len() != SAMPLE {
            return;
        }
        let mut sorted = [0; SAMPLE];
        let (first, last) = self.recent.as_slices();
        sorted[..first.len()].copy_from_slice(first);
        sorted[first.len()..].copy_from_slice(last);
        let (_, p95, tail) = sorted.select_nth_unstable(94);
        self.detail.p95_ns = *p95;
        self.detail.peak_ns = tail.iter().copied().max().unwrap_or(*p95);
        while self
            .maxima
            .front()
            .is_some_and(|(end, _)| self.count - end > HISTORY - SAMPLE as u64)
        {
            self.maxima.pop_front();
        }
        while self.maxima.back().is_some_and(|(_, value)| value <= p95) {
            self.maxima.pop_back();
        }
        self.maxima.push_back((self.count, *p95));
        self.detail.worst_ns = self.maxima[0].1;
    }
}

type RunningServers = FxHashMap<usize, Arc<WorldTickRates>>;

// The ticker owns these samples so native plugins can keep the existing Server and World layouts.
pub static RUNNING_SERVERS: HostStatic<LazyLock<Mutex<RunningServers>>> =
    HostStatic::new(LazyLock::new(Mutex::default));

#[derive(Clone, Copy, Default)]
struct Bucket {
    interval: u64,
    completed: u64,
}

#[derive(Default)]
struct TickWindow {
    // Keep the open bucket so sampling can count a full second of closed intervals.
    buckets: [Bucket; WINDOW_BUCKETS + 1],
    latest_interval: u64,
    costs: Costs,
}

impl TickWindow {
    const fn record(&mut self, interval: u64) {
        let index = (interval % self.buckets.len() as u64) as usize;
        let bucket = &mut self.buckets[index];
        if bucket.interval != interval {
            *bucket = Bucket {
                interval,
                completed: 0,
            };
        }
        bucket.completed += 1;
        self.latest_interval = interval;
    }

    fn tps(&self, interval: u64) -> u64 {
        let window = interval.saturating_sub(WINDOW_BUCKETS as u64)..interval;
        self.buckets
            .iter()
            .filter(|bucket| window.contains(&bucket.interval))
            .map(|bucket| bucket.completed)
            .sum()
    }
}

pub struct WorldTickRates {
    start: Instant,
    windows: Mutex<FxHashMap<Uuid, TickWindow>>,
    pub(crate) debug_timings: DebugTimings,
}

impl WorldTickRates {
    pub(crate) fn register(server: &Server, start: Instant) -> TickRateRegistration<'_> {
        let rates = Arc::new(Self {
            start,
            windows: Mutex::default(),
            debug_timings: DebugTimings::default(),
        });
        RUNNING_SERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(std::ptr::from_ref(server).addr(), rates.clone());
        TickRateRegistration { server, rates }
    }

    pub(crate) fn for_server(server: &Server) -> Option<Arc<Self>> {
        RUNNING_SERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&std::ptr::from_ref(server).addr())
            .cloned()
    }

    pub(super) fn record_world(&self, world: &World, cost: Duration) {
        let now = Instant::now();
        self.record_at(world.uuid, now, cost);
        tracing::trace!(
            target: "sculith::benchmark",
            "SCULITH_BENCH_WORLD_CADENCE world={} command_block_tick={} elapsed_ns={}",
            world.uuid,
            world.command_block_tick(),
            now.saturating_duration_since(self.start).as_nanos(),
        );
    }

    pub(crate) fn record_at(&self, world: Uuid, now: Instant, cost: Duration) {
        let interval = self.interval(now);
        let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let window = windows.entry(world).or_default();
        window.record(interval);
        window.costs.record(cost);
    }

    pub(crate) fn detail(&self, world: Uuid) -> TickDetail {
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&world)
            .map(|window| window.costs.detail)
            .unwrap_or_default()
    }

    pub(crate) fn tps(&self, world: Uuid, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.start);
        let completed = self
            .windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&world)
            .map_or(0, |window| window.tps(interval(elapsed)));
        tracing::trace!(
            target: "sculith::benchmark",
            "SCULITH_BENCH_TPS_SAMPLE world={} elapsed_ns={} completed={}",
            world,
            elapsed.as_nanos(),
            completed,
        );
        completed
    }

    pub(super) fn prune(&self, now: Instant) {
        let first = self.interval(now).saturating_sub(WINDOW_BUCKETS as u64);
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, window| window.latest_interval >= first);
    }

    fn interval(&self, now: Instant) -> u64 {
        interval(now.saturating_duration_since(self.start))
    }
}

const fn interval(elapsed: Duration) -> u64 {
    (elapsed.as_millis() / BUCKET_MILLIS) as u64
}

pub struct TickRateRegistration<'a> {
    server: &'a Server,
    pub(crate) rates: Arc<WorldTickRates>,
}

impl Drop for TickRateRegistration<'_> {
    fn drop(&mut self) {
        RUNNING_SERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&std::ptr::from_ref(self.server).addr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_costs_include_overlaps_and_expire_whole_windows() {
        let mut costs = Costs::default();
        for t in 1..=1300 {
            let slow = (98..=103).contains(&t);
            costs.record(Duration::from_millis(if slow { 80 } else { 2 }));
            let d = costs.detail;
            assert_eq!(d.ticks, t.min(HISTORY));
            assert_eq!(
                d.p95_ns,
                match t {
                    ..100 => 0,
                    103..=197 => 80_000_000,
                    _ => 2_000_000,
                }
            );
            assert_eq!(
                d.worst_ns,
                match t {
                    ..100 => 0,
                    103..=1297 => 80_000_000,
                    _ => 2_000_000,
                }
            );
            if t == 100 {
                assert_eq!(d.peak_ns, 80_000_000);
            }
        }
    }

    #[test]
    fn completed_tick_rate_includes_stalls_and_resumes_after_a_step() {
        let start = Instant::now();
        let rates = WorldTickRates {
            start,
            windows: Mutex::default(),
            debug_timings: DebugTimings::default(),
        };
        let idle = Uuid::from_u128(1);
        let active = Uuid::from_u128(2);
        let now = |millis| start + Duration::from_millis(millis);

        assert_eq!(rates.tps(idle, start), 0);
        for millis in (0..=2000).step_by(50) {
            rates.record_at(idle, now(millis), Duration::from_millis(11));
        }
        for millis in (0..3200).step_by(25) {
            rates.record_at(active, now(millis), Duration::from_millis(17));
        }
        assert_eq!(rates.detail(idle).ticks, 41);
        assert_eq!(rates.detail(active).p95_ns, 17_000_000);
        assert_eq!(rates.tps(idle, now(2000)), 20);
        assert_eq!(rates.tps(idle, now(2300)), 15);
        assert_eq!(rates.tps(idle, now(3200)), 0);
        assert_eq!(rates.tps(active, now(3200)), 40);

        rates.prune(now(3200));
        rates.record_at(idle, now(3400), Duration::ZERO);
        assert_eq!(rates.detail(idle).ticks, 1);
        assert_eq!(rates.tps(idle, now(3450)), 0);
        assert_eq!(rates.tps(idle, now(3500)), 1);
        assert_eq!(rates.tps(idle, now(4500)), 0);
    }
}

use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;
use uuid::Uuid;

use super::{Server, debug_profiler::DebugTimings, tick_watchdog::TickHealth};
use crate::world::World;

const WINDOW_BUCKETS: usize = 10;
const BUCKET_MILLIS: u128 = 100;

// The ticker owns these samples so native plugins can keep the existing Server and World layouts.
static RUNNING_SERVERS: LazyLock<Mutex<FxHashMap<usize, Arc<WorldTickRates>>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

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
    watchdog: Mutex<Option<TickHealth>>,
}

impl WorldTickRates {
    pub(crate) fn register(server: &Server, start: Instant) -> TickRateRegistration<'_> {
        let rates = Arc::new(Self {
            start,
            windows: Mutex::default(),
            debug_timings: DebugTimings::default(),
            watchdog: Mutex::default(),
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

    pub(crate) fn watchdog_health(&self) -> Option<TickHealth> {
        *self.watchdog.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn publish_watchdog_health(&self, health: TickHealth) {
        *self.watchdog.lock().unwrap_or_else(PoisonError::into_inner) = Some(health);
    }

    pub(super) fn record_world(&self, world: &World) {
        let now = Instant::now();
        self.record_at(world.uuid, now);
        tracing::trace!(
            target: "sculith::benchmark",
            "SCULITH_BENCH_WORLD_CADENCE world={} command_block_tick={} elapsed_ns={}",
            world.uuid,
            world.command_block_tick(),
            now.saturating_duration_since(self.start).as_nanos(),
        );
    }

    pub(crate) fn record_at(&self, world: Uuid, now: Instant) {
        let interval = self.interval(now);
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(world)
            .or_default()
            .record(interval);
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
    fn completed_tick_rate_includes_stalls_and_resumes_after_a_step() {
        let start = Instant::now();
        let rates = WorldTickRates {
            start,
            windows: Mutex::default(),
            debug_timings: DebugTimings::default(),
            watchdog: Mutex::default(),
        };
        let idle = Uuid::from_u128(1);
        let active = Uuid::from_u128(2);
        let now = |millis| start + Duration::from_millis(millis);

        assert_eq!(rates.tps(idle, start), 0);
        for millis in (0..=2000).step_by(50) {
            rates.record_at(idle, now(millis));
        }
        for millis in (0..3200).step_by(25) {
            rates.record_at(active, now(millis));
        }
        assert_eq!(rates.tps(idle, now(2000)), 20);
        assert_eq!(rates.tps(idle, now(2300)), 15);
        assert_eq!(rates.tps(idle, now(3200)), 0);
        assert_eq!(rates.tps(active, now(3200)), 40);

        rates.prune(now(3200));
        rates.record_at(idle, now(3400));
        assert_eq!(rates.tps(idle, now(3450)), 0);
        assert_eq!(rates.tps(idle, now(3500)), 1);
        assert_eq!(rates.tps(idle, now(4500)), 0);
    }
}

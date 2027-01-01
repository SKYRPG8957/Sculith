//! Runs each ready world once per deadline on the existing simulation pool.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::net::sent_events::TickPause;

use super::{
    PlayerCommands, Server, WorldStep,
    region_scheduler::{RegionSchedule, TickDeadline, TickRecovery},
    tick_observation::WorldTickRates,
};

struct WorldClock {
    next_tick: Instant,
    next_movement: Instant,
    recovery: TickRecovery,
    ticks_until_sync: u8,
    last_seen: u64,
    regions: RegionSchedule,
}

impl WorldClock {
    fn new(now: Instant) -> Self {
        Self {
            next_tick: now,
            next_movement: now,
            recovery: TickRecovery::default(),
            ticks_until_sync: 20,
            last_seen: 0,
            regions: RegionSchedule::default(),
        }
    }

    fn advance(&mut self, now: Instant, period: Duration) -> bool {
        self.next_tick = self.recovery.advance(self.next_tick, now, period);
        self.time_sync_due()
    }

    // Coalesce wakeups while the world has spare time. Reserve the last
    // interval for the next simulation step. Never advance the game clock.
    fn movement_window(&self, now: Instant, period: Duration) -> Option<(Instant, Instant)> {
        if period < Duration::from_millis(5) {
            return None;
        }
        let until = self.next_tick.checked_sub(period / 10)?;
        (self.next_movement.max(now) < until).then_some((self.next_movement, until))
    }

    fn poll_movement(
        &mut self,
        world: &Arc<crate::world::World>,
        server: &Arc<Server>,
        jobs: &Arc<RunningJobs>,
        now: Instant,
        period: Duration,
    ) -> Option<Instant> {
        let (at, until) = self.movement_window(now, period)?;
        if at > now {
            return Some(at);
        }
        let ownership = world.try_simulation()?;
        let regions = world.region_activity.clone().try_write_owned().ok()?;
        world.movement_wake.acknowledge();
        self.next_movement = now + period / 10;
        let world = world.clone();
        jobs.spawn(server, move |server| {
            let _world = ownership;
            let _regions = regions;
            world.process_waiting_steps(server, until);
        });
        None
    }

    const fn time_sync_due(&mut self) -> bool {
        self.ticks_until_sync -= 1;
        if self.ticks_until_sync == 0 {
            self.ticks_until_sync = 20;
            true
        } else {
            false
        }
    }
}

struct RunningJobs {
    ticker: Thread,
    pending: AtomicUsize,
    longest_nanos: AtomicI64,
    player_commands: PlayerCommands,
    tick_rates: Arc<WorldTickRates>,
}

struct Job(Arc<RunningJobs>);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::Release);
        self.0.ticker.unpark();
    }
}

pub(super) struct WorldScheduler {
    clocks: FxHashMap<Uuid, WorldClock>,
    deferred_player_saves: FxHashSet<Uuid>,
    poll_number: u64,
    pause: TickPause,
    jobs: Arc<RunningJobs>,
}

impl WorldScheduler {
    pub(super) fn new(tick_rates: Arc<WorldTickRates>) -> Self {
        Self {
            clocks: FxHashMap::default(),
            deferred_player_saves: FxHashSet::default(),
            poll_number: 0,
            pause: TickPause::default(),
            jobs: Arc::new(RunningJobs {
                ticker: thread::current(),
                pending: AtomicUsize::new(0),
                longest_nanos: AtomicI64::new(0),
                player_commands: PlayerCommands::default(),
                tick_rates,
            }),
        }
    }

    fn is_idle(&self) -> bool {
        self.jobs.pending.load(Ordering::Acquire) == 0
    }

    /// Used for an explicitly coordinated operation and while shutting down.
    pub(super) fn wait_idle(&self) {
        while !self.is_idle() {
            thread::park();
        }
    }

    pub(super) fn reset_clocks(&mut self) {
        self.clocks.clear();
    }

    pub(super) fn run_player_commands(&self, server: &Arc<Server>) {
        if !server.stop_token.is_cancelled() && self.jobs.player_commands.has_pending() {
            self.wait_idle();
            self.jobs.player_commands.run_pending(server);
        }
    }

    pub(super) fn tick_coordinated(&mut self, server: &Arc<Server>) {
        while let Some(retry) = self.pause.poll(&server.plugin_manager, Instant::now())
            && !server.stop_token.is_cancelled()
        {
            thread::park_timeout(retry.saturating_duration_since(Instant::now()));
        }
        let deferred = &mut self.deferred_player_saves;
        server.tick_with_player_commands(
            &self.jobs.player_commands,
            Some(&self.jobs.tick_rates),
            |server| {
                server
                    .player_data_storage
                    .tick_worlds_at_boundary(server, deferred, true);
            },
        );
    }

    pub(super) fn take_longest_tick(&self) -> i64 {
        self.jobs.longest_nanos.swap(0, Ordering::Relaxed)
    }

    pub(super) fn maintain(&mut self, server: &Arc<Server>) {
        // Independent worlds skip tick_with_player_commands. Publish once per
        // server tick here, including while frozen. A world may wake many times.
        server.publish_recipe_changes();
        server
            .storage_checkpoint
            .capture_at_tick_boundary(server, |fence| {
                let access = fence.try_write()?;
                if self.is_idle() {
                    return Some(access);
                }
                // A running world may need storage access before it can finish.
                drop(access);
                self.wait_idle();
                fence.try_write()
            });
        if !server.tick_rate_manager.is_frozen() {
            server.plugin_manager.tick_loaders(server);
            server.player_data_storage.tick_worlds_at_boundary(
                server,
                &mut self.deferred_player_saves,
                true,
            );
        }
    }

    pub(super) fn dispatch_world_operations(&self, server: &Arc<Server>) {
        server.for_each_ready_world_operation(|change, reservation| {
            self.jobs
                .spawn(server, move |server| change.apply(server, reservation));
        });
    }

    /// Returns the earliest future deadline. A busy owner wakes this ticker when its
    /// work finishes. Ready regions and worlds can be dispatched in the meantime.
    pub(super) fn poll(&mut self, server: &Arc<Server>, period: Duration) -> Option<Instant> {
        let now = Instant::now();
        if let Some(retry) = self.pause.poll(&server.plugin_manager, now) {
            return Some(retry);
        }
        let worlds = server.worlds.load();
        self.poll_number = self.poll_number.wrapping_add(1);
        let frozen = server.tick_rate_manager.is_frozen();
        // Job completions can wake the ticker more often than the save cadence.
        if !frozen && !self.deferred_player_saves.is_empty() {
            server.player_data_storage.tick_worlds_at_boundary(
                server,
                &mut self.deferred_player_saves,
                false,
            );
        }
        let mut next = None;
        for world in worlds.iter() {
            let clock = self
                .clocks
                .entry(world.uuid)
                .or_insert_with(|| WorldClock::new(now));
            clock.last_seen = self.poll_number;
            if !frozen {
                let region_deadline = clock.regions.poll(
                    world.region_layout.load_full(),
                    now,
                    period,
                    |owner, chunks, deadline, permit| {
                        let Ok(activity) = world.region_activity.clone().try_read_owned() else {
                            return false;
                        };
                        let world = world.clone();
                        self.jobs.spawn(server, move |server| {
                            let _activity = activity;
                            let _permit = permit;
                            if !server.stop_token.is_cancelled() {
                                world.advance_region_time(owner, &chunks, deadline);
                                tracing::trace!(world = %world.uuid, region = owner, "Regional chunk time step finished");
                            }
                        });
                        true
                    },
                );
                next = next.into_iter().chain(region_deadline).min();
            }
            if clock.next_tick <= now {
                let Some(ownership) = world.try_simulation() else {
                    continue;
                };
                world.movement_wake.acknowledge();
                clock.next_movement = now + period / 10;
                let deadline = TickDeadline {
                    at: clock.next_tick,
                    period,
                };
                let mode = if frozen {
                    WorldStep::NetworkOnly(Some(deadline))
                } else {
                    WorldStep::RegionalDeadlines(deadline)
                };
                let sync_time = if frozen {
                    clock.next_tick = clock.recovery.pause(clock.next_tick, now, period);
                    clock.time_sync_due()
                } else {
                    let sync_time = clock.advance(now, period);
                    let late = now.duration_since(deadline.at);
                    if late >= period && !period.is_zero() {
                        tracing::trace!(
                            target: "sculith::benchmark",
                            "SCULITH_BENCH_WORLD_LATE world={} late_ns={} period_ns={} skipped={}",
                            world.uuid,
                            late.as_nanos(),
                            period.as_nanos(),
                            clock.next_tick.duration_since(deadline.at).as_nanos() / period.as_nanos() - 1,
                        );
                    }
                    sync_time
                };
                let world = world.clone();
                let jobs = self.jobs.clone();
                self.jobs.spawn(server, move |server| {
                    server.tick_owned_world(
                        &world,
                        ownership,
                        mode,
                        sync_time,
                        &jobs.player_commands,
                        Some(&jobs.tick_rates),
                    );
                });
            } else if !frozen && world.movement_wake.pending_on_ticker() {
                let movement = clock.poll_movement(world, server, &self.jobs, now, period);
                next = next.into_iter().chain(movement).min();
            }
            next = Some(next.map_or(clock.next_tick, |earliest: Instant| {
                earliest.min(clock.next_tick)
            }));
        }
        self.clocks
            .retain(|_, clock| clock.last_seen == self.poll_number);
        next
    }
}

impl RunningJobs {
    fn spawn(
        self: &Arc<Self>,
        server: &Arc<Server>,
        run: impl FnOnce(&Arc<Server>) + Send + 'static,
    ) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        let job = Job(self.clone());
        let owner = server.clone();
        server.simulation_pool.spawn_fifo(move || {
            let started = Instant::now();
            let completed = catch_unwind(AssertUnwindSafe(|| run(&owner))).is_ok();
            if !completed {
                owner.stop();
            }
            let elapsed = started.elapsed();
            job.0
                .longest_nanos
                .fetch_max(elapsed.as_nanos() as i64, Ordering::Relaxed);
            let timings = &job.0.tick_rates.debug_timings;
            if completed && timings.enabled() {
                timings.record_async_job(started, elapsed);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::WorldClock;
    use std::time::{Duration, Instant};

    #[test]
    fn movement_wakes_leave_the_deadline_and_time_sync_unchanged() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut clock = WorldClock::new(start);
        assert_eq!(clock.movement_window(start, period), None);
        assert!(!clock.advance(start, period));
        clock.next_movement = start + period / 10;
        let limit = start + Duration::from_millis(45);
        for i in 1..=8 {
            let at = start + period / 10 * i;
            assert_eq!(clock.movement_window(start, period), Some((at, limit)));
            assert_eq!(clock.movement_window(limit, period), None);
            clock.next_movement = at + period / 10;
        }
        assert_eq!(clock.movement_window(start, period), None);
        assert_eq!(clock.next_tick, start + period);
        assert_eq!(clock.ticks_until_sync, 19);
    }

    #[test]
    fn a_short_stall_preserves_each_due_world_step_and_time_sync() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut clock = WorldClock::new(start);
        let mut peer = WorldClock::new(start);
        for tick in 0..17 {
            assert!(!clock.advance(start + period * tick, period));
            assert!(!peer.advance(start + period * tick, period));
        }
        let resumed = start + period * 21 + Duration::from_millis(8);
        for tick in 17..=21 {
            assert_eq!(clock.next_tick, start + period * tick);
            assert_eq!(clock.advance(resumed, period), tick == 19);
        }
        assert_eq!(clock.next_tick, start + period * 22);
        assert_eq!(peer.next_tick, start + period * 17);
        assert_eq!(peer.ticks_until_sync, 3);
    }

    #[test]
    fn a_late_world_drops_missed_deadlines_without_advancing_a_peer() {
        let start = Instant::now();
        let period = Duration::from_millis(50);
        let mut slow = WorldClock::new(start);
        let mut healthy = WorldClock::new(start);

        assert!(!slow.advance(start, period));
        assert!(!healthy.advance(start, period));
        let late = start + period * 24 + Duration::from_millis(32);
        let recovered = start + period * 25;
        assert!(!slow.advance(late, period));
        assert_eq!(slow.next_tick, recovered);
        assert_eq!(healthy.next_tick, start + period);
        assert_eq!(slow.ticks_until_sync, 18);
        assert!(!slow.advance(recovered, period));
        assert_eq!(slow.next_tick, recovered + period);
        assert_eq!(slow.ticks_until_sync, 17);

        for tick in 1..20 {
            assert_eq!(healthy.advance(start + period * tick, period), tick == 19);
        }
        assert_eq!(healthy.next_tick, start + period * 20);
    }
}

//! Report ticks that stop finishing even though the process remains reachable.
//!
//! The observer cannot stop, restart, or change the tick loop.
use std::time::{Duration, Instant};

pub const WATCHDOG_POLL: Duration = Duration::from_secs(1);
const MIN_STALL: Duration = Duration::from_secs(10);
const PERIODS_BEFORE_STALL: u32 = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TickHealthState {
    Starting,
    Healthy,
    Stalled,
    Recovering,
}

impl TickHealthState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Stalled => "stalled",
            Self::Recovering => "recovering",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TickHealth {
    pub state: TickHealthState,
    pub completed: u32,
    pub last_progress_at: Instant,
    pub stall_threshold: Duration,
    sampled_at: Instant,
}

impl TickHealth {
    pub fn is_fresh(self, now: Instant) -> bool {
        now.saturating_duration_since(self.sampled_at) <= WATCHDOG_POLL.saturating_mul(3)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notice {
    Stalled(Duration),
    Recovered(Duration),
}

pub struct TickWatchdog {
    health: TickHealth,
    stalled_since: Option<Instant>,
}

impl TickWatchdog {
    pub const fn new(now: Instant, completed: u32) -> Self {
        Self {
            health: TickHealth {
                state: TickHealthState::Starting,
                completed,
                last_progress_at: now,
                stall_threshold: MIN_STALL,
                sampled_at: now,
            },
            stalled_since: None,
        }
    }

    pub fn observe(
        &mut self,
        now: Instant,
        completed: u32,
        tick_period: Duration,
    ) -> (TickHealth, Option<Notice>) {
        let health = &mut self.health;
        health.sampled_at = now;
        health.stall_threshold = MIN_STALL.max(tick_period.saturating_mul(PERIODS_BEFORE_STALL));
        let notice = if health.completed == completed {
            let quiet = now.saturating_duration_since(health.last_progress_at);
            if quiet >= health.stall_threshold {
                health.state = TickHealthState::Stalled;
                if self.stalled_since.is_some() {
                    None
                } else {
                    self.stalled_since = Some(health.last_progress_at);
                    Some(Notice::Stalled(quiet))
                }
            } else {
                None
            }
        } else {
            // Change, not numerical order, handles an ordinary counter wrap.
            health.completed = completed;
            health.last_progress_at = now;
            match health.state {
                TickHealthState::Stalled => {
                    health.state = TickHealthState::Recovering;
                    None
                }
                TickHealthState::Recovering => {
                    health.state = TickHealthState::Healthy;
                    self.stalled_since
                        .take()
                        .map(|since| Notice::Recovered(now.saturating_duration_since(since)))
                }
                TickHealthState::Starting | TickHealthState::Healthy => {
                    health.state = TickHealthState::Healthy;
                    None
                }
            }
        };
        (*health, notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NORMAL: Duration = Duration::from_millis(50);
    const SLOW: Duration = Duration::from_secs(1);

    #[test]
    fn reports_missing_first_tick_after_grace_period_once() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut watchdog = TickWatchdog::new(start, 0);
        let (health, notice) = watchdog.observe(at(9), 0, NORMAL);
        assert_eq!(health.state, TickHealthState::Starting);
        assert_eq!(health.last_progress_at, start);
        assert_eq!(notice, None);
        let (health, notice) = watchdog.observe(at(10), 0, NORMAL);
        assert_eq!(health.state, TickHealthState::Stalled);
        assert_eq!(notice, Some(Notice::Stalled(Duration::from_secs(10))));
        assert_eq!(watchdog.observe(at(30), 0, NORMAL).1, None);
    }

    #[test]
    fn configured_slow_tick_rate_can_extend_the_grace_period() {
        let start = Instant::now();
        let mut watchdog = TickWatchdog::new(start, 11);
        let (health, notice) = watchdog.observe(start + Duration::from_secs(11), 11, SLOW);
        assert_eq!(health.stall_threshold, Duration::from_secs(12));
        assert_eq!(notice, None);
        assert_eq!(
            watchdog
                .observe(start + Duration::from_secs(12), 11, SLOW)
                .1,
            Some(Notice::Stalled(Duration::from_secs(12)))
        );
    }

    #[test]
    fn a_single_returning_tick_is_not_recovery_or_a_new_incident() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut watchdog = TickWatchdog::new(start, 0);
        assert_eq!(
            watchdog.observe(at(1), 20, NORMAL).0.state,
            TickHealthState::Healthy
        );
        assert_eq!(
            watchdog.observe(at(11), 20, NORMAL).1,
            Some(Notice::Stalled(Duration::from_secs(10)))
        );
        let (health, notice) = watchdog.observe(at(12), 21, NORMAL);
        assert_eq!(health.state, TickHealthState::Recovering);
        assert_eq!(notice, None);
        let (health, notice) = watchdog.observe(at(22), 21, NORMAL);
        assert_eq!(health.state, TickHealthState::Stalled);
        assert_eq!(notice, None);
        assert_eq!(
            watchdog.observe(at(23), 23, NORMAL).0.state,
            TickHealthState::Recovering
        );
        let (health, notice) = watchdog.observe(at(24), 43, NORMAL);
        assert_eq!(health.state, TickHealthState::Healthy);
        assert_eq!(notice, Some(Notice::Recovered(Duration::from_secs(23))));
        assert_eq!(
            watchdog.observe(at(34), 43, NORMAL).1,
            Some(Notice::Stalled(Duration::from_secs(10)))
        );
    }

    #[test]
    fn a_dead_or_unscheduled_observer_cannot_keep_reporting_healthy() {
        let start = Instant::now();
        let mut watchdog = TickWatchdog::new(start, 0);
        let (health, _) = watchdog.observe(start + Duration::from_secs(1), 20, NORMAL);
        assert!(health.is_fresh(start + Duration::from_secs(4)));
        assert!(!health.is_fresh(start + Duration::from_secs(5)));
    }

    #[test]
    fn current_progress_with_wrap_does_not_create_false_stalls() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut watchdog = TickWatchdog::new(start, u32::MAX - 1);
        for (second, tick) in [(1, u32::MAX), (2, 0), (3, 1), (4, 2)] {
            let (health, notice) = watchdog.observe(at(second), tick, SLOW);
            assert_eq!(health.state.as_str(), "healthy");
            assert_eq!(health.completed, tick);
            assert_eq!(notice, None);
        }
        assert_eq!(watchdog.observe(at(4), 2, SLOW).1, None);
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct DebugProfileSession {
    started_at: Instant,
    started_tick: u32,
}

/// Measurements collected by a completed `/debug start` profiling session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DebugProfileResult {
    pub duration: Duration,
    pub ticks: u32,
    pub timings: [Option<TimingSummary>; 3],
}

impl DebugProfileResult {
    #[must_use]
    pub fn ticks_per_second(self) -> f64 {
        let seconds = self.duration.as_secs_f64();
        if seconds == 0.0 {
            return 0.0;
        }

        f64::from(self.ticks) / seconds
    }

    #[must_use]
    pub fn command_result(self) -> i32 {
        let floored_tps = self
            .ticks_per_second()
            .floor()
            .clamp(0.0, f64::from(i32::MAX));

        #[expect(clippy::cast_possible_truncation)]
        {
            floored_tps as i32
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDebugProfileError {
    AlreadyRunning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDebugProfileError {
    NotRunning,
}

/// Owns the single server-wide tick profiling session used by `/debug`.
#[derive(Default)]
pub struct DebugProfiler {
    active_session: Mutex<Option<DebugProfileSession>>,
}

impl DebugProfiler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start(
        &self,
        current_tick: i32,
        timings: Option<&DebugTimings>,
    ) -> Result<(), StartDebugProfileError> {
        self.start_at(current_tick as u32, Instant::now(), timings)
    }

    pub fn stop(
        &self,
        current_tick: i32,
        timings: Option<&DebugTimings>,
    ) -> Result<DebugProfileResult, StopDebugProfileError> {
        self.stop_at(current_tick as u32, Instant::now(), timings)
    }

    fn start_at(
        &self,
        current_tick: u32,
        now: Instant,
        timings: Option<&DebugTimings>,
    ) -> Result<(), StartDebugProfileError> {
        let mut active_session = self
            .active_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if active_session.is_some() {
            return Err(StartDebugProfileError::AlreadyRunning);
        }

        *active_session = Some(DebugProfileSession {
            started_at: now,
            started_tick: current_tick,
        });
        if let Some(timings) = timings {
            timings.begin(now);
        }
        Ok(())
    }

    fn stop_at(
        &self,
        current_tick: u32,
        now: Instant,
        timings: Option<&DebugTimings>,
    ) -> Result<DebugProfileResult, StopDebugProfileError> {
        let mut active_session = self
            .active_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let session = active_session
            .take()
            .ok_or(StopDebugProfileError::NotRunning)?;
        let capture = timings.and_then(DebugTimings::finish);
        drop(active_session);
        Ok(DebugProfileResult {
            duration: now.saturating_duration_since(session.started_at),
            ticks: current_tick.wrapping_sub(session.started_tick),
            timings: capture.map_or([None; 3], |capture| {
                std::array::from_fn(|index| capture.histograms[index].summary())
            }),
        })
    }
}

// 1 ms bins plus overflow. Only a running capture allocates these counters;
// memory does not grow with duration, tick sprint speed, worlds, or players.
const OVERFLOW_MS: usize = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingSummary {
    pub samples: u64,
    pub p50: QuantileBucket,
    pub p95: QuantileBucket,
    pub p99: QuantileBucket,
    pub max: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantileBucket {
    BelowMillis(usize),
    Overflow,
}

impl std::fmt::Display for QuantileBucket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BelowMillis(millis) => write!(formatter, "<{millis} ms"),
            Self::Overflow => write!(formatter, ">={OVERFLOW_MS} ms"),
        }
    }
}

struct Histogram {
    bins: [u64; OVERFLOW_MS + 1],
    samples: u64,
    max: Duration,
}

impl Histogram {
    const fn new() -> Self {
        Self {
            bins: [0; OVERFLOW_MS + 1],
            samples: 0,
            max: Duration::ZERO,
        }
    }

    fn record(&mut self, elapsed: Duration) {
        let bin = elapsed.as_millis().min(OVERFLOW_MS as u128) as usize;
        self.bins[bin] = self.bins[bin].saturating_add(1);
        self.samples = self.samples.saturating_add(1);
        self.max = self.max.max(elapsed);
    }

    fn quantile(&self, percent: u8) -> QuantileBucket {
        let rank = (u128::from(self.samples) * u128::from(percent)).div_ceil(100);
        let mut seen = 0;
        for (bin, count) in self.bins[..OVERFLOW_MS].iter().enumerate() {
            seen += u128::from(*count);
            if seen >= rank {
                return QuantileBucket::BelowMillis(bin + 1);
            }
        }
        QuantileBucket::Overflow
    }

    fn summary(&self) -> Option<TimingSummary> {
        (self.samples != 0).then(|| TimingSummary {
            samples: self.samples,
            p50: self.quantile(50),
            p95: self.quantile(95),
            p99: self.quantile(99),
            max: self.max,
        })
    }
}

struct Capture {
    started_at: Instant,
    histograms: [Histogram; 3],
}

/// Ticker-owned sidecar: deliberately does not change native plugin Server/World layouts.
#[derive(Default)]
pub struct DebugTimings {
    enabled: AtomicBool,
    capture: Mutex<Option<Box<Capture>>>,
}

impl DebugTimings {
    #[inline]
    pub(super) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn begin(&self, started_at: Instant) {
        *self.capture.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(Capture {
            started_at,
            histograms: std::array::from_fn(|_| Histogram::new()),
        }));
        self.enabled.store(true, Ordering::Release);
    }

    fn finish(&self) -> Option<Box<Capture>> {
        self.enabled.store(false, Ordering::Release);
        self.capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn record(&self, started_at: Instant, operation: impl FnOnce(&mut [Histogram; 3])) {
        let mut active = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(capture) = active.as_mut()
            && started_at >= capture.started_at
        {
            // Work started before the current capture (including an old in-flight
            // job returning after stop/restart) must not be counted.
            operation(&mut capture.histograms);
        }
    }

    pub(super) fn record_cadence(
        &self,
        started_at: Instant,
        coordinator: Duration,
        work: Duration,
    ) {
        self.record(started_at, |histograms| {
            histograms[0].record(coordinator);
            histograms[1].record(work);
        });
    }

    pub(super) fn record_async_job(&self, started_at: Instant, work: Duration) {
        self.record(started_at, |histograms| histograms[2].record(work));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DebugProfiler, DebugTimings, QuantileBucket, StartDebugProfileError, StopDebugProfileError,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn profile_lifecycle_enforces_state_and_reports_measurements() -> Result<(), String> {
        let profiler = DebugProfiler::new();
        let start = Instant::now();

        assert_eq!(
            profiler.stop_at(42, start, None),
            Err(StopDebugProfileError::NotRunning)
        );
        assert_eq!(profiler.start_at(42, start, None), Ok(()));
        assert_eq!(
            profiler.start_at(100, start + Duration::from_secs(1), None),
            Err(StartDebugProfileError::AlreadyRunning)
        );

        let result = profiler
            .stop_at(62, start + Duration::from_secs(2), None)
            .map_err(|error| format!("{error:?}"))?;

        assert_eq!(result.duration, Duration::from_secs(2));
        assert_eq!(result.ticks, 20);
        assert_eq!(result.ticks_per_second(), 10.0);
        assert_eq!(result.command_result(), 10);
        assert_eq!(
            profiler.stop_at(62, start + Duration::from_secs(2), None),
            Err(StopDebugProfileError::NotRunning)
        );
        assert_eq!(result.timings, [None; 3]);
        Ok(())
    }

    #[test]
    fn timing_capture_is_bounded_and_ignores_pre_session_work() -> Result<(), String> {
        let profiler = DebugProfiler::new();
        let timings = DebugTimings::default();
        let old_job = Instant::now();
        let start = old_job + Duration::from_secs(1);
        assert!(!timings.enabled());
        assert_eq!(profiler.start_at(0, start, Some(&timings)), Ok(()));
        assert!(timings.enabled());

        timings.record_async_job(old_job, Duration::from_secs(10));
        for _ in 0..99 {
            timings.record_cadence(
                start,
                Duration::from_micros(1_500),
                Duration::from_millis(12),
            );
        }
        timings.record_cadence(start, Duration::from_millis(50), Duration::from_millis(500));
        timings.record_async_job(start, Duration::from_millis(300));
        let result = profiler
            .stop_at(100, start + Duration::from_secs(5), Some(&timings))
            .map_err(|error| format!("{error:?}"))?;
        assert!(!timings.enabled());

        let [Some(coordinator), Some(work), Some(async_job)] = result.timings else {
            return Err("expected each timing series to have observations".into());
        };
        assert_eq!(coordinator.samples, 100);
        assert_eq!(coordinator.p50, QuantileBucket::BelowMillis(2));
        assert_eq!(work.p95, QuantileBucket::BelowMillis(13));
        assert_eq!(work.p99, QuantileBucket::BelowMillis(13));
        assert_eq!(work.max, Duration::from_millis(500));
        assert_eq!(async_job.samples, 1);
        assert_eq!(async_job.p95, QuantileBucket::Overflow);
        assert_eq!(async_job.max, Duration::from_millis(300));

        let next = start + Duration::from_secs(6);
        assert_eq!(profiler.start_at(100, next, Some(&timings)), Ok(()));
        timings.record_async_job(start, Duration::from_secs(10));
        let result = profiler
            .stop_at(100, next + Duration::from_secs(1), Some(&timings))
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(result.timings, [None; 3]);
        Ok(())
    }
}

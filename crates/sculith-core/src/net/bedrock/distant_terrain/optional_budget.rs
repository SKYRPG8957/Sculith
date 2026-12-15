//! Load shedding for the optional distant-terrain survey only.
//!
//! Quotas count started work across all worlds in one worker pass. They do
//! not govern gameplay, packets that tear down old previews, or cache reads.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Tier {
    Full,
    Limited,
    #[default]
    Paused,
}

#[derive(Clone, Copy)]
pub struct TickSample {
    pub completed: u32,
    pub average_ns: i64,
    pub peak_ns: i64,
    pub period_ns: i64,
    pub sprinting: bool,
}

#[derive(Default)]
pub struct OptionalBudget {
    tier: Tier,
    last_tick: Option<u32>,
    hot: u8,
    healthy: u8,
}

impl OptionalBudget {
    pub fn observe(&mut self, sample: TickSample) -> SurveyPass {
        let fresh = self.last_tick.is_none_or(|last| sample.completed > last);
        self.last_tick = Some(sample.completed);
        let target = i128::from(sample.period_ns);
        let average = i128::from(sample.average_ns) * 100;
        let peak = i128::from(sample.peak_ns) * 100;
        if !fresh
            || sample.completed < 2
            || sample.sprinting
            || target <= 0
            || average <= 0
            || peak <= 0
            || average >= target * 105
            || peak >= target * 150
        {
            self.tier = Tier::Paused;
            self.hot = 0;
            self.healthy = 0;
        } else if average >= target * 85 || peak >= target * 100 {
            self.healthy = 0;
            match self.tier {
                Tier::Full => {
                    self.tier = Tier::Limited;
                    self.hot = 1;
                }
                Tier::Limited => {
                    self.hot = self.hot.saturating_add(1);
                    if self.hot >= 3 {
                        self.tier = Tier::Paused;
                        self.hot = 0;
                    }
                }
                Tier::Paused => {}
            }
        } else if average <= target * 70 && peak <= target * 75 {
            self.hot = 0;
            self.healthy = self.healthy.saturating_add(1);
            match self.tier {
                Tier::Paused if self.healthy >= 4 => {
                    self.tier = Tier::Limited;
                    self.healthy = 0;
                }
                Tier::Limited if self.healthy >= 8 => {
                    self.tier = Tier::Full;
                    self.healthy = 0;
                }
                Tier::Paused | Tier::Limited | Tier::Full => {}
            }
        } else {
            self.hot = 0;
            self.healthy = 0;
        }
        SurveyPass::new(self.tier)
    }
}

/// Peak of up to eight slots known to have been written by the ticker.
/// The next write may have advanced the counter before committing its slot;
/// deliberately exclude that newest slot from the read.
pub fn previous_peak(completed: u32, times: &[i64; 100]) -> i64 {
    (1..completed.min(9))
        .map(|offset| times[((completed - 1 - offset) % 100) as usize])
        .max()
        .unwrap_or_default()
}

#[derive(Debug, Eq, PartialEq)]
pub struct SurveyPass {
    refreshes: u8,
    full: bool,
    decoded_chunks: u8,
    loaded_summaries: u8,
}

impl SurveyPass {
    const fn new(tier: Tier) -> Self {
        let (refreshes, decoded_chunks, loaded_summaries) = match tier {
            Tier::Full => (32, 12, 12),
            Tier::Limited => (8, 4, 4),
            Tier::Paused => (0, 0, 0),
        };
        Self {
            refreshes,
            full: matches!(tier, Tier::Full),
            decoded_chunks,
            loaded_summaries,
        }
    }

    pub const fn allows_prefetch(&self) -> bool {
        self.full && self.refreshes != 0 && self.decoded_chunks != 0
    }

    pub const fn can_check_saved(&self) -> bool {
        self.refreshes != 0 || self.decoded_chunks != 0
    }

    pub const fn take_refresh(&mut self) -> bool {
        take(&mut self.refreshes)
    }

    pub const fn take_decode(&mut self) -> bool {
        take(&mut self.decoded_chunks)
    }

    pub const fn summary_slots(&self) -> usize {
        self.loaded_summaries as usize
    }

    pub const fn take_summary(&mut self) -> bool {
        take(&mut self.loaded_summaries)
    }
}

const fn take(left: &mut u8) -> bool {
    if *left == 0 {
        return false;
    }
    *left -= 1;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: i64 = 50_000_000;
    const fn sample(tick: u32, average_ms: i64, peak_ms: i64) -> TickSample {
        TickSample {
            completed: tick,
            average_ns: average_ms * 1_000_000,
            peak_ns: peak_ms * 1_000_000,
            period_ns: PERIOD,
            sprinting: false,
        }
    }

    fn full(governor: &mut OptionalBudget) {
        for tick in 2..14 {
            governor.observe(sample(tick, 25, 30));
        }
        assert_eq!(governor.tier, Tier::Full);
    }

    #[test]
    fn speculation_requires_full_headroom_and_unused_refresh_and_decode_slots() {
        assert!(!SurveyPass::new(Tier::Limited).allows_prefetch());
        assert!(!SurveyPass::new(Tier::Paused).allows_prefetch());
        let mut pass = SurveyPass::new(Tier::Full);
        assert!(pass.allows_prefetch());
        while pass.take_refresh() {}
        assert!(!pass.allows_prefetch());
        let mut pass = SurveyPass::new(Tier::Full);
        while pass.take_decode() {}
        assert!(!pass.allows_prefetch());
    }

    #[test]
    fn one_spike_pauses_between_worker_polls_and_recovery_is_staged() {
        let mut governor = OptionalBudget::default();
        full(&mut governor);
        assert_eq!(
            governor.observe(sample(14, 24, 80)),
            SurveyPass::new(Tier::Paused)
        );
        for tick in 15..18 {
            assert_eq!(
                governor.observe(sample(tick, 26, 35)),
                SurveyPass::new(Tier::Paused)
            );
        }
        assert_eq!(
            governor.observe(sample(18, 26, 35)),
            SurveyPass::new(Tier::Limited)
        );
        for tick in 19..26 {
            assert_eq!(
                governor.observe(sample(tick, 26, 35)),
                SurveyPass::new(Tier::Limited)
            );
        }
        assert_eq!(
            governor.observe(sample(26, 26, 35)),
            SurveyPass::new(Tier::Full)
        );
    }

    #[test]
    fn moderate_load_throttles_before_pause_and_deadband_does_not_flap() {
        let mut governor = OptionalBudget::default();
        full(&mut governor);
        assert_eq!(
            governor.observe(sample(14, 43, 49)),
            SurveyPass::new(Tier::Limited)
        );
        assert_eq!(
            governor.observe(sample(15, 43, 49)),
            SurveyPass::new(Tier::Limited)
        );
        // Neither a sustained hot sequence nor sustained headroom.
        for tick in 16..32 {
            assert_eq!(
                governor.observe(sample(tick, 38, 46)),
                SurveyPass::new(Tier::Limited)
            );
        }
        for tick in 32..34 {
            assert_eq!(
                governor.observe(sample(tick, 43, 49)),
                SurveyPass::new(Tier::Limited)
            );
        }
        assert_eq!(
            governor.observe(sample(34, 43, 49)),
            SurveyPass::new(Tier::Paused)
        );
    }

    #[test]
    fn frozen_samples_and_sprint_do_not_refill_maintenance_work() {
        let mut governor = OptionalBudget::default();
        full(&mut governor);
        assert_eq!(
            governor.observe(sample(13, 20, 20)),
            SurveyPass::new(Tier::Paused)
        );
        assert_eq!(
            governor.observe(TickSample {
                sprinting: true,
                ..sample(14, 20, 20)
            }),
            SurveyPass::new(Tier::Paused)
        );
        assert_eq!(
            governor.observe(TickSample {
                period_ns: 25_000_000,
                ..sample(15, 26, 30)
            }),
            SurveyPass::new(Tier::Paused)
        );
    }

    #[test]
    fn configured_period_is_used_instead_of_hardcoded_twenty_tps_threshold() {
        let mut standard = OptionalBudget::default();
        let mut faster = OptionalBudget::default();
        full(&mut standard);
        full(&mut faster);
        assert_eq!(
            standard.observe(sample(14, 27, 35)),
            SurveyPass::new(Tier::Full)
        );
        assert_eq!(
            faster.observe(TickSample {
                period_ns: 25_000_000,
                ..sample(14, 27, 35)
            }),
            SurveyPass::new(Tier::Paused)
        );
    }

    #[test]
    fn pass_quotas_are_not_replenished_for_subsequent_consumers() {
        let mut quota = SurveyPass::new(Tier::Limited);
        assert_eq!((0..9).filter(|_| quota.take_refresh()).count(), 8);
        assert_eq!((0..9).filter(|_| quota.take_decode()).count(), 4);
        assert_eq!((0..9).filter(|_| quota.take_summary()).count(), 4);
        assert!(!quota.can_check_saved());
        assert_eq!(quota.summary_slots(), 0);
        let mut paused = SurveyPass::new(Tier::Paused);
        assert!(!paused.take_refresh());
        assert!(!paused.take_decode());
        assert!(!paused.take_summary());
    }

    #[test]
    fn recent_peak_wraps_the_ring_and_skips_potentially_unwritten_slot() {
        let mut times = [10_000_000; 100];
        times[97] = 81_000_000;
        times[3] = 99_000_000;
        assert_eq!(previous_peak(104, &times), 81_000_000);
        assert_eq!(previous_peak(107, &times), 99_000_000);
        assert_eq!(previous_peak(1, &times), 0);
        assert_eq!(previous_peak(0, &times), 0);
    }
}

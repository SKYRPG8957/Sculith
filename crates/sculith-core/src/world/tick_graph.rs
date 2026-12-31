//! Runs a list of ticks on several threads while chosen ones keep their list order.

use std::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Collects ticks in list order, each with the earlier ones it has to wait for.
#[derive(Default)]
pub(super) struct GraphBuilder {
    ticks: Vec<Tick>,
    /// Pairs of an earlier tick and one waiting for it.
    waits: Vec<(u32, u32)>,
    /// Last tick that ran alone.
    alone: Option<u32>,
}

struct Tick {
    cost: u64,
    /// Cost of the longest chain of waiting ticks that ends here.
    chain: u64,
    /// Newest tick that waits for this one.
    last_waiting: Option<u32>,
}

impl GraphBuilder {
    /// Adds the next tick of the list.
    pub(super) fn push(&mut self, cost: u64) -> u32 {
        let index = self.ticks.len() as u32;
        self.ticks.push(Tick {
            cost,
            chain: cost,
            last_waiting: None,
        });
        if let Some(alone) = self.alone {
            self.wait_for(alone);
        }
        index
    }

    /// Adds a tick that runs after all earlier ones and before all later ones.
    pub(super) fn push_alone(&mut self, cost: u64) -> u32 {
        let first = self.alone.unwrap_or(0);
        let index = self.push(cost);
        for earlier in first..index {
            self.wait_for(earlier);
        }
        self.alone = Some(index);
        index
    }

    /// Makes the newest tick wait for `earlier`. Repeats and the tick itself are ignored.
    pub(super) fn wait_for(&mut self, earlier: u32) {
        let newest = self.ticks.len() as u32 - 1;
        let awaited = &mut self.ticks[earlier as usize];
        if earlier == newest || awaited.last_waiting == Some(newest) {
            return;
        }
        awaited.last_waiting = Some(newest);
        let chain = awaited.chain;
        let tick = &mut self.ticks[newest as usize];
        tick.chain = tick.chain.max(chain + tick.cost);
        self.waits.push((earlier, newest));
    }

    pub(super) fn finish(self) -> TickGraph {
        let count = self.ticks.len();
        let mut awaited = vec![0; count];
        // Counted two places ahead and summed, `starts[i + 1]` is where the range of `i` starts.
        // Filling the range moves it to the end, where the next one starts.
        let mut starts = vec![0; count + 2];
        for &(earlier, later) in &self.waits {
            awaited[later as usize] += 1;
            starts[earlier as usize + 2] += 1;
        }
        for index in 2..starts.len() {
            starts[index] += starts[index - 1];
        }
        let mut waiting = vec![0; self.waits.len()];
        for &(earlier, later) in &self.waits {
            let next = &mut starts[earlier as usize + 1];
            waiting[*next] = later;
            *next += 1;
        }
        TickGraph {
            free: (0..count as u32)
                .filter(|&index| awaited[index as usize] == 0)
                .collect(),
            awaited: awaited.into_iter().map(AtomicU32::new).collect(),
            starts,
            waiting,
            cost: self.ticks.iter().map(|tick| tick.cost).sum(),
            longest_chain: self.ticks.iter().map(|tick| tick.chain).max().unwrap_or(0),
            spent: AtomicU64::new(0),
        }
    }
}

pub(super) struct TickGraph {
    /// Ticks that wait for no other.
    free: Vec<u32>,
    /// Unfinished ticks each one still waits for.
    awaited: Vec<AtomicU32>,
    /// The ticks waiting for tick `i` are `waiting[starts[i]..starts[i + 1]]`.
    starts: Vec<usize>,
    waiting: Vec<u32>,
    cost: u64,
    longest_chain: u64,
    /// Nanoseconds spent in ticks so far.
    spent: AtomicU64,
}

impl TickGraph {
    /// Whether enough can run at the same time to pay for planning and handing out work.
    pub(super) const fn is_worth_running(&self) -> bool {
        self.longest_chain * 4 <= self.cost * 3
    }

    /// Whether `later` waits for `earlier`, directly or through ticks in between.
    #[cfg(test)]
    pub(super) fn keeps_order(&self, earlier: usize, later: usize) -> bool {
        let mut reached = vec![false; self.awaited.len()];
        reached[earlier] = true;
        for index in earlier..later {
            if reached[index] {
                for &next in &self.waiting[self.starts[index]..self.starts[index + 1]] {
                    reached[next as usize] = true;
                }
            }
        }
        reached[later]
    }

    /// Calls `tick` once for every tick, after the calls for those it waits for. Returns how long
    /// the calls took altogether. Consumes the graph because running uses up its counts.
    pub(super) fn run(self, tick: impl Fn(usize) + Sync) -> Duration {
        let (graph, tick) = (&self, &tick);
        // First come, first served keeps close to list order, so long chains start early.
        rayon::scope_fifo(|scope| {
            for &index in &graph.free {
                scope.spawn_fifo(move |scope| graph.run_from(scope, index, tick));
            }
        });
        Duration::from_nanos(self.spent.into_inner())
    }

    /// Runs `index`, then stays on one of the ticks that waited for it.
    fn run_from<'scope>(
        &'scope self,
        scope: &rayon::ScopeFifo<'scope>,
        mut index: u32,
        tick: &'scope (impl Fn(usize) + Sync),
    ) {
        let started = Instant::now();
        loop {
            tick(index as usize);
            let mut next = None;
            let range = self.starts[index as usize]..self.starts[index as usize + 1];
            for &later in &self.waiting[range] {
                // Pairs with itself: the last tick to finish sees what the others wrote.
                if self.awaited[later as usize].fetch_sub(1, Ordering::AcqRel) != 1 {
                    continue;
                }
                if next.is_none() {
                    next = Some(later);
                } else {
                    scope.spawn_fifo(move |scope| self.run_from(scope, later, tick));
                }
            }
            let Some(later) = next else {
                break;
            };
            index = later;
        }
        let spent = started.elapsed().as_nanos() as u64;
        self.spent.fetch_add(spent, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Start and end of every call to the tick closure, in the order they happened.
    fn trace(graph: TickGraph) -> Vec<(usize, bool)> {
        let events = Mutex::new(Vec::new());
        let record = |index, end| {
            events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((index, end));
        };
        graph.run(|index| {
            record(index, false);
            std::thread::yield_now();
            record(index, true);
        });
        events
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn every_tick_runs_once_and_after_those_it_waits_for() {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        let mut random = StdRng::seed_from_u64(3);
        for round in 0..50 {
            let count = random.random_range(1..200);
            let mut builder = GraphBuilder::default();
            let mut waits = Vec::new();
            for later in 0..count {
                if round % 2 == 1 && random.random_range(0..20) == 0 {
                    builder.push_alone(1);
                    waits.extend((0..later).map(|earlier| (earlier, later)));
                    waits.extend((later + 1..count).map(|after| (later, after)));
                    continue;
                }
                builder.push(1);
                for _ in 0..random.random_range(0..4) {
                    let earlier = random.random_range(0..=later);
                    builder.wait_for(earlier);
                    if earlier != later {
                        waits.push((earlier, later));
                    }
                }
            }
            let events = trace(builder.finish());
            assert_eq!(events.len(), 2 * count as usize);
            let mut positions = vec![[usize::MAX; 2]; count as usize];
            for (position, (index, end)) in events.into_iter().enumerate() {
                assert_eq!(positions[index][usize::from(end)], usize::MAX);
                positions[index][usize::from(end)] = position;
            }
            for (earlier, later) in waits {
                assert!(positions[earlier as usize][1] < positions[later as usize][0]);
            }
        }
    }

    #[test]
    fn ticks_without_waits_run_at_the_same_time() -> Result<(), rayon::ThreadPoolBuildError> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        let mut builder = GraphBuilder::default();
        for _ in 0..2 {
            builder.push(1);
        }
        let (started, met) = (AtomicU32::new(0), AtomicU32::new(0));
        pool.install(|| {
            builder.finish().run(|_| {
                started.fetch_add(1, Ordering::Relaxed);
                let deadline = Instant::now() + Duration::from_secs(5);
                while started.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                met.fetch_add(started.load(Ordering::Relaxed) / 2, Ordering::Relaxed);
            });
        });
        assert_eq!(met.into_inner(), 2);
        Ok(())
    }

    #[test]
    fn runs_tell_how_long_their_ticks_took_altogether() {
        const TICK: Duration = Duration::from_millis(2);
        let mut builder = GraphBuilder::default();
        for index in 0..12 {
            builder.push(1);
            if index > 6 {
                builder.wait_for(index - 5);
            }
        }
        let spent = builder.finish().run(|_| std::thread::sleep(TICK));
        assert!(spent >= 12 * TICK, "{spent:?}");
    }

    #[test]
    fn graphs_are_worth_running_when_a_quarter_can_overlap() {
        let chained = |free: usize, chain: usize| {
            let mut builder = GraphBuilder::default();
            for _ in 0..free {
                builder.push(1);
            }
            for link in 0..chain {
                let index = builder.push(1);
                if link > 0 {
                    builder.wait_for(index - 1);
                }
            }
            builder.finish().is_worth_running()
        };
        assert!(chained(16, 48));
        assert!(!chained(16, 49));
        assert!(!chained(0, 64));

        // One long tick outweighs many short ones.
        let mut builder = GraphBuilder::default();
        builder.push(100);
        for _ in 0..30 {
            builder.push(1);
        }
        assert!(!builder.finish().is_worth_running());
    }
}

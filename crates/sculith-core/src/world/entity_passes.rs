use std::time::{Duration, Instant};

use rayon::prelude::*;

// A chunk lookup is cheaper than queuing work for a second worker in
// small worlds. Keep the filter stable: its order assigns entity tick IDs.
const LOCAL_SELECTION: usize = 4096;

pub(super) fn select<'a, T: Sync, U: Send>(
    rows: &'a [T],
    choose: impl Fn(&'a T) -> Option<U> + Sync + Send,
) -> Vec<U> {
    if rows.len() <= LOCAL_SELECTION {
        rows.iter().filter_map(choose).collect()
    } else {
        rows.par_iter().filter_map(choose).collect()
    }
}

// Finish cheap passes locally instead of waiting for the slowest worker.
// A real pairing, mount or packet hook can make the same roster expensive.
const LOCAL_TIME: Duration = Duration::from_micros(750);

#[derive(Default)]
struct TailCost {
    previous_expensive: bool,
}

impl TailCost {
    fn should_share(&mut self, elapsed: Duration, sampled: usize, remaining: usize) -> bool {
        // A first pairing, lazy visibility cache or preemption can dominate a
        // single sample. Only split when the next independent sample agrees.
        let expensive = elapsed >= LOCAL_TIME
            || (sampled >= 8
                && elapsed.as_nanos() * remaining as u128
                    >= LOCAL_TIME.as_nanos() * sampled as u128);
        std::mem::replace(&mut self.previous_expensive, expensive) && expensive
    }
}

pub(super) fn visit<T: Send>(rows: &mut [T], apply: impl Fn(usize, &mut T) + Sync) {
    let total = rows.len();
    let mut cost = TailCost::default();
    let mut start = Instant::now();
    let mut offset = 0;
    visit_until(rows, apply, |done| {
        let now = Instant::now();
        let elapsed = now.duration_since(start);
        let sampled = done - offset;
        start = now;
        offset = done;
        cost.should_share(elapsed, sampled, total - done)
    });
}

fn visit_until<T: Send>(
    rows: &mut [T],
    apply: impl Fn(usize, &mut T) + Sync,
    mut share: impl FnMut(usize) -> bool,
) {
    let mut offset = 0;
    while offset < rows.len() {
        // Recheck immediately after the first callback, then amortize clock reads.
        let count = (offset + 1).min(32).min(rows.len() - offset);
        for (index, row) in rows[offset..offset + count].iter_mut().enumerate() {
            apply(offset + index, row);
        }
        offset += count;
        if offset < rows.len() && share(offset) {
            // Avoid splitting short, cheap runs into individual work items.
            // Leave at least four potential tasks per worker on a smaller tail.
            let tail = &mut rows[offset..];
            let grain = (tail.len() / rayon::current_num_threads() / 4).clamp(1, 16);
            tail.par_iter_mut()
                .with_min_len(grain)
                .enumerate()
                .for_each(|(index, row)| apply(offset + index, row));
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_keeps_tick_order_and_visits_each_candidate_once()
    -> Result<(), rayon::ThreadPoolBuildError> {
        use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        pool.install(|| {
            for count in [
                0,
                1,
                LOCAL_SELECTION,
                LOCAL_SELECTION + 1,
                2 * LOCAL_SELECTION,
            ] {
                let owner = std::thread::current().id();
                let rows: Vec<_> = (0..count).map(|id| (id, AtomicU32::new(0))).collect();
                let chosen = select(&rows, |(id, visits)| {
                    if count <= LOCAL_SELECTION {
                        assert_eq!(std::thread::current().id(), owner);
                    }
                    visits.fetch_add(1, Relaxed);
                    (id % 3 == 1).then_some(id)
                });
                assert!(chosen.into_iter().copied().eq((1..count).step_by(3)));
                assert!(rows.iter().all(|(_, visits)| visits.load(Relaxed) == 1));
            }
        });
        Ok(())
    }

    #[test]
    fn isolated_stalls_do_not_split_the_tail_of_a_cheap_pass() {
        let mut cost = TailCost::default();
        assert!(!cost.should_share(Duration::from_millis(3), 1, 2047));
        assert!(!cost.should_share(Duration::from_micros(1), 2, 2045));
        assert!(!cost.should_share(Duration::from_micros(15), 32, 2013));
        assert!(!cost.should_share(Duration::from_micros(4), 32, 1981));
        assert!(!cost.should_share(Duration::from_micros(22), 32, 1949));
        assert!(cost.should_share(Duration::from_micros(21), 32, 1917));

        let mut hooks = TailCost::default();
        assert!(!hooks.should_share(LOCAL_TIME, 1, 100));
        assert!(hooks.should_share(LOCAL_TIME, 2, 98));
    }

    #[test]
    fn a_short_pass_stays_on_its_caller() {
        let caller = std::thread::current().id();
        let mut owners = vec![None; 257];
        visit_until(
            &mut owners,
            |_, owner| *owner = Some(std::thread::current().id()),
            |_| false,
        );
        assert!(owners.iter().all(|owner| *owner == Some(caller)));
    }

    #[test]
    fn sharing_keeps_movement_indices_and_visits_the_tail_once()
    -> Result<(), rayon::ThreadPoolBuildError> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        pool.install(|| {
            for count in [0, 1, 2, 31, 32, 33, 65, 129, 517] {
                for split_after in [1, 2, 6, 9, usize::MAX] {
                    let mut rows = vec![(0, false); count];
                    let mut checks = 0;
                    visit_until(
                        &mut rows,
                        |index, row| {
                            row.0 += 1;
                            row.1 = index % 3 == 0;
                        },
                        |_| {
                            checks += 1;
                            checks == split_after
                        },
                    );
                    visit(&mut rows, |index, row| {
                        assert_eq!(*row, (1, index % 3 == 0));
                        if !row.1 {
                            row.0 += 1;
                        }
                    });
                    for (index, &(visits, _)) in rows.iter().enumerate() {
                        assert_eq!(visits, if index % 3 == 0 { 1 } else { 2 });
                    }
                }
            }
        });
        Ok(())
    }
}

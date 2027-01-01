use std::time::{Duration, Instant};

use rayon::prelude::*;

// Starting three parallel traversals on every tick makes even an idle tracker
// wait for the slowest worker at each barrier. Finish cheap passes locally.
// A real pairing or a packet hook can make the same roster expensive, so use
// work observed in this pass rather than the number or kind of entities.
const LOCAL_TIME: Duration = Duration::from_micros(750);

pub(super) fn visit<T: Send>(rows: &mut [T], apply: impl Fn(usize, &mut T) + Sync) {
    let start = Instant::now();
    let total = rows.len();
    visit_until(rows, apply, |done| {
        let spent = start.elapsed();
        // If a sample already predicts a long tail, start sharing it without
        // paying the entire local budget first.
        spent >= LOCAL_TIME
            || (done >= 32
                && spent.as_nanos() * (total - done) as u128
                    >= LOCAL_TIME.as_nanos() * done as u128)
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
            rows[offset..]
                .par_iter_mut()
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

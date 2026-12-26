//! Bound resident readers independently of the number of distant players.
use super::region::Grid;

pub(super) const REGION_LIMIT: usize = 32;
const NEAREST: usize = 24;

type Request = (Grid, i32);

#[derive(Default)]
pub(super) struct Rotation {
    used: bool,
    closest: Option<(i32, Grid)>,
    all: Option<(i32, Grid)>,
}

impl Rotation {
    pub(super) const fn used(&self) -> bool {
        self.used
    }

    /// Keep the closest regions stable. Give half of the remaining slots
    /// to the next distance tier and advance the rest through *every* tier.
    /// A cursor is a coordinate, not an index that shifts when a viewer exits.
    pub(super) fn select(
        &mut self,
        mut requests: Vec<Request>,
        hold: impl Fn(Grid) -> bool,
    ) -> Vec<Request> {
        requests.sort_unstable_by_key(|&(coord, distance)| (distance, coord));
        if requests.len() <= REGION_LIMIT {
            return requests;
        }
        self.used = true;
        let (near, rest) = requests.split_at(NEAREST);
        let mut selected = Vec::with_capacity(REGION_LIMIT);
        selected.extend_from_slice(near);
        selected.extend(
            rest.iter()
                .copied()
                .filter(|&(key, _)| hold(key))
                .take(REGION_LIMIT - NEAREST),
        );
        let closest = rest.partition_point(|&(_, distance)| distance == rest[0].1);
        let free = REGION_LIMIT - selected.len();
        if closest < rest.len() {
            Self::take(&mut self.closest, &rest[..closest], &mut selected, free / 2);
        }
        let remaining = REGION_LIMIT - selected.len();
        Self::take(&mut self.all, rest, &mut selected, remaining);
        selected
    }

    fn take(
        cursor: &mut Option<(i32, Grid)>,
        pool: &[Request],
        selected: &mut Vec<Request>,
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        let target = selected.len() + count;
        let index = cursor.map_or(0, |last| pool.partition_point(|&(p, d)| (d, p) <= last));
        for &(pos, d) in pool[index..].iter().chain(&pool[..index]) {
            let entry = (pos, d);
            if !selected[NEAREST..].contains(&entry) {
                selected.push(entry);
                *cursor = Some((d, pos));
                if selected.len() == target {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn holds_active_scans_without_starving_other_tiers() {
        let requests: Vec<_> = (0..100).rev().map(|x| ((x, -x), x / 40)).collect();
        let mut turns = Rotation::default();
        let current = turns.select(requests.clone(), |_| false);
        assert!(current.iter().all(|&(_, distance)| distance == 0));
        let frozen = turns.select(requests.clone(), |p| current.iter().any(|&(k, _)| k == p));
        assert_eq!(current, frozen);
        let scanning = current[NEAREST].0;
        let mut served = BTreeSet::new();
        for _ in 0..20 {
            let active = turns.select(requests.clone(), |pos| pos == scanning);
            let unique: BTreeSet<_> = active.iter().map(|&(key, _)| key).collect();
            assert_eq!(unique.len(), REGION_LIMIT);
            assert!(unique.contains(&scanning));
            assert!(active[..NEAREST].iter().all(|&(_, d)| d == 0));
            served.extend(unique);
        }
        assert_eq!(served.len(), requests.len());

        // Dropping a view must release its scan even when the file is busy.
        let remaining: Vec<_> = requests
            .into_iter()
            .filter(|&(p, _)| p != scanning)
            .take(12)
            .collect();
        let selected = turns.select(remaining.clone(), |_| true);
        assert_eq!(selected.len(), remaining.len());
        assert!(selected.iter().all(|r| remaining.contains(r)));
    }
}

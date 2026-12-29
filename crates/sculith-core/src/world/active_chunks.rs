use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::chunk_view_lut::{
    MAX_CHEBYSHEV_RADIUS, get_chebyshev_ring, get_chebyshev_square,
};
use sculith_util::math::vector2::Vector2;
use uuid::Uuid;

use super::tick_regions::TickRegions;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ActivePlayerArea {
    pub center: Vector2<i32>,
    pub simulation_distance: i32,
}

#[derive(Default)]
pub(super) struct ActiveChunkTracker {
    pub players: FxHashMap<Uuid, ActivePlayerArea>,
    pub loaded_active_chunks: FxHashSet<Vector2<i32>>,
    pub tick_regions: TickRegions,
    pub newly_inactive: Vec<Vector2<i32>>,
    watcher_counts: FxHashMap<Vector2<i32>, u32>,
    forced_chunks: FxHashSet<Vector2<i32>>,
    pending_force_watches: FxHashSet<Vector2<i32>>,
}

impl ActiveChunkTracker {
    fn add_chunk(&mut self, pos: Vector2<i32>, newly_active: &mut Vec<Vector2<i32>>) {
        let count = self.watcher_counts.entry(pos).or_default();
        *count += 1;
        if *count == 1 {
            newly_active.push(pos);
        }
    }

    fn remove_chunk(&mut self, pos: Vector2<i32>) {
        let Some(count) = self.watcher_counts.get_mut(&pos) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.watcher_counts.remove(&pos);
            self.loaded_active_chunks.remove(&pos);
            self.newly_inactive.push(pos);
        }
    }

    fn apply_membership_changes(
        &mut self,
        active_chunks: &mut Arc<FxHashSet<Vector2<i32>>>,
        added: &[Vector2<i32>],
        removed_from: usize,
    ) {
        let removed = &self.newly_inactive[removed_from..];
        if added.is_empty() && removed.is_empty() {
            return;
        }
        // Readers can retain the old set while this update applies all its changes.
        let active = Arc::make_mut(active_chunks);
        for pos in removed {
            active.remove(pos);
        }
        active.extend(added.iter().copied());
        self.tick_regions.membership_changed(added, removed);
    }

    fn add_area(&mut self, area: ActivePlayerArea, newly_active: &mut Vec<Vector2<i32>>) {
        let offsets = get_chebyshev_square(area.simulation_distance.max(0) as u8);
        for &(dx, dz) in offsets {
            self.add_chunk(area.center.add_raw(dx as i32, dz as i32), newly_active);
        }
    }

    fn remove_area(&mut self, area: ActivePlayerArea) {
        let offsets = get_chebyshev_square(area.simulation_distance.max(0) as u8);
        for &(dx, dz) in offsets {
            self.remove_chunk(area.center.add_raw(dx as i32, dz as i32));
        }
    }

    pub fn update_player(
        &mut self,
        id: Uuid,
        area: ActivePlayerArea,
        active_chunks: &mut Arc<FxHashSet<Vector2<i32>>>,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        let added_from = newly_active.len();
        let removed_from = self.newly_inactive.len();
        let previous = self.players.insert(id, area);
        match previous {
            None => self.add_area(area, newly_active),
            Some(previous) if previous != area => {
                let radius = area.simulation_distance;
                let (prev_offsets, curr_offsets) = if previous.simulation_distance == radius
                    && (0..=i32::from(MAX_CHEBYSHEV_RADIUS)).contains(&radius)
                    && previous.center.x.abs_diff(area.center.x) <= 1
                    && previous.center.y.abs_diff(area.center.y) <= 1
                {
                    // The interior stays covered during a one-chunk move. The last ring
                    // of the same lookup table keeps the order of the changed columns.
                    let ring = get_chebyshev_ring(radius as u8);
                    (ring, ring)
                } else {
                    (
                        get_chebyshev_square(previous.simulation_distance.max(0) as u8),
                        get_chebyshev_square(radius.max(0) as u8),
                    )
                };
                for &(dx, dz) in prev_offsets {
                    let pos = previous.center.add_raw(dx as i32, dz as i32);
                    if (pos.x - area.center.x).abs() > area.simulation_distance
                        || (pos.y - area.center.y).abs() > area.simulation_distance
                    {
                        self.remove_chunk(pos);
                    }
                }
                for &(dx, dz) in curr_offsets {
                    let pos = area.center.add_raw(dx as i32, dz as i32);
                    if (pos.x - previous.center.x).abs() > previous.simulation_distance
                        || (pos.y - previous.center.y).abs() > previous.simulation_distance
                    {
                        self.add_chunk(pos, newly_active);
                    }
                }
            }
            Some(_) => return,
        }
        self.apply_membership_changes(active_chunks, &newly_active[added_from..], removed_from);
    }

    pub fn remove_player(&mut self, id: Uuid, active_chunks: &mut Arc<FxHashSet<Vector2<i32>>>) {
        if let Some(area) = self.players.remove(&id) {
            let removed_from = self.newly_inactive.len();
            self.remove_area(area);
            self.apply_membership_changes(active_chunks, &[], removed_from);
        }
    }

    pub fn sync_forced_chunks(
        &mut self,
        forced_chunks: &FxHashSet<Vector2<i32>>,
        active_chunks: &mut Arc<FxHashSet<Vector2<i32>>>,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        if &self.forced_chunks == forced_chunks {
            return;
        }
        let added_from = newly_active.len();
        let removed_from = self.newly_inactive.len();
        let removed: Vec<_> = self
            .forced_chunks
            .difference(forced_chunks)
            .copied()
            .collect();
        let added: Vec<_> = forced_chunks
            .difference(&self.forced_chunks)
            .copied()
            .collect();
        // The aggregate ticket owns one actor watch, even inside a player's
        // simulation area. Opposite changes before the next drain cancel out.
        for &pos in removed.iter().chain(&added) {
            if !self.pending_force_watches.insert(pos) {
                self.pending_force_watches.remove(&pos);
            }
        }
        for pos in removed {
            self.remove_chunk(pos);
        }
        for pos in added {
            self.add_chunk(pos, newly_active);
        }
        self.forced_chunks.clone_from(forced_chunks);
        self.apply_membership_changes(active_chunks, &newly_active[added_from..], removed_from);
    }

    pub(super) fn take_force_watches(
        &mut self,
        loaded: impl Fn(&Vector2<i32>) -> bool,
    ) -> (Vec<Vector2<i32>>, Vec<Vector2<i32>>) {
        let mut added = Vec::new();
        let mut removed = Vec::new();
        self.pending_force_watches.retain(|pos| {
            if !self.forced_chunks.contains(pos) {
                removed.push(*pos);
            } else if loaded(pos) {
                added.push(*pos);
            } else {
                // Terrain generation is asynchronous. Activate actors only
                // once they have a resident column to simulate against.
                return true;
            }
            false
        });
        (added, removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, z: i32, simulation_distance: i32) -> ActivePlayerArea {
        ActivePlayerArea {
            center: Vector2::new(x, z),
            simulation_distance,
        }
    }

    #[test]
    fn force_watches_wait_for_terrain_and_cancel_opposite_edits() {
        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut newly_active = Vec::new();
        let pos = Vector2::new(-1, 1);
        let forced = FxHashSet::from_iter([pos]);
        let empty = FxHashSet::default();
        let none = (vec![], vec![]);
        tracker.update_player(Uuid::nil(), area(0, 0, 1), &mut active, &mut newly_active);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        assert_eq!(tracker.take_force_watches(|_| false), none);
        tracker.sync_forced_chunks(&empty, &mut active, &mut newly_active);
        assert_eq!(tracker.take_force_watches(|_| true), none);

        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        assert_eq!(tracker.take_force_watches(|_| false), none);
        assert_eq!(tracker.take_force_watches(|_| true), (vec![pos], vec![]));
        tracker.sync_forced_chunks(&empty, &mut active, &mut newly_active);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        assert_eq!(tracker.take_force_watches(|_| true), none);
        tracker.sync_forced_chunks(&empty, &mut active, &mut newly_active);
        assert_eq!(tracker.take_force_watches(|_| false), (vec![], vec![pos]));
        assert_eq!(tracker.take_force_watches(|_| true), none);
        assert!(active.contains(&pos));
    }

    #[test]
    fn follows_player_boundary_crossing() {
        let id = Uuid::from_u128(1);
        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut newly_active = Vec::new();

        tracker.update_player(id, area(0, 0, 1), &mut active, &mut newly_active);
        assert_eq!(active.len(), 9);
        let before = active.clone();
        newly_active.clear();

        tracker.update_player(id, area(1, 0, 1), &mut active, &mut newly_active);

        assert_eq!(active.len(), 9);
        assert!(!Arc::ptr_eq(&before, &active));
        assert_eq!(newly_active.len(), 3);
        assert!(!active.contains(&Vector2::new(-1, 0)));
        assert!(active.contains(&Vector2::new(2, 0)));
        assert!(before.contains(&Vector2::new(-1, 0)));
        assert!(!before.contains(&Vector2::new(2, 0)));
    }

    #[test]
    fn player_moves_preserve_full_square_change_order() {
        let moving = Uuid::from_u128(1);
        let stationary = Uuid::from_u128(2);
        let square = |area: ActivePlayerArea| {
            get_chebyshev_square(area.simulation_distance as u8)
                .iter()
                .map(move |&(dx, dz)| area.center.add_raw(i32::from(dx), i32::from(dz)))
        };
        let stationary_area = area(4, 4, 1);
        let stationary_chunks: FxHashSet<_> = square(stationary_area).collect();
        let forced = FxHashSet::from_iter([Vector2::new(4, 0), Vector2::new(-5, 0)]);
        let retained: FxHashSet<_> = stationary_chunks.union(&forced).copied().collect();

        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut added = Vec::new();
        let mut previous = area(0, 0, 4);
        tracker.update_player(moving, previous, &mut active, &mut added);
        tracker.update_player(stationary, stationary_area, &mut active, &mut added);
        tracker.sync_forced_chunks(&forced, &mut active, &mut added);

        for next in [
            area(-1, 0, 4),
            area(0, -1, 4),
            area(1, -1, 4),
            area(4, 2, 4),
            area(4, 2, 2),
            area(4, 2, 0),
            area(3, 1, 0),
        ] {
            let old_chunks: FxHashSet<_> = square(previous).collect();
            let new_chunks: FxHashSet<_> = square(next).collect();
            let expected_removed: Vec<_> = square(previous)
                .filter(|pos| !new_chunks.contains(pos) && !retained.contains(pos))
                .collect();
            let expected_added: Vec<_> = square(next)
                .filter(|pos| !old_chunks.contains(pos) && !retained.contains(pos))
                .collect();
            let expected_active: FxHashSet<_> = retained.union(&new_chunks).copied().collect();
            let expected_snapshot: FxHashSet<_> = retained.union(&old_chunks).copied().collect();
            let snapshot = Arc::clone(&active);
            let expected_loaded: FxHashSet<_> =
                snapshot.intersection(&expected_active).copied().collect();
            tracker.loaded_active_chunks = snapshot.as_ref().clone();
            added.clear();
            tracker.newly_inactive.clear();

            tracker.update_player(moving, next, &mut active, &mut added);

            assert_eq!(added, expected_added);
            assert_eq!(tracker.newly_inactive, expected_removed);
            assert_eq!(active.as_ref(), &expected_active);
            assert_eq!(*snapshot, expected_snapshot);
            assert_eq!(tracker.loaded_active_chunks, expected_loaded);
            assert_eq!(tracker.watcher_counts.len(), expected_active.len());
            for pos in expected_active {
                let references = u32::from(new_chunks.contains(&pos))
                    + u32::from(stationary_chunks.contains(&pos))
                    + u32::from(forced.contains(&pos));
                assert_eq!(tracker.watcher_counts.get(&pos), Some(&references));
            }
            previous = next;
        }
    }

    #[test]
    fn removes_chunks_when_player_leaves() {
        let id = Uuid::from_u128(1);
        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut newly_active = Vec::new();

        tracker.update_player(id, area(0, 0, 1), &mut active, &mut newly_active);
        tracker.remove_player(id, &mut active);

        assert!(active.is_empty());
        assert!(tracker.watcher_counts.is_empty());
    }

    #[test]
    fn keeps_overlaps_active_until_both_players_leave() {
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut newly_active = Vec::new();

        tracker.update_player(first, area(0, 0, 1), &mut active, &mut newly_active);
        let snapshot = active.clone();
        tracker.update_player(second, area(-1, 0, 0), &mut active, &mut newly_active);
        tracker.update_player(second, area(1, 0, 0), &mut active, &mut newly_active);
        let forced = FxHashSet::from_iter([Vector2::new(1, 0)]);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        tracker.sync_forced_chunks(&FxHashSet::default(), &mut active, &mut newly_active);
        tracker.remove_player(second, &mut active);
        assert!(Arc::ptr_eq(&snapshot, &active));
        assert!(tracker.newly_inactive.is_empty());

        tracker.update_player(second, area(0, 0, 1), &mut active, &mut newly_active);
        tracker.remove_player(first, &mut active);

        assert_eq!(active.len(), 9);
        assert!(Arc::ptr_eq(&snapshot, &active));
        assert!(tracker.watcher_counts.values().all(|count| *count == 1));

        tracker.remove_player(second, &mut active);
        assert!(active.is_empty());
    }

    #[test]
    fn scheduled_chunks_follow_active_region_merges_and_splits() {
        use sculith_world::level::ScheduledTickStep::Advance;

        let mut tracker = ActiveChunkTracker::default();
        let mut active = Arc::default();
        let mut newly_active = Vec::new();
        let west = Vector2::new(-1, -1);
        let east = Vector2::new(1, 1);
        let bridge = Vector2::new(0, 0);
        let inactive = Vector2::new(4, 4);
        let mut forced = FxHashSet::from_iter([west]);
        let scheduled = vec![west, east, inactive];

        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        for _ in 0..3 {
            tracker
                .tick_regions
                .schedule_ticks(&active, Vec::new(), true);
        }
        forced.insert(east);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        let groups = tracker
            .tick_regions
            .schedule_ticks(&active, scheduled.clone(), true);
        assert_eq!(groups.len(), 3);
        assert!(
            groups
                .iter()
                .any(|group| group.chunks == [west] && matches!(group.step, Advance(Some(3))))
        );
        assert!(
            groups
                .iter()
                .any(|group| group.chunks == [east] && matches!(group.step, Advance(Some(0))))
        );
        assert!(
            groups
                .iter()
                .any(|group| group.chunks == [inactive] && matches!(group.step, Advance(None)))
        );

        forced.insert(bridge);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        let merged = tracker
            .tick_regions
            .schedule_ticks(&active, scheduled.clone(), true);
        assert_eq!(merged.len(), 2);
        assert!(
            merged
                .iter()
                .any(|group| group.chunks == [west, east] && matches!(group.step, Advance(Some(4))))
        );
        assert!(
            merged
                .iter()
                .any(|group| group.chunks == [inactive] && matches!(group.step, Advance(None)))
        );

        forced.remove(&bridge);
        tracker.sync_forced_chunks(&forced, &mut active, &mut newly_active);
        let split = tracker
            .tick_regions
            .schedule_ticks(&active, scheduled, true);
        assert_eq!(split.len(), 3);
        assert!(
            split
                .iter()
                .any(|group| group.chunks == [west] && matches!(group.step, Advance(Some(5))))
        );
        assert!(
            split
                .iter()
                .any(|group| group.chunks == [east] && matches!(group.step, Advance(Some(5))))
        );
        assert!(
            split
                .iter()
                .any(|group| group.chunks == [inactive] && matches!(group.step, Advance(None)))
        );
    }
}

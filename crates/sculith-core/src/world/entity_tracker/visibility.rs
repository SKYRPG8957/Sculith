use std::sync::{Arc, OnceLock};

use sculith_util::{
    math::{vector2::Vector2, vector3::Vector3},
    shard_map::ShardMap,
};
use sculith_world::cylindrical_chunk_iterator::Cylindrical;

const BITS_PER_WORD: usize = u64::BITS as usize;

/// Chunk coverage for one immutable roster, in its original order.
#[derive(Default)]
pub(super) struct ChunkViews {
    // An immutable roster typically sees many entities in a handful of
    // chunks. Reuse masks by reference, without a shared lock or refcount.
    local: [OnceLock<(Vector2<i32>, ChunkView)>; 16],
    overflow: OnceLock<ShardMap<Vector2<i32>, Arc<ChunkView>>>,
}

impl ChunkViews {
    pub(super) fn with_chunk<T>(
        &self,
        chunk: Vector2<i32>,
        mut watches: impl ExactSizeIterator<Item = Cylindrical>,
        visit: impl FnOnce(&ChunkView) -> T,
    ) -> T {
        // A 4 by 4 area has distinct starting slots. Each slot keeps one
        // exact coordinate for this roster, even across worker races.
        let slot = ((chunk.x & 3) | ((chunk.y & 3) << 2)) as usize;
        for i in 0..4 {
            let (key, view) = self.local[(slot + i) & 15]
                .get_or_init(|| (chunk, ChunkView::new(chunk, &mut watches)));
            if *key == chunk {
                return visit(view);
            }
        }
        // A collision means another chunk won each slot. Our iterator is
        // still intact, and no map guard is held across pairing callbacks.
        visit(&self.for_chunk(chunk, watches))
    }

    pub(super) fn for_chunk(
        &self,
        chunk: Vector2<i32>,
        watches: impl ExactSizeIterator<Item = Cylindrical>,
    ) -> Arc<ChunkView> {
        let chunks = self.overflow.get_or_init(ShardMap::default);
        if let Some(view) = chunks.get(&chunk) {
            return Arc::clone(view.value());
        }
        let view = chunks
            .entry(chunk)
            .or_insert_with(|| Arc::new(ChunkView::new(chunk, watches)));
        Arc::clone(&view)
    }
}

pub(super) struct ChunkView {
    watchers: Box<[u64]>,
    all_watched: bool,
}

impl ChunkView {
    fn new(chunk: Vector2<i32>, watches: impl ExactSizeIterator<Item = Cylindrical>) -> Self {
        let mut watchers = vec![0; watches.len().div_ceil(BITS_PER_WORD)];
        let mut all_watched = true;
        for (index, watched) in watches.enumerate() {
            if watched.is_within_distance(chunk.x, chunk.y) {
                watchers[index / BITS_PER_WORD] |= 1 << (index % BITS_PER_WORD);
            } else {
                all_watched = false;
            }
        }
        Self {
            watchers: watchers.into_boxed_slice(),
            all_watched,
        }
    }

    pub(super) const fn all_watched(&self) -> bool {
        self.all_watched
    }

    pub(super) fn watches(&self, index: usize) -> bool {
        self.watchers
            .get(index / BITS_PER_WORD)
            .is_some_and(|word| word & (1 << (index % BITS_PER_WORD)) != 0)
    }
}

/// Horizontal roster bounds and the most restrictive player view distance.
pub(super) struct ViewBounds {
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
    min_view_distance: i32,
}

impl ViewBounds {
    pub(super) fn from_positions(
        mut positions: impl Iterator<Item = (Vector3<f64>, i32)>,
    ) -> Option<Self> {
        let (first, view_distance) = positions.next()?;
        let mut bounds = Self {
            min_x: first.x,
            max_x: first.x,
            min_z: first.z,
            max_z: first.z,
            min_view_distance: view_distance,
        };
        for (point, distance) in std::iter::once((first, view_distance)).chain(positions) {
            if !point.x.is_finite() || !point.z.is_finite() || distance < 0 {
                return None;
            }
            bounds.min_x = bounds.min_x.min(point.x);
            bounds.max_x = bounds.max_x.max(point.x);
            bounds.min_z = bounds.min_z.min(point.z);
            bounds.max_z = bounds.max_z.max(point.z);
            bounds.min_view_distance = bounds.min_view_distance.min(distance);
        }
        Some(bounds)
    }

    pub(super) fn includes_all(&self, pos: Vector3<f64>, tracking_range: u32) -> bool {
        if !pos.x.is_finite() || !pos.z.is_finite() || tracking_range > i32::MAX as u32 / 16 {
            return false;
        }
        // The farthest corner bounds every player's horizontal distance.
        let dx = (self.min_x - pos.x).abs().max((self.max_x - pos.x).abs());
        let dz = (self.min_z - pos.z).abs().max((self.max_z - pos.z).abs());
        let range = f64::from((tracking_range as i32).min(self.min_view_distance) * 16);
        dx.mul_add(dx, dz * dz) <= range * range
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU8;

    use super::*;

    #[test]
    fn exact_masks_survive_negative_slot_collisions_and_roster_changes() {
        let nearby = Vector2::new(-1, -4);
        let other = Vector2::new(31, -4);
        let distance = NonZeroU8::MIN.saturating_add(1);
        let mut players = [Cylindrical::new(nearby, distance); 130];
        players[64] = Cylindrical::new(other, distance);
        let views = ChunkViews::default();
        let check = |chunk: Vector2<i32>, mask: &ChunkView| {
            for (index, watch) in players.iter().enumerate() {
                assert_eq!(
                    mask.watches(index),
                    watch.is_within_distance(chunk.x, chunk.y)
                );
            }
            assert!(!mask.all_watched());
            assert!(!mask.watches(players.len()));
        };
        views.with_chunk(nearby, players.iter().copied(), |mask| check(nearby, mask));
        for x in [3, 7, 11] {
            let chunk = Vector2::new(x, -4);
            views.with_chunk(chunk, players.iter().copied(), |mask| check(chunk, mask));
        }
        assert!(views.overflow.get().is_none());
        views.with_chunk(other, players.iter().copied(), |mask| {
            check(other, mask);
            views.with_chunk(nearby, players.iter().copied(), |cached| {
                check(nearby, cached);
            });
        });
        assert!(views.overflow.get().is_some());
        let moves = std::cell::Cell::new(0);
        for chunk in [other, nearby] {
            let watch = players
                .iter()
                .copied()
                .inspect(|_| moves.set(moves.get() + 1));
            views.with_chunk(chunk, watch, |mask| check(chunk, mask));
        }
        assert_eq!(moves.get(), 0);
        players[64] = players[0];
        assert!(ChunkViews::default().with_chunk(
            nearby,
            players.iter().copied(),
            ChunkView::all_watched
        ));
    }

    #[test]
    fn keeps_roster_indices_across_multiple_words() {
        let views = ChunkViews::default();
        let origin = Vector2::new(0, 0);
        let distant = Vector2::new(32, 0);
        let distance = NonZeroU8::MIN.saturating_add(1);
        let visible = [0, 63, 64, 129];
        let roster = (0..130).map(|index| {
            let center = if visible.contains(&index) {
                origin
            } else {
                distant
            };
            Cylindrical::new(center, distance)
        });
        let mask = views.for_chunk(origin, roster.clone());
        let other_mask = views.for_chunk(distant, roster.clone());
        assert!(!mask.all_watched());
        assert!(!other_mask.all_watched());
        for index in 0..130 {
            assert_eq!(mask.watches(index), visible.contains(&index));
            assert_ne!(mask.watches(index), other_mask.watches(index));
        }
        assert!(!mask.watches(130));
        assert!(!mask.watches(192));
        assert!(Arc::ptr_eq(&mask, &views.for_chunk(origin, roster)));
    }

    #[test]
    fn full_coverage_includes_a_partial_last_word() {
        let origin = Vector2::new(0, 0);
        let distant = Vector2::new(32, 0);
        let distance = NonZeroU8::MIN.saturating_add(1);
        let local = Cylindrical::new(origin, distance);
        let remote = Cylindrical::new(distant, distance);
        let mut roster = [local; 130];
        assert!(ChunkView::new(origin, roster.into_iter()).all_watched());
        roster[129] = remote;
        let coverage = ChunkView::new(origin, roster.into_iter());
        assert!(!coverage.all_watched());
        assert!(coverage.watches(128));
        assert!(!coverage.watches(129));
    }

    #[test]
    fn uses_the_farthest_corner_and_tightest_range() -> Result<(), &'static str> {
        let points = [
            (Vector3::new(-8.0, -64.0, 0.0), 8),
            (Vector3::new(8.0, 319.0, 0.0), 1),
        ];
        let bounds = ViewBounds::from_positions(points.into_iter()).ok_or("valid roster")?;
        assert!(bounds.includes_all(Vector3::new(-8.0, 0.0, 0.0), 8));
        assert!(!bounds.includes_all(Vector3::new(-8.01, 0.0, 0.0), 8));
        assert!(!bounds.includes_all(Vector3::new(0.0, 0.0, 0.0), 0));

        let diagonal = [
            (Vector3::new(16.0, 0.0, 0.0), 1),
            (Vector3::new(0.0, 0.0, 16.0), 1),
        ];
        let bounds = ViewBounds::from_positions(diagonal.into_iter()).ok_or("valid roster")?;
        assert!(!bounds.includes_all(Vector3::new(0.0, 0.0, 0.0), 1));
        Ok(())
    }

    #[test]
    fn rejects_unusable_positions_and_ranges() -> Result<(), &'static str> {
        let origin = Vector3::new(0.0, 0.0, 0.0);
        let infinity = Vector3::new(f64::INFINITY, 0.0, 0.0);
        assert!(ViewBounds::from_positions(std::iter::empty()).is_none());
        assert!(ViewBounds::from_positions([(origin, 1), (infinity, 1)].into_iter()).is_none());
        assert!(ViewBounds::from_positions([(origin, -1)].into_iter()).is_none());

        let bounds = ViewBounds::from_positions([(origin, 1)].into_iter()).ok_or("valid roster")?;
        assert!(!bounds.includes_all(infinity, 1));
        assert!(!bounds.includes_all(origin, u32::MAX));
        assert!(!bounds.includes_all(Vector3::new(f64::MAX, 0.0, f64::MAX), 1));
        Ok(())
    }
}

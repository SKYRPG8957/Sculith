use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use sculith_util::math::{vector2::Vector2, vector3::Vector3};
use sculith_world::cylindrical_chunk_iterator::Cylindrical;

const BITS_PER_WORD: usize = u64::BITS as usize;

/// Chunk coverage for one immutable roster, in its original order.
#[derive(Default)]
pub(super) struct ChunkViews {
    chunks: DashMap<Vector2<i32>, Arc<ChunkView>>,
}

/// Reuse the last chunk's coverage within a Rayon job for this roster.
pub(super) struct ChunkViewCache<'a> {
    shared: &'a OnceLock<ChunkViews>,
    last: Option<(Vector2<i32>, Arc<ChunkView>)>,
}

impl<'a> ChunkViewCache<'a> {
    pub(super) const fn new(shared: &'a OnceLock<ChunkViews>) -> Self {
        Self { shared, last: None }
    }

    pub(super) fn for_chunk(
        &mut self,
        chunk: Vector2<i32>,
        watches: impl ExactSizeIterator<Item = Cylindrical>,
    ) -> &ChunkView {
        if self.last.as_ref().is_some_and(|(last, _)| *last != chunk) {
            self.last = None;
        }
        let (_, view) = self.last.get_or_insert_with(|| {
            let shared = self.shared.get_or_init(ChunkViews::default);
            (chunk, shared.for_chunk(chunk, watches))
        });
        view
    }
}

impl ChunkViews {
    fn for_chunk(
        &self,
        chunk: Vector2<i32>,
        watches: impl ExactSizeIterator<Item = Cylindrical>,
    ) -> Arc<ChunkView> {
        if let Some(view) = self.chunks.get(&chunk) {
            return Arc::clone(view.value());
        }
        let view = self
            .chunks
            .entry(chunk)
            .or_insert_with(|| Arc::new(ChunkView::new(chunk, watches)));
        Arc::clone(view.value())
    }
}

pub(super) struct ChunkView {
    watchers: Box<[u64]>,
}

impl ChunkView {
    fn new(chunk: Vector2<i32>, watches: impl ExactSizeIterator<Item = Cylindrical>) -> Self {
        let mut watchers = vec![0; watches.len().div_ceil(BITS_PER_WORD)];
        for (index, watched) in watches.enumerate() {
            if watched.is_within_distance(chunk.x, chunk.y) {
                watchers[index / BITS_PER_WORD] |= 1 << (index % BITS_PER_WORD);
            }
        }
        Self {
            watchers: watchers.into_boxed_slice(),
        }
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
        for index in 0..130 {
            assert_eq!(mask.watches(index), visible.contains(&index));
            assert_ne!(mask.watches(index), other_mask.watches(index));
        }
        assert!(!mask.watches(130));
        assert!(!mask.watches(192));
        assert!(Arc::ptr_eq(&mask, &views.for_chunk(origin, roster)));
    }

    #[test]
    fn reuses_chunk_coverage_within_the_same_roster() {
        let all = OnceLock::new();
        let subset = OnceLock::new();
        let origin = Vector2::new(0, 0);
        let distant = Vector2::new(32, 0);
        let distance = NonZeroU8::MIN.saturating_add(1);
        let origin_view = Cylindrical::new(origin, distance);
        let distant_view = Cylindrical::new(distant, distance);

        let mut cache = ChunkViewCache::new(&all);
        let mut same_roster = ChunkViewCache::new(&all);
        let mut other_roster = ChunkViewCache::new(&subset);
        let all_views = || [origin_view, distant_view].into_iter();
        assert!(std::ptr::eq(
            cache.for_chunk(origin, all_views()),
            same_roster.for_chunk(origin, all_views())
        ));
        assert!(cache.for_chunk(origin, all_views()).watches(0));
        assert!(!cache.for_chunk(distant, all_views()).watches(0));
        assert!(cache.for_chunk(distant, all_views()).watches(1));
        assert!(cache.for_chunk(origin, all_views()).watches(0));
        assert_eq!(cache.last.as_ref().map(|(chunk, _)| *chunk), Some(origin));
        assert!(
            !other_roster
                .for_chunk(origin, std::iter::once(distant_view))
                .watches(0)
        );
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

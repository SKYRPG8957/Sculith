//! Immutable terrain summaries published by Sculith's existing terrain survey.
use super::{
    region::Atlas,
    surface::{Surface, coarse},
};
use arc_swap::ArcSwap;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

const WARM_TTL: Duration = Duration::from_secs(60);
const MAX_WARM_WORLDS: usize = 8;

/// Visual class from the coarse cache. Not a block-state identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedTerrainMaterial {
    Earth,
    Green,
    Sand,
    Snow,
    Stone,
    Water,
}

impl CachedTerrainMaterial {
    const fn from_cache(material: u8) -> Option<Self> {
        match material {
            0 => Some(Self::Earth),
            1 => Some(Self::Green),
            2 => Some(Self::Sand),
            3 => Some(Self::Snow),
            4 => Some(Self::Stone),
            5 => Some(Self::Water),
            _ => None,
        }
    }
}

/// Addressable tiers already present in the distant-terrain presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedTerrainDetail {
    Blocks8,
    Blocks16,
    Blocks32,
}

impl CachedTerrainDetail {
    const fn side_blocks(self) -> u8 {
        match self {
            Self::Blocks8 => 8,
            Self::Blocks16 => 16,
            Self::Blocks32 => 32,
        }
    }
}

/// Approximate top surface of one square, not collision, physics or exact block state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachedTerrainSurface {
    pub origin_x: i32,
    pub origin_z: i32,
    /// Representative Y above the top populated blocks, not a per-column height.
    pub y: i32,
    pub material: CachedTerrainMaterial,
    pub side_blocks: u8,
}

#[derive(Clone)]
struct AtlasSnapshot {
    atlas: Arc<Atlas>,
    published: Instant,
}

impl AtlasSnapshot {
    fn new(atlas: Atlas) -> Self {
        Self {
            atlas: Arc::new(atlas),
            published: Instant::now(),
        }
    }

    fn is_fresh(&self) -> bool {
        self.published.elapsed() < WARM_TTL
    }

    fn sample(&self, block_x: i32, block_z: i32) -> Option<CachedTerrainSurface> {
        self.sample_at(block_x, block_z, CachedTerrainDetail::Blocks8)
            .or_else(|| self.sample_at(block_x, block_z, CachedTerrainDetail::Blocks16))
    }

    fn sample_at(
        &self,
        block_x: i32,
        block_z: i32,
        detail: CachedTerrainDetail,
    ) -> Option<CachedTerrainSurface> {
        let chunk = (block_x.div_euclid(16), block_z.div_euclid(16));
        let Surface { y, material } = match detail {
            CachedTerrainDetail::Blocks8 => {
                let quadrant = block_x.rem_euclid(16) / 8 + 2 * (block_z.rem_euclid(16) / 8);
                self.atlas.get(&chunk)?[quadrant as usize]
            }
            CachedTerrainDetail::Blocks16 => self.atlas.get(&chunk)?[4],
            CachedTerrainDetail::Blocks32 => {
                let (x, z) = (chunk.0.div_euclid(2) * 2, chunk.1.div_euclid(2) * 2);
                coarse([
                    self.atlas.get(&(x, z)),
                    self.atlas.get(&(x + 1, z)),
                    self.atlas.get(&(x, z + 1)),
                    self.atlas.get(&(x + 1, z + 1)),
                ])
            }
        }?;
        let side = i32::from(detail.side_blocks());
        Some(CachedTerrainSurface {
            origin_x: block_x.div_euclid(side) * side,
            origin_z: block_z.div_euclid(side) * side,
            y,
            material: CachedTerrainMaterial::from_cache(material)?,
            side_blocks: detail.side_blocks(),
        })
    }
}

/// One stable view of a world survey and/or an explicitly warmed cache.
#[derive(Clone)]
pub struct CachedTerrainSnapshot {
    rendered: Option<AtlasSnapshot>,
    warmed: Option<AtlasSnapshot>,
}

impl CachedTerrainSnapshot {
    pub(super) fn from_atlas(atlas: Atlas) -> Self {
        Self {
            rendered: Some(AtlasSnapshot::new(atlas)),
            warmed: None,
        }
    }

    /// Age of the oldest backing snapshot, not the age of each underlying entry.
    #[must_use]
    pub fn age(&self) -> Duration {
        self.rendered
            .iter()
            .chain(&self.warmed)
            .map(|source| source.published.elapsed())
            .max()
            .unwrap_or_default()
    }

    /// Read from the render survey first, with 8-to-16-block fallback, then the warmed cache.
    /// A miss never performs disk I/O, loads a chunk or generates terrain.
    #[must_use]
    pub fn sample(&self, block_x: i32, block_z: i32) -> Option<CachedTerrainSurface> {
        self.rendered
            .as_ref()
            .and_then(|source| source.sample(block_x, block_z))
            .or_else(|| {
                self.warmed()
                    .and_then(|source| source.sample(block_x, block_z))
            })
    }

    /// Reject an old renderer publication even if the handle was just captured.
    /// The independently warmed cache retains its own, bounded TTL. These
    /// limits describe publication age, not last modification of each tile.
    #[must_use]
    pub(crate) fn sample_for_simulation(
        &self,
        block_x: i32,
        block_z: i32,
        render_max_age: Duration,
    ) -> Option<CachedTerrainSurface> {
        self.rendered
            .as_ref()
            .filter(|source| source.published.elapsed() <= render_max_age)
            .and_then(|source| source.sample(block_x, block_z))
            .or_else(|| {
                self.warmed()
                    .and_then(|source| source.sample(block_x, block_z))
            })
    }

    /// Read this exact cached tier. A 32-block result needs all four summaries in one source.
    #[must_use]
    pub fn sample_at(
        &self,
        block_x: i32,
        block_z: i32,
        detail: CachedTerrainDetail,
    ) -> Option<CachedTerrainSurface> {
        self.rendered
            .as_ref()
            .and_then(|source| source.sample_at(block_x, block_z, detail))
            .or_else(|| {
                self.warmed()
                    .and_then(|source| source.sample_at(block_x, block_z, detail))
            })
    }

    fn warmed(&self) -> Option<&AtlasSnapshot> {
        self.warmed.as_ref().filter(|source| source.is_fresh())
    }
}

pub struct DistantTerrainCache {
    worlds: ArcSwap<HashMap<Uuid, CachedTerrainSnapshot>>,
    warm: ArcSwap<HashMap<Uuid, AtlasSnapshot>>,
    warmer: Arc<Semaphore>,
}

impl Default for DistantTerrainCache {
    fn default() -> Self {
        Self {
            worlds: ArcSwap::default(),
            warm: ArcSwap::default(),
            warmer: Arc::new(Semaphore::new(1)),
        }
    }
}

impl DistantTerrainCache {
    pub(crate) fn snapshot(&self, world: Uuid) -> Option<CachedTerrainSnapshot> {
        let rendered = self
            .worlds
            .load()
            .get(&world)
            .and_then(|view| view.rendered.clone());
        let warmed = self
            .warm
            .load()
            .get(&world)
            .filter(|view| view.is_fresh())
            .cloned();
        if rendered.is_none() && warmed.is_none() {
            return None;
        }
        Some(CachedTerrainSnapshot { rendered, warmed })
    }

    pub(super) fn publish(&self, worlds: HashMap<Uuid, CachedTerrainSnapshot>) {
        if !worlds.is_empty() || !self.worlds.load().is_empty() {
            self.worlds.store(Arc::new(worlds));
        }
    }

    pub(super) fn try_warm(&self) -> Option<OwnedSemaphorePermit> {
        self.warmer.clone().try_acquire_owned().ok()
    }

    pub(super) fn publish_warm(&self, world: Uuid, atlas: Atlas) {
        let snapshot = AtlasSnapshot::new(atlas);
        self.warm.rcu(|worlds| {
            let mut next = (**worlds).clone();
            next.retain(|_, snapshot| snapshot.is_fresh());
            if next.len() >= MAX_WARM_WORLDS
                && !next.contains_key(&world)
                && let Some(oldest) = next
                    .iter()
                    .min_by_key(|(id, snapshot)| (snapshot.published, **id))
                    .map(|(id, _)| *id)
            {
                next.remove(&oldest);
            }
            next.insert(world, snapshot.clone());
            next
        });
    }

    pub(crate) fn evict_warm(&self, world: Uuid) {
        self.warm.rcu(|worlds| {
            let mut next = (**worlds).clone();
            next.retain(|id, snapshot| *id != world && snapshot.is_fresh());
            next
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_survives_empty_renderer_and_is_secondary_to_live_samples() {
        let cache = DistantTerrainCache::default();
        let world = Uuid::from_u128(1);
        let row = |y| [Some(Surface { y, material: 3 }); 5];
        cache.publish_warm(world, Atlas::from([((0, 0), row(55)), ((1, 0), row(56))]));
        cache.publish(HashMap::from([(
            world,
            CachedTerrainSnapshot::from_atlas(Atlas::from([((0, 0), row(66))])),
        )]));
        let query = |x| {
            cache
                .snapshot(world)
                .and_then(|view| view.sample(x, 0))
                .map(|sample| sample.y)
        };
        assert_eq!(query(0), Some(66));
        assert_eq!(query(16), Some(56));
        cache.publish(HashMap::new());
        assert_eq!(query(0), Some(55));
        cache.evict_warm(world);
        assert_eq!(query(0), None);
    }

    #[test]
    fn newly_captured_handle_cannot_rejuvenate_stale_render_data() -> Result<(), &'static str> {
        let limit = Duration::from_secs(2);
        let row = |y| [Some(Surface { y, material: 3 }); 5];
        let mut view = CachedTerrainSnapshot {
            rendered: Some(AtlasSnapshot {
                atlas: Arc::new(Atlas::from([((0, 0), row(66)), ((1, 0), row(67))])),
                published: Instant::now()
                    .checked_sub(limit + Duration::from_secs(1))
                    .ok_or("monotonic clock cannot represent a stale survey")?,
            }),
            warmed: Some(AtlasSnapshot::new(Atlas::from([((0, 0), row(55))]))),
        };
        assert_eq!(view.sample(0, 0).map(|sample| sample.y), Some(66));
        assert_eq!(
            view.sample_for_simulation(0, 0, limit)
                .map(|sample| sample.y),
            Some(55)
        );
        assert_eq!(view.sample_for_simulation(16, 0, limit), None);
        view.rendered = Some(AtlasSnapshot::new(Atlas::from([((0, 0), row(70))])));
        assert_eq!(
            view.sample_for_simulation(0, 0, limit)
                .map(|sample| sample.y),
            Some(70)
        );
        Ok(())
    }

    #[test]
    fn expired_warm_rows_are_not_available_even_from_an_older_handle() -> Result<(), &'static str> {
        let cache = DistantTerrainCache::default();
        let world = Uuid::from_u128(2);
        let old = AtlasSnapshot {
            atlas: Arc::new(Atlas::from([(
                (0, 0),
                [Some(Surface { y: 55, material: 3 }); 5],
            )])),
            published: Instant::now()
                .checked_sub(WARM_TTL)
                .ok_or("monotonic clock cannot represent an expired sample")?,
        };
        cache
            .warm
            .store(Arc::new(HashMap::from([(world, old.clone())])));
        assert!(cache.snapshot(world).is_none());
        assert_eq!(
            CachedTerrainSnapshot {
                rendered: None,
                warmed: Some(old)
            }
            .sample(0, 0),
            None
        );
        Ok(())
    }

    #[test]
    fn warm_jobs_and_retained_worlds_are_bounded() -> Result<(), &'static str> {
        let cache = DistantTerrainCache::default();
        let permit = cache.try_warm().ok_or("no warm slot")?;
        assert!(cache.try_warm().is_none());
        drop(permit);
        assert!(cache.try_warm().is_some());
        for n in 1..=MAX_WARM_WORLDS + 1 {
            cache.publish_warm(Uuid::from_u128(n as u128), Atlas::new());
        }
        assert_eq!(cache.warm.load().len(), MAX_WARM_WORLDS);
        assert!(cache.snapshot(Uuid::from_u128(1)).is_none());
        Ok(())
    }

    #[test]
    fn negative_quadrants_coarse_fallback_and_a_true_miss() {
        let terrain = CachedTerrainSnapshot::from_atlas(Atlas::from([(
            (-1, -1),
            [
                Some(Surface {
                    y: -26,
                    material: 1,
                }),
                Some(Surface {
                    y: -27,
                    material: 2,
                }),
                None,
                Some(Surface {
                    y: -28,
                    material: 5,
                }),
                Some(Surface {
                    y: -30,
                    material: 4,
                }),
            ],
        )]));
        assert_eq!(
            terrain.sample(-9, -13),
            Some(CachedTerrainSurface {
                origin_x: -16,
                origin_z: -16,
                y: -26,
                material: CachedTerrainMaterial::Green,
                side_blocks: 8,
            })
        );
        assert_eq!(
            terrain.sample(-8, -16).map(|sample| sample.material),
            Some(CachedTerrainMaterial::Sand)
        );
        assert_eq!(terrain.sample(-1, -1).map(|sample| sample.y), Some(-28));
        assert_eq!(
            terrain.sample(-9, -1),
            Some(CachedTerrainSurface {
                origin_x: -16,
                origin_z: -16,
                y: -30,
                material: CachedTerrainMaterial::Stone,
                side_blocks: 16,
            })
        );
        assert_eq!(
            terrain.sample_at(-9, -1, CachedTerrainDetail::Blocks8),
            None
        );
        assert_eq!(terrain.sample(0, 0), None);
        assert_eq!(terrain.sample(i32::MIN, i32::MAX), None);
    }

    #[test]
    fn coarse_cell_requires_every_known_child_and_keeps_negative_alignment() {
        let entries = [(-2, -2), (-1, -2), (-2, -1), (-1, -1)].map(|pos| {
            (
                pos,
                [Some(Surface {
                    y: -25,
                    material: 0,
                }); 5],
            )
        });
        let detail = CachedTerrainDetail::Blocks32;
        let missing_one = CachedTerrainSnapshot::from_atlas(entries[..3].iter().copied().collect());
        assert_eq!(missing_one.sample_at(-1, -1, detail), None);
        let all = CachedTerrainSnapshot::from_atlas(Atlas::from(entries));
        assert_eq!(
            all.sample_at(-1, -1, detail),
            Some(CachedTerrainSurface {
                origin_x: -32,
                origin_z: -32,
                y: -25,
                material: CachedTerrainMaterial::Earth,
                side_blocks: 32,
            })
        );
    }

    #[test]
    fn independent_world_snapshots_stay_stable_across_publication_and_eviction()
    -> Result<(), &'static str> {
        let server = DistantTerrainCache::default();
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let old_world = CachedTerrainSnapshot::from_atlas(Atlas::from([(
            (0, 0),
            [Some(Surface { y: 60, material: 3 }); 5],
        )]));
        let new_world = CachedTerrainSnapshot::from_atlas(Atlas::from([(
            (0, 0),
            [Some(Surface { y: 62, material: 5 }); 5],
        )]));
        assert!(server.snapshot(a).is_none());
        server.publish(HashMap::from([(a, old_world), (b, new_world.clone())]));
        let held = server.snapshot(a).ok_or("old snapshot missing")?;
        assert_eq!(
            server.snapshot(b).and_then(|s| s.sample(0, 0)).map(|s| s.y),
            Some(62)
        );
        server.publish(HashMap::from([(a, new_world)]));
        assert!(server.snapshot(b).is_none());
        assert_eq!(
            server.snapshot(a).and_then(|s| s.sample(0, 0)).map(|s| s.y),
            Some(62)
        );
        assert_eq!(held.sample(0, 0).map(|s| s.y), Some(60));
        assert_eq!(held.sample(1_000_000, 0), None);
        server.publish(HashMap::new());
        assert!(server.snapshot(a).is_none());
        assert_eq!(held.sample(0, 0).map(|s| s.y), Some(60));
        Ok(())
    }
}

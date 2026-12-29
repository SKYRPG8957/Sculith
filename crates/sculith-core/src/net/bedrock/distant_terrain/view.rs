use super::{
    region::{Atlas, Grid},
    surface::{Summary, Surface, coarse},
};
use sculith_util::math::vector2::Vector2;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::{
    collections::{BTreeMap, HashSet},
    num::NonZero,
};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct View {
    pub center: Grid,
    pub radius: NonZero<u8>,
    pub(super) focus: Grid,
    full_chunk_radius: NonZero<u8>,
    pub budget: usize,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Tile {
    pub x: i32,
    pub z: i32,
    pub width: u8,
}

impl Tile {
    pub(super) fn columns(self) -> impl Iterator<Item = Grid> {
        let x = self.x.div_euclid(16);
        let z = self.z.div_euclid(16);
        let side = i32::from(self.width.div_ceil(16));
        (x..x + side).flat_map(move |a| (z..z + side).map(move |b| (a, b)))
    }

    pub(super) fn overlaps(self, other: Self) -> bool {
        self.x < other.x + i32::from(other.width)
            && other.x < self.x + i32::from(self.width)
            && self.z < other.z + i32::from(other.width)
            && other.z < self.z + i32::from(self.width)
    }

    // Quarter turns keep the footprint aligned. The texture orientation is
    // shared by all viewers and survives height updates and re-entry.
    pub(super) const fn yaw(self) -> f32 {
        let x = (self.x / self.width as i32) as u32;
        let z = (self.z / self.width as i32) as u32;
        let bits = x.wrapping_mul(0x9e37_79b9) ^ z.wrapping_mul(0x85eb_ca6b);
        ((bits >> 30) * 90) as f32
    }

    /// Regular game actors have i32 IDs. Use a disjoint range with one stable ID
    /// for every supported tile in Minecraft's +/-30 million block world.
    pub fn actor(self) -> u64 {
        fn signed(n: i32) -> u64 {
            u64::from(((n << 1) ^ (n >> 31)) as u32)
        }
        let level = u64::from(self.width.trailing_zeros() - 3);
        (1 << 58) | (level << 46) | (signed(self.x / 8) << 23) | signed(self.z / 8)
    }
}

/// Visit only the bounded local footprint for a dense/shared world atlas.
fn local_rows(rows: &Atlas, center: Grid, reach: i32) -> impl Iterator<Item = (&Grid, &Summary)> {
    let (x0, x1) = (
        center.0.saturating_sub(reach),
        center.0.saturating_add(reach),
    );
    let (z0, z1) = (
        center.1.saturating_sub(reach),
        center.1.saturating_add(reach),
    );
    let span = (2 * reach + 1) as usize;
    // A narrow rectangle avoids walking unrelated north/south strips. For
    // sparse atlases one range seek plus a short scan is often cheaper.
    let dense = rows.len() > span * span;
    let strip = (!dense)
        .then(|| rows.range((x0, i32::MIN)..=(x1, i32::MAX)))
        .into_iter()
        .flatten()
        .filter(move |(coord, _)| (z0..=z1).contains(&coord.1));
    let rectangle = dense
        .then_some(x0..=x1)
        .into_iter()
        .flatten()
        .flat_map(move |x| rows.range((x, z0)..=(x, z1)));
    strip.chain(rectangle)
}

impl View {
    pub(super) const fn from_chunk_view(
        chunks: Cylindrical,
        radius: NonZero<u8>,
        budget: usize,
    ) -> Self {
        Self {
            center: (chunks.center.x, chunks.center.y),
            focus: (chunks.center.x * 16 + 8, chunks.center.y * 16 + 8),
            radius,
            full_chunk_radius: chunks.view_distance,
            budget,
        }
    }

    pub(super) fn at_block(mut self, x: i32, z: i32, previous: Option<Grid>) -> Self {
        // Keep the same horizon across publisher boundaries. A two-block
        // margin on each side of the midpoint also prevents jitter where
        // the half-chunk samples meet. Never move the full-detail mask.
        let axis = |block: i32, last: Option<i32>| {
            last.filter(|old| block.abs_diff(*old) < 6)
                .unwrap_or_else(|| block.saturating_add(4).div_euclid(8) * 8)
        };
        self.focus = (
            axis(x, previous.map(|p| p.0)),
            axis(z, previous.map(|p| p.1)),
        );
        self
    }

    pub(super) const fn chunk_view(self) -> Cylindrical {
        Cylindrical::new(
            Vector2::new(self.center.0, self.center.1),
            self.full_chunk_radius,
        )
    }

    pub fn regions(self) -> impl Iterator<Item = (Grid, i32)> {
        let reach = std::num::NonZeroI32::from(self.radius).get() * 4 + 2;
        let (x, z) = self.center;
        let (rx, rz) = (x.div_euclid(32), z.div_euclid(32));
        ((x - reach).div_euclid(32)..=(x + reach).div_euclid(32)).flat_map(move |a| {
            ((z - reach).div_euclid(32)..=(z + reach).div_euclid(32))
                .map(move |b| ((a, b), (a - rx).abs().max((b - rz).abs())))
        })
    }

    fn footprint_distance(self, px: i32, pz: i32) -> u32 {
        self.focus
            .0
            .abs_diff((px + 1) * 16)
            .max(self.focus.1.abs_diff((pz + 1) * 16))
    }

    /// A previously shown tile may outlive its region's survey turn, never its
    /// horizon or the first real column entering any part of its footprint.
    pub(super) fn can_retain(self, tile: Tile) -> bool {
        let d = self.footprint_distance(tile.x.div_euclid(32) * 2, tile.z.div_euclid(32) * 2);
        let radius = u32::from(self.radius.get()) * 16;
        let near = self.chunk_view();
        d <= 4 * radius + 16
            && (tile.width < 32 || d > radius * 5 / 2)
            && (tile.width < 16 || d > radius * 3 / 2)
            && tile.columns().all(|(x, z)| {
                !crate::world::chunker::bedrock_column_in_view(near, Vector2::new(x, z))
            })
    }

    pub fn select(self, rows: &Atlas) -> BTreeMap<Tile, Surface> {
        let near = self.chunk_view();
        let radius = std::num::NonZeroI32::from(self.radius).get();
        let radius_blocks = u32::from(self.radius.get()) * 16;
        let mut choices = Vec::new();
        let mut far_footprints = HashSet::new();
        let reach = radius * 4 + 2;
        for (&(x, z), cells) in local_rows(rows, self.center, reach) {
            if x.unsigned_abs() > 1_875_000 || z.unsigned_abs() > 1_875_000 {
                continue;
            }
            let px = x.div_euclid(2) * 2;
            let pz = z.div_euclid(2) * 2;
            // Choose one tier for all four children using the parent's center.
            // Keep the parent if its nearest edge touches the outer horizon.
            let d = self.footprint_distance(px, pz);
            if d > 4 * radius_blocks + 16
                || crate::world::chunker::bedrock_column_in_view(near, Vector2::new(x, z))
            {
                continue;
            }
            if d <= radius_blocks * 5 / 2 {
                Self::add_chunk((x, z), cells, d > radius_blocks * 3 / 2, &mut choices);
            } else if far_footprints.insert((px, pz)) {
                Self::add_far_footprint(rows, near, (px, pz), &mut choices);
            }
        }
        self.limit_tiles(choices)
    }

    // A single mesh can only express one material and elevation. Do not
    // erase the edge of a lake or fill an unsurveyed quadrant with grass.
    fn fits(cells: &Summary, surface: Surface, error: u32) -> bool {
        cells[..4].iter().all(|child| {
            child.is_some_and(|sample| {
                sample.material == surface.material && sample.y.abs_diff(surface.y) <= error
            })
        })
    }

    fn add_chunk(
        (x, z): Grid,
        cells: &Summary,
        allow_merge: bool,
        choices: &mut Vec<(Tile, Surface)>,
    ) {
        if allow_merge && let Some(surface) = cells[4].filter(|&s| Self::fits(cells, s, 1)) {
            choices.push((
                Tile {
                    x: x * 16,
                    z: z * 16,
                    width: 16,
                },
                surface,
            ));
            return;
        }
        for (i, &cell) in cells[..4].iter().enumerate() {
            if let Some(surface) = cell {
                choices.push((
                    Tile {
                        x: x * 16 + (i as i32 % 2) * 8,
                        z: z * 16 + (i as i32 / 2) * 8,
                        width: 8,
                    },
                    surface,
                ));
            }
        }
    }

    fn add_far_footprint(
        rows: &Atlas,
        near: Cylindrical,
        (px, pz): Grid,
        choices: &mut Vec<(Tile, Surface)>,
    ) {
        let children = [(px, pz), (px + 1, pz), (px, pz + 1), (px + 1, pz + 1)];
        let eligible = |(cx, cz): Grid| {
            cx.unsigned_abs() <= 1_875_000
                && cz.unsigned_abs() <= 1_875_000
                && !crate::world::chunker::bedrock_column_in_view(near, Vector2::new(cx, cz))
        };
        let summaries = children.map(|coord| eligible(coord).then(|| rows.get(&coord)).flatten());
        // Replace the children only if the entire eligible footprint is
        // represented and a single surface won't bridge a deep gap.
        if let Some(surface) = coarse(summaries).filter(|&surface| {
            summaries
                .iter()
                .flatten()
                .all(|cells| Self::fits(cells, surface, 2))
        }) {
            choices.push((
                Tile {
                    x: px * 16,
                    z: pz * 16,
                    width: 32,
                },
                surface,
            ));
        } else {
            // Render the known eligible children without fabricating
            // coverage across missing, steep, or full-detail terrain.
            for (coord, summary) in children.into_iter().zip(summaries) {
                if let Some(cells) = summary {
                    Self::add_chunk(coord, cells, true, choices);
                }
            }
        }
    }

    pub(super) fn limit_tiles(self, mut choices: Vec<(Tile, Surface)>) -> BTreeMap<Tile, Surface> {
        if choices.len() <= self.budget {
            return choices.into_iter().collect();
        }
        let radius = std::num::NonZeroI64::from(self.full_chunk_radius).get();
        let edge = ((radius + 1) * 16).pow(2);
        let metrics = |tile: Tile| {
            let axis = |x: i32, focus: i32| {
                let delta = i64::from(x) + i64::from(tile.width) / 2 - i64::from(focus);
                // At a boundary either adjacent chunk can be the publisher
                // center. Prefer tiles clear of both circles when available.
                let near = (i64::from(x.div_euclid(16)) * 16 + 8 - i64::from(focus)).abs() / 16;
                (delta, near)
            };
            let (dx, cx) = axis(tile.x, self.focus.0);
            let (dz, cz) = axis(tile.z, self.focus.1);
            let distance = dx * dx + dz * dz;
            let unstable = cx * cx + cz * cz <= radius * radius;
            // At most one chunk of preference. Sparse terrain directly
            // outside the real mask is still eligible if there is no substitute.
            let priority = if unstable {
                distance.max(edge)
            } else {
                distance
            };
            ((priority, distance, tile), !unstable, dx, dz)
        };
        let rank = |tile| metrics(tile).0;
        let slot = |tile: Tile| {
            let tier = tile.width.trailing_zeros() as usize - 3;
            let east = usize::from(tile.x + i32::from(tile.width) / 2 >= self.focus.0);
            let south = usize::from(tile.z + i32::from(tile.width) / 2 >= self.focus.1);
            4 * tier + 2 * east + south
        };
        // Reserve a visible sample in each quadrant at each available scale.
        // A continuous near ring must not crowd every distant tile off the client.
        let mut coverage = [None; 12];
        let mut spread = [None; 12];
        for &(tile, surface) in &choices {
            let i = slot(tile);
            let (key, stable, dx, dz) = metrics(tile);
            if coverage[i].is_none_or(|(t, _)| key < rank(t)) {
                coverage[i] = Some((tile, surface));
            }
            // Close radial ties can put all three scales along the same axis.
            // Prefer directions around 45°, 15° and 75° within each quadrant.
            let (x, z) = (dx.abs(), dz.abs());
            let distinct = match tile.width {
                8 => 4 * x.max(z) <= 5 * x.min(z),
                16 => 3 * z <= x && x <= 5 * z,
                32 => 3 * x <= z && z <= 5 * x,
                _ => false,
            };
            if stable && distinct && spread[i].is_none_or(|(t, _)| key < rank(t)) {
                spread[i] = Some((tile, surface));
            }
        }
        let mut result: BTreeMap<_, _> = coverage.into_iter().flatten().take(self.budget).collect();
        if result.len() < self.budget {
            let (nearest, _, _) =
                choices.select_nth_unstable_by_key(self.budget, |&(tile, _)| rank(tile));
            nearest.sort_unstable_by_key(|&(tile, _)| rank(tile));
            for &(tile, surface) in nearest.iter() {
                result.insert(tile, surface);
                if result.len() == self.budget {
                    break;
                }
            }
        }
        // Preserve each scale and quadrant count. Exchange at most the last
        // choice in that group, and only within 25% of its best squared rank.
        let mut fringe = [None; 12];
        for &tile in result.keys() {
            let i = slot(tile);
            if fringe[i].is_none_or(|t| rank(tile) > rank(t)) {
                fringe[i] = Some(tile);
            }
        }
        for i in 0..12 {
            if let (Some(old), Some((best, _)), Some((tile, surface))) =
                (fringe[i], coverage[i], spread[i])
                && !result.contains_key(&tile)
                && 4 * rank(tile).0 <= 5 * rank(best).0
            {
                result.remove(&old);
                result.insert(tile, surface);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RADIUS_16: NonZero<u8> = NonZero::<u8>::MIN.saturating_add(15);

    fn centered(x: i32, budget: usize) -> View {
        let chunks = Cylindrical::new(Vector2::new(x, 0), RADIUS_16);
        View::from_chunk_view(chunks, RADIUS_16, budget)
    }

    #[test]
    fn dense_and_sparse_atlas_queries_agree_on_the_bounded_square() {
        let summary = [Some(Surface { y: 64, material: 1 }); 5];
        let center = (-8, -16);
        let reach = 3;
        let dense: Atlas = (-23..=5)
            .flat_map(|x| (-29..=-1).map(move |z| ((x, z), summary)))
            .collect();
        let sparse: Atlas = dense
            .iter()
            .filter(|(key, _)| (-11..=-5).contains(&key.0) && (-19..=-13).contains(&key.1))
            .map(|(&key, &value)| (key, value))
            .collect();
        let query = |atlas: &Atlas| {
            local_rows(atlas, center, reach)
                .map(|(&k, _)| k)
                .collect::<Vec<_>>()
        };
        assert_eq!(query(&dense), query(&sparse));
        assert_eq!(query(&dense).len(), 49);
    }

    #[test]
    fn distant_tiles_leave_room_for_the_published_buffered_view() {
        let surface = Some(Surface { y: 64, material: 1 });
        let rows = Atlas::from([
            ((6, 0), [surface; 5]),
            ((9, 0), [surface; 5]),
            ((18, 0), [surface; 5]),
        ]);
        let radius = NonZero::new(4).unwrap();
        let requested = Cylindrical::new(Vector2::new(0, 0), radius);
        let published = Cylindrical::new(Vector2::new(1, 0), NonZero::new(6).unwrap());
        assert!(
            View::from_chunk_view(requested, radius, 32)
                .select(&rows)
                .keys()
                .any(|tile| tile.x.div_euclid(16) == 6)
        );
        let selected = View::from_chunk_view(published, radius, 32).select(&rows);
        assert!(!selected.is_empty());
        assert!(selected.keys().all(|tile| tile.x.div_euclid(16) == 9));
    }

    #[test]
    fn continuous_terrain_covers_all_quadrants_and_scales_at_the_lowest_client_budget() {
        let surface = Some(Surface { y: 64, material: 1 });
        let rows: Atlas = (-64..=64)
            .flat_map(|x| (-64..=64).map(move |z| ((x, z), [surface; 5])))
            .collect();
        let view = centered(0, 12);
        let tiles = view.select(&rows);
        let areas: std::collections::BTreeSet<_> = tiles
            .keys()
            .map(|t| (t.width, t.x >= 0, t.z >= 0))
            .collect();
        assert_eq!(tiles.len(), 12);
        assert_eq!(areas.len(), 12);
        assert_eq!(tiles, view.select(&rows));
    }

    #[test]
    fn flat_horizon_spreads_centers_across_each_quadrant() {
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        let rows: Atlas = (-48..48)
            .flat_map(|x| (-48..48).map(move |z| ((x, z), flat)))
            .collect();
        for radius in [NonZero::<u8>::MIN.saturating_add(7), RADIUS_16] {
            let chunks = Cylindrical::new(Vector2::new(0, 0), radius);
            for budget in [12, 20, 32] {
                let view = View::from_chunk_view(chunks, radius, budget).at_block(0, 0, None);
                let tiles = view.select(&rows);
                let mut sectors = std::collections::BTreeSet::new();
                for tile in tiles.keys() {
                    let x = tile.x + i32::from(tile.width) / 2;
                    let z = tile.z + i32::from(tile.width) / 2;
                    sectors.insert((x >= 0, z >= 0, x.abs() > 2 * z.abs(), z.abs() > 2 * x.abs()));
                }
                assert_eq!(tiles.len(), budget);
                assert_eq!(sectors.len(), 12, "{radius} / {budget}");
            }
        }
    }

    #[test]
    fn sparse_horizon_keeps_a_near_patch_over_a_distant_diagonal() {
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        let rows = Atlas::from([((16, 1), flat), ((22, 22), flat)]);
        let tiles = centered(0, 1).select(&rows);
        assert_eq!(tiles.len(), 1);
        assert!(
            tiles
                .keys()
                .all(|tile| tile.x / 16 == 16 && tile.z / 16 == 1)
        );
    }

    #[test]
    fn mirrored_footprints_share_tiers_and_the_outer_cutoff() {
        let radius = NonZero::<u8>::MIN.saturating_add(1);
        let chunks = Cylindrical::new(Vector2::new(0, 0), radius);
        let view = View::from_chunk_view(chunks, radius, 32).at_block(0, 0, None);
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        for (offset, width, expected) in [(2, 8, 32), (4, 16, 8), (8, 32, 2), (10, 32, 0)] {
            let rows: Atlas = [offset, -offset - 2]
                .into_iter()
                .flat_map(|x| [(x, 2), (x, 3), (x + 1, 2), (x + 1, 3)])
                .map(|coord| (coord, flat))
                .collect();
            let tiles = view.select(&rows);
            assert_eq!(tiles.len(), expected, "offset {offset}");
            assert!(tiles.keys().all(|tile| tile.width == width));
        }
    }

    #[test]
    fn coarse_tile_never_overlaps_a_published_full_chunk() {
        let surface = Some(Surface { y: 64, material: 1 });
        let rows: Atlas = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|chunk| (chunk, [surface; 5]))
            .collect();
        let view = View {
            center: (8, 0),
            focus: (144, 8),
            radius: NonZero::new(3).unwrap(),
            full_chunk_radius: NonZero::new(7).unwrap(),
            budget: 12,
        };
        let tiles = view.select(&rows);
        assert_eq!(
            tiles
                .keys()
                .map(|t| (t.x, t.z, t.width))
                .collect::<Vec<_>>(),
            vec![(0, 0, 16), (0, 16, 16), (16, 16, 16)]
        );
    }

    #[test]
    fn distant_steep_footprint_keeps_children_instead_of_a_false_bridge() {
        let low = Some(Surface { y: 20, material: 1 });
        let high = Some(Surface {
            y: 100,
            material: 1,
        });
        let rows = Atlas::from([
            ((0, 0), [low; 5]),
            ((1, 0), [low; 5]),
            ((0, 1), [high; 5]),
            ((1, 1), [high, high, high, None, None]),
        ]);
        let view = centered(55, 32);
        let tiles = view.select(&rows);
        assert_eq!(tiles.len(), 6);
        assert!(tiles.keys().all(|tile| tile.width < 32));
        assert_eq!(tiles.values().filter(|surface| surface.y == 100).count(), 4);

        let mut complete = rows;
        complete.insert((1, 1), [high; 5]);
        let tiles = view.select(&complete);
        assert_eq!(tiles.len(), 4);
        assert!(tiles.keys().all(|tile| tile.width == 16));
    }

    #[test]
    fn terrain_uses_all_four_axis_aligned_rotations_at_each_scale() {
        for width in [8, 16, 32] {
            let mut turns = std::collections::BTreeSet::new();
            for x in -8..8 {
                let tile = Tile {
                    x: x * i32::from(width),
                    z: -64,
                    width,
                };
                turns.insert(tile.yaw() as u16);
            }
            assert_eq!(turns, [0, 90, 180, 270].into());
        }
    }

    #[test]
    fn dense_flat_ring_spends_the_remaining_budget_on_all_sides() {
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        let rows: Atlas = (-50..=50)
            .flat_map(|x| (-50..=50).map(move |z| ((x, z), flat)))
            .collect();
        let view = centered(0, 32);
        let mut quadrants = [0; 4];
        for tile in view.select(&rows).keys().filter(|t| t.width == 8) {
            let sector = 2 * usize::from(tile.x >= 8) + usize::from(tile.z >= 8);
            quadrants[sector] += 1;
        }
        // Four medium and four far samples leave 24 tiles for the near ring.
        assert_eq!(quadrants, [6; 4]);
    }

    fn at(x: i32, z: i32, budget: usize, previous: Option<Grid>) -> View {
        let radius = RADIUS_16;
        let center = Vector2::new(x.div_euclid(16), z.div_euclid(16));
        View::from_chunk_view(Cylindrical::new(center, radius), radius, budget)
            .at_block(x, z, previous)
    }

    #[test]
    fn circling_a_corner_keeps_the_same_horizon_at_every_budget() {
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        let rows: Atlas = (-52..=52)
            .flat_map(|x| (-52..=52).map(move |z| ((x, z), flat)))
            .collect();
        for budget in [12, 20, 32] {
            for x in [-16, 0, 16] {
                let view = at(x, 0, budget, None);
                let baseline = view.select(&rows);
                assert_eq!(baseline.len(), budget);
                for (dx, z) in [(-1, -1), (0, -1), (-1, 0), (0, 0)] {
                    let adjacent = at(x + dx, z, budget, Some(view.focus));
                    assert_eq!(baseline, adjacent.select(&rows));
                }
            }
        }
    }

    #[test]
    fn sparse_terrain_still_yields_to_real_chunks_at_the_boundary() {
        let flat = [Some(Surface { y: 64, material: 1 }); 5];
        let rows = Atlas::from([((-17, 0), flat)]);
        let east = at(0, 0, 12, None);
        let west = at(-1, -1, 12, Some(east.focus));
        let inside = at(-1, 0, 12, Some(east.focus));
        assert_eq!(east.select(&rows).len(), 4);
        assert_eq!(west.select(&rows).len(), 4);
        assert!(inside.select(&rows).is_empty());
    }

    #[test]
    fn focus_ignores_midpoint_jitter_and_follows_larger_moves() {
        let start = at(0, 0, 12, None);
        let jitter = at(5, -5, 12, Some(start.focus));
        assert_eq!(jitter.focus, start.focus);
        let moved = at(6, -6, 12, Some(jitter.focus));
        assert_eq!(moved.focus, (8, -8));
        assert_eq!(at(3, -3, 12, Some(moved.focus)).focus, moved.focus);
        assert_eq!(at(-161, 129, 12, Some(moved.focus)).focus, (-160, 128));
    }

    #[test]
    fn shorelines_and_cliffs_survive_both_coarser_levels() {
        let grass = Some(Surface { y: 63, material: 1 });
        let water = Some(Surface { y: 63, material: 5 });
        let cliff = Some(Surface { y: 70, material: 1 });
        let mut rows = Atlas::from([
            ((1, 0), [grass; 5]),
            ((0, 1), [grass; 5]),
            ((1, 1), [grass; 5]),
        ]);
        for detail in [water, cliff, None] {
            rows.insert((0, 0), [detail, grass, grass, grass, grass]);
            for distance in [32, 50] {
                let view = centered(distance, 12);
                let tiles = view.select(&rows);
                let corner = Tile {
                    x: 0,
                    z: 0,
                    width: 8,
                };
                assert_eq!(tiles.get(&corner).copied(), detail);
                assert_eq!(tiles.keys().filter(|t| t.width == 16).count(), 3);
                assert_eq!(tiles.len(), 6 + usize::from(detail.is_some()));
                assert!(tiles.keys().all(|t| t.width <= 16));
                assert_eq!(View { budget: 3, ..view }.select(&rows).len(), 3);
            }
        }
    }

    #[test]
    fn a_full_water_chunk_survives_inside_a_flat_grass_region() {
        let grass = Some(Surface { y: 63, material: 1 });
        let water = Some(Surface { y: 63, material: 5 });
        let rows = Atlas::from([
            ((-2, -2), [water; 5]),
            ((-1, -2), [grass; 5]),
            ((-2, -1), [grass; 5]),
            ((-1, -1), [grass; 5]),
        ]);
        let view = centered(48, 12);
        let tiles = view.select(&rows);
        assert_eq!(tiles.len(), 4);
        assert_eq!(
            tiles
                .get(&Tile {
                    x: -32,
                    z: -32,
                    width: 16
                })
                .copied(),
            water
        );
    }

    #[test]
    fn same_terrain_selects_one_tier_outside_full_chunks() {
        let surface = Some(Surface { y: 64, material: 1 });
        let mut rows = Atlas::from([
            ((0, 0), [surface; 5]),
            ((1, 0), [surface; 5]),
            ((0, 1), [surface; 5]),
            ((1, 1), [surface; 5]),
        ]);
        let select = |rows: &Atlas, x, budget| centered(x, budget).select(rows);
        assert!(select(&rows, 0, 32).is_empty());
        assert_eq!(
            select(&rows, 23, 4)
                .keys()
                .map(|t| t.width)
                .collect::<Vec<_>>(),
            vec![8; 4]
        );
        assert_eq!(
            select(&rows, 33, 32)
                .keys()
                .map(|t| t.width)
                .collect::<Vec<_>>(),
            vec![16; 4]
        );
        assert_eq!(
            select(&rows, 55, 32)
                .keys()
                .map(|t| t.width)
                .collect::<Vec<_>>(),
            vec![32]
        );
        rows.remove(&(1, 1));
        assert_eq!(
            select(&rows, 55, 32)
                .keys()
                .map(|tile| tile.width)
                .collect::<Vec<_>>(),
            [16; 3]
        );
        assert!(select(&rows, 100, 32).is_empty());
        assert_ne!(
            Tile {
                x: -8,
                z: 0,
                width: 8
            }
            .actor(),
            Tile {
                x: 8,
                z: 0,
                width: 8
            }
            .actor()
        );
    }
}

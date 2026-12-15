use super::{
    region::{Atlas, Grid},
    surface::{Summary, Surface, coarse},
};
use sculith_util::math::vector2::Vector2;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use std::{
    collections::{BTreeMap, BinaryHeap, HashSet},
    num::NonZero,
};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct View {
    pub center: Grid,
    pub radius: NonZero<u8>,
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

type Candidate = (i32, Tile, i32, u8);

/// Streaming top-K selection bounds memory by the client's tile budget rather
/// than by the size of the visible cache. Coverage reservations remain separate
/// so dense near terrain cannot consume every distant quadrant slot.
struct TileChoices {
    center: Grid,
    budget: usize,
    nearest: BinaryHeap<Candidate>,
    coverage: [Option<Candidate>; 12],
}

impl TileChoices {
    fn new(center: Grid, budget: usize) -> Self {
        Self {
            center,
            budget,
            nearest: BinaryHeap::with_capacity(budget.min(32)),
            coverage: [None; 12],
        }
    }

    fn push(&mut self, (distance, tile, surface): (i32, Tile, Surface)) {
        if self.budget == 0 {
            return;
        }
        let candidate = (distance, tile, surface.y, surface.material);
        let tier = tile.width.trailing_zeros() as usize - 3;
        let east = usize::from(tile.x.div_euclid(16) >= self.center.0);
        let south = usize::from(tile.z.div_euclid(16) >= self.center.1);
        let coverage = &mut self.coverage[4 * tier + 2 * east + south];
        if coverage.is_none_or(|old| candidate < old) {
            *coverage = Some(candidate);
        }
        if self.nearest.len() < self.budget {
            self.nearest.push(candidate);
        } else if let Some(mut furthest) = self.nearest.peek_mut()
            && candidate < *furthest
        {
            *furthest = candidate;
        }
    }

    fn finish(self) -> BTreeMap<Tile, Surface> {
        let entry = |(_, tile, y, material)| (tile, Surface { y, material });
        let mut tiles: BTreeMap<_, _> = self
            .coverage
            .into_iter()
            .flatten()
            .take(self.budget)
            .map(entry)
            .collect();
        if tiles.len() < self.budget {
            for candidate in self.nearest.into_sorted_vec() {
                let (tile, surface) = entry(candidate);
                tiles.insert(tile, surface);
                if tiles.len() == self.budget {
                    break;
                }
            }
        }
        tiles
    }
}

impl View {
    pub(super) const fn from_chunk_view(
        chunks: Cylindrical,
        radius: NonZero<u8>,
        budget: usize,
    ) -> Self {
        Self {
            center: (chunks.center.x, chunks.center.y),
            radius,
            full_chunk_radius: chunks.view_distance,
            budget,
        }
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

    fn add_far_footprint(
        rows: &Atlas,
        near: Cylindrical,
        (px, pz): Grid,
        d: i32,
        choices: &mut TileChoices,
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
        if let Some(surface) = coarse(summaries).filter(|surface| {
            summaries.iter().flatten().all(|summary| {
                summary[..4]
                    .iter()
                    .flatten()
                    .all(|child| child.y.abs_diff(surface.y) <= 8)
            })
        }) {
            choices.push((
                d,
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
            for ((cx, cz), summary) in children.into_iter().zip(summaries) {
                let Some(cells) = summary else { continue };
                if let Some(surface) = cells[4] {
                    choices.push((
                        d,
                        Tile {
                            x: cx * 16,
                            z: cz * 16,
                            width: 16,
                        },
                        surface,
                    ));
                } else {
                    for (i, &surface) in cells[..4].iter().enumerate() {
                        if let Some(surface) = surface {
                            choices.push((
                                d,
                                Tile {
                                    x: cx * 16 + (i as i32 % 2) * 8,
                                    z: cz * 16 + (i as i32 / 2) * 8,
                                    width: 8,
                                },
                                surface,
                            ));
                        }
                    }
                }
            }
        }
    }

    pub fn select(self, rows: &Atlas) -> BTreeMap<Tile, Surface> {
        let near = self.chunk_view();
        let radius = std::num::NonZeroI32::from(self.radius).get();
        let mut choices = TileChoices::new(self.center, self.budget);
        let mut far_footprints = HashSet::new();
        let reach = radius * 4 + 2;
        for (&(x, z), cells) in local_rows(rows, self.center, reach) {
            if x.unsigned_abs() > 1_875_000 || z.unsigned_abs() > 1_875_000 {
                continue;
            }
            let px = x.div_euclid(2) * 2;
            let pz = z.div_euclid(2) * 2;
            // A parent and all four children use the same distance at tier boundaries.
            let d = (self.center.0 - px).abs().max((self.center.1 - pz).abs());
            if d > 4 * radius
                || crate::world::chunker::bedrock_column_in_view(near, Vector2::new(x, z))
            {
                continue;
            }
            if d <= radius * 3 / 2 {
                for (i, &s) in cells[..4].iter().enumerate() {
                    if let Some(s) = s {
                        choices.push((
                            d,
                            Tile {
                                x: x * 16 + (i as i32 % 2) * 8,
                                z: z * 16 + (i as i32 / 2) * 8,
                                width: 8,
                            },
                            s,
                        ));
                    }
                }
            } else if d <= radius * 5 / 2 {
                if let Some(s) = cells[4] {
                    choices.push((
                        d,
                        Tile {
                            x: x * 16,
                            z: z * 16,
                            width: 16,
                        },
                        s,
                    ));
                }
            } else if far_footprints.insert((px, pz)) {
                Self::add_far_footprint(rows, near, (px, pz), d, &mut choices);
            }
        }
        choices.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_budget_matches_full_sort_and_reserves_distant_coverage() {
        let center = (-3, 8);
        let mut candidates = Vec::new();
        for x in -19_i32..=19 {
            for z in -11_i32..=11 {
                let width = [8, 16, 32][(x * 17 + z * 11).rem_euclid(3) as usize];
                let tile = Tile {
                    x: x * 16,
                    z: z * 16,
                    width,
                };
                let distance = (x - center.0).abs().max((z - center.1).abs());
                candidates.push((
                    distance,
                    tile,
                    Surface {
                        y: x + z,
                        material: 1,
                    },
                ));
            }
        }
        for budget in [0, 1, 7, 12, 13, 32, 64, 1024] {
            let mut stream = TileChoices::new(center, budget);
            for &candidate in candidates.iter().rev() {
                stream.push(candidate);
                assert!(stream.nearest.len() <= budget);
            }
            let mut expected = BTreeMap::new();
            let mut order = candidates.clone();
            order.sort_unstable_by_key(|&(distance, tile, _)| (distance, tile));
            if order.len() > budget {
                for width in [8, 16, 32] {
                    for east in [false, true] {
                        for south in [false, true] {
                            if let Some(&(_, tile, surface)) = order.iter().find(|(_, tile, _)| {
                                tile.width == width
                                    && (tile.x.div_euclid(16) >= center.0) == east
                                    && (tile.z.div_euclid(16) >= center.1) == south
                            }) && expected.len() < budget
                            {
                                expected.insert(tile, surface);
                            }
                        }
                    }
                }
            }
            for &(_, tile, surface) in &order {
                if expected.len() == budget {
                    break;
                }
                expected.insert(tile, surface);
            }
            assert_eq!(stream.finish(), expected);
        }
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
        let view = View {
            center: (0, 0),
            radius: NonZero::new(16).unwrap(),
            full_chunk_radius: NonZero::new(16).unwrap(),
            budget: 12,
        };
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
    fn coarse_tile_never_overlaps_a_published_full_chunk() {
        let surface = Some(Surface { y: 64, material: 1 });
        let rows: Atlas = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|chunk| (chunk, [surface; 5]))
            .collect();
        let view = View {
            center: (8, 0),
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
        let view = View {
            center: (55, 0),
            radius: NonZero::new(16).unwrap(),
            full_chunk_radius: NonZero::new(16).unwrap(),
            budget: 32,
        };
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
    fn same_terrain_selects_one_tier_outside_full_chunks() {
        let surface = Some(Surface { y: 64, material: 1 });
        let mut rows = Atlas::from([
            ((0, 0), [surface; 5]),
            ((1, 0), [surface; 5]),
            ((0, 1), [surface; 5]),
            ((1, 1), [surface; 5]),
        ]);
        let select = |rows: &Atlas, x, budget| {
            View {
                center: (x, 0),
                radius: NonZero::new(16).unwrap(),
                full_chunk_radius: NonZero::new(16).unwrap(),
                budget,
            }
            .select(rows)
        };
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

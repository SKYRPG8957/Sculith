//! Bounded, two-level pathfinding for a flat grid of known cells.
//!
//! Sector components and cardinal portals are refined into a concrete route.
//! This does not promise the globally shortest route or infer terrain.
use std::{collections::VecDeque, fmt};

pub const MAX_ROUTE_SIDE: u16 = 64;
const SECTOR: i32 = 8;
const BORDER: i32 = 30_000_000;
const UNSET: usize = usize::MAX;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteBounds {
    min: [i32; 2],
    width: u16,
    depth: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteError {
    InvalidBounds,
    EndpointOutside,
    EndpointUnknown,
    EndpointBlocked,
    NoKnownRoute,
}

impl fmt::Display for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidBounds => "invalid route snapshot bounds",
            Self::EndpointOutside => "endpoint is outside the route snapshot",
            Self::EndpointUnknown => "endpoint terrain is unknown",
            Self::EndpointBlocked => "endpoint is blocked",
            Self::NoKnownRoute => "no route through the known cells",
        })
    }
}

impl std::error::Error for RouteError {}

impl RouteBounds {
    pub const fn new(min: [i32; 2], width: u16, depth: u16) -> Result<Self, RouteError> {
        if width == 0
            || depth == 0
            || width > MAX_ROUTE_SIDE
            || depth > MAX_ROUTE_SIDE
            || min[0] < -BORDER
            || min[1] < -BORDER
            || min[0] > BORDER - width as i32
            || min[1] > BORDER - depth as i32
        {
            return Err(RouteError::InvalidBounds);
        }
        Ok(Self { min, width, depth })
    }

    #[must_use]
    pub const fn min(self) -> [i32; 2] {
        self.min
    }

    #[must_use]
    pub const fn max(self) -> [i32; 2] {
        [
            self.min[0] + self.width as i32 - 1,
            self.min[1] + self.depth as i32 - 1,
        ]
    }

    const fn area(self) -> usize {
        self.width as usize * self.depth as usize
    }

    const fn at(self, index: usize) -> [i32; 2] {
        [
            self.min[0] + (index % self.width as usize) as i32,
            self.min[1] + (index / self.width as usize) as i32,
        ]
    }

    const fn index(self, [x, z]: [i32; 2]) -> Option<usize> {
        let [max_x, max_z] = self.max();
        if x < self.min[0] || z < self.min[1] || x > max_x || z > max_z {
            return None;
        }
        Some((z - self.min[1]) as usize * self.width as usize + (x - self.min[0]) as usize)
    }

    fn neighbors(self, index: usize) -> impl Iterator<Item = usize> {
        let width = usize::from(self.width);
        let column = index % width;
        [
            (column > 0).then(|| index - 1),
            (column + 1 < width).then_some(index + 1),
            (index >= width).then(|| index - width),
            (index + width < self.area()).then_some(index + width),
        ]
        .into_iter()
        .flatten()
    }

    const fn sector_of(self, index: usize) -> [i32; 2] {
        let [x, z] = self.at(index);
        [x.div_euclid(SECTOR), z.div_euclid(SECTOR)]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteCell {
    Unknown,
    Blocked,
    Walkable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateRoute {
    pub points: Vec<[i32; 2]>,
    /// Number of portals crossed from one sector component to another.
    pub portals: usize,
}

#[derive(Clone, Copy)]
struct Portal {
    target: usize,
    exit: usize,
    entry: usize,
}

pub struct HierarchicalPath {
    bounds: RouteBounds,
    cells: Vec<RouteCell>,
    component: Vec<usize>,
    portals: Vec<Vec<Portal>>,
}

impl HierarchicalPath {
    /// Calls the sampler once per cell, then builds topology without further reads.
    #[must_use]
    pub fn capture(bounds: RouteBounds, mut sample: impl FnMut([i32; 2]) -> RouteCell) -> Self {
        let cells: Vec<_> = (0..bounds.area()).map(|i| sample(bounds.at(i))).collect();
        let (component, count) = label_components(bounds, &cells);
        let portals = build_portals(bounds, &component, count);
        Self {
            bounds,
            cells,
            component,
            portals,
        }
    }

    /// Search the sector-component graph, then refine each selected portal
    /// segment without visiting unrelated components.
    pub fn plan(&self, start: [i32; 2], goal: [i32; 2]) -> Result<CandidateRoute, RouteError> {
        let first = self.endpoint(start)?;
        let last = self.endpoint(goal)?;
        let chain = self.coarse_chain(self.component[first], self.component[last])?;
        let mut previous = vec![UNSET; self.cells.len()];
        let mut points = Vec::new();
        let mut anchor = first;
        for portal in &chain {
            self.refine(anchor, portal.exit, &mut previous, &mut points)?;
            anchor = portal.entry;
        }
        self.refine(anchor, last, &mut previous, &mut points)?;
        Ok(CandidateRoute {
            points,
            portals: chain.len(),
        })
    }

    fn endpoint(&self, point: [i32; 2]) -> Result<usize, RouteError> {
        let index = self
            .bounds
            .index(point)
            .ok_or(RouteError::EndpointOutside)?;
        match self.cells[index] {
            RouteCell::Walkable => Ok(index),
            RouteCell::Blocked => Err(RouteError::EndpointBlocked),
            RouteCell::Unknown => Err(RouteError::EndpointUnknown),
        }
    }

    fn coarse_chain(&self, first: usize, last: usize) -> Result<Vec<Portal>, RouteError> {
        if first == last {
            return Ok(Vec::new());
        }
        let mut incoming = vec![None; self.portals.len()];
        let mut seen = vec![false; self.portals.len()];
        seen[first] = true;
        let mut queue = VecDeque::from([first]);
        while let Some(current) = queue.pop_front() {
            if current == last {
                break;
            }
            for &portal in &self.portals[current] {
                if !seen[portal.target] {
                    seen[portal.target] = true;
                    incoming[portal.target] = Some(portal);
                    queue.push_back(portal.target);
                }
            }
        }
        let mut chain = Vec::new();
        let mut current = last;
        while current != first {
            let portal = incoming[current].ok_or(RouteError::NoKnownRoute)?;
            chain.push(portal);
            current = self.component[portal.exit];
        }
        chain.reverse();
        Ok(chain)
    }

    fn refine(
        &self,
        first: usize,
        last: usize,
        previous: &mut [usize],
        points: &mut Vec<[i32; 2]>,
    ) -> Result<(), RouteError> {
        let component = self.component[first];
        previous[first] = first;
        let mut queue = VecDeque::from([first]);
        while let Some(cell) = queue.pop_front() {
            if cell == last {
                break;
            }
            for next in self.bounds.neighbors(cell) {
                if self.component[next] == component && previous[next] == UNSET {
                    previous[next] = cell;
                    queue.push_back(next);
                }
            }
        }
        if previous[last] == UNSET {
            return Err(RouteError::NoKnownRoute);
        }
        // The coarse chain never revisits a component, so the shared search
        // scratch needs no clearing between its disjoint refinement steps.
        let offset = points.len();
        let mut cell = last;
        loop {
            points.push(self.bounds.at(cell));
            if cell == first {
                break;
            }
            cell = previous[cell];
        }
        points[offset..].reverse();
        Ok(())
    }
}

fn label_components(bounds: RouteBounds, cells: &[RouteCell]) -> (Vec<usize>, usize) {
    let mut component = vec![UNSET; cells.len()];
    let mut queue = VecDeque::new();
    let mut count = 0;
    for first in 0..cells.len() {
        if cells[first] != RouteCell::Walkable || component[first] != UNSET {
            continue;
        }
        let sector = bounds.sector_of(first);
        component[first] = count;
        queue.push_back(first);
        while let Some(cell) = queue.pop_front() {
            for next in bounds.neighbors(cell) {
                if cells[next] == RouteCell::Walkable
                    && component[next] == UNSET
                    && bounds.sector_of(next) == sector
                {
                    component[next] = count;
                    queue.push_back(next);
                }
            }
        }
        count += 1;
    }
    (component, count)
}

fn build_portals(bounds: RouteBounds, component: &[usize], count: usize) -> Vec<Vec<Portal>> {
    let mut portals = vec![Vec::new(); count];
    for (cell, &owner) in component.iter().enumerate() {
        if owner == UNSET {
            continue;
        }
        for other in bounds.neighbors(cell) {
            let target = component[other];
            if target != UNSET && owner != target {
                portals[owner].push(Portal {
                    target,
                    exit: cell,
                    entry: other,
                });
            }
        }
    }
    for exits in &mut portals {
        exits.sort_unstable_by_key(|gate| (gate.target, gate.exit, gate.entry));
        exits.dedup_by_key(|gate| gate.target);
    }
    portals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_lobes_in_one_sector_route_around_the_sector_boundary() -> Result<(), RouteError>
    {
        let bounds = RouteBounds::new([0, 0], 16, 8)?;
        let terrain = |[x, z]: [i32; 2]| {
            if z == 3 && x < 8 {
                RouteCell::Blocked
            } else {
                RouteCell::Walkable
            }
        };
        let grid = HierarchicalPath::capture(bounds, terrain);
        let route = grid.plan([2, 1], [2, 6])?;
        assert_eq!(route.portals, 2);
        assert_eq!(route.points.first(), Some(&[2, 1]));
        assert_eq!(route.points.last(), Some(&[2, 6]));
        assert!(route.points.iter().any(|point| point[0] == 8));
        assert!(
            route
                .points
                .iter()
                .all(|&point| terrain(point) == RouteCell::Walkable)
        );
        assert!(
            route
                .points
                .windows(2)
                .all(|edge| edge[0][0].abs_diff(edge[1][0]) + edge[0][1].abs_diff(edge[1][1]) == 1)
        );
        assert_eq!(grid.plan([2, 1], [2, 6])?, route);
        Ok(())
    }

    #[test]
    fn unknown_is_never_a_portal_and_endpoints_are_distinguished() -> Result<(), RouteError> {
        let bounds = RouteBounds::new([-17, -8], 25, 17)?;
        let grid = HierarchicalPath::capture(bounds, |point| match point {
            [-8, _] => RouteCell::Unknown,
            [1, 1] => RouteCell::Blocked,
            _ => RouteCell::Walkable,
        });
        assert_eq!(grid.plan([-9, 0], [-7, 0]), Err(RouteError::NoKnownRoute));
        assert_eq!(
            grid.plan([-8, 0], [-7, 0]),
            Err(RouteError::EndpointUnknown)
        );
        assert_eq!(grid.plan([1, 1], [-7, 0]), Err(RouteError::EndpointBlocked));
        assert_eq!(
            grid.plan([i32::MIN, 0], [-7, 0]),
            Err(RouteError::EndpointOutside)
        );
        assert!(grid.plan([-16, -8], [-9, 8])?.portals > 0);
        assert_eq!(grid.plan([2, 0], [2, 0])?.points, [[2, 0]]);
        Ok(())
    }

    #[test]
    fn captures_hard_bounded_area_and_rejects_coordinate_overflow() -> Result<(), RouteError> {
        assert_eq!(
            RouteBounds::new([0, 0], 65, 1),
            Err(RouteError::InvalidBounds)
        );
        assert_eq!(
            RouteBounds::new([i32::MAX, 0], 1, 1),
            Err(RouteError::InvalidBounds)
        );
        assert_eq!(
            RouteBounds::new([29_999_970, 0], 64, 1),
            Err(RouteError::InvalidBounds)
        );
        let bounds = RouteBounds::new([29_999_936, -30_000_000], 64, 64)?;
        let mut calls = 0;
        let grid = HierarchicalPath::capture(bounds, |_| {
            calls += 1;
            RouteCell::Walkable
        });
        let route = grid.plan(bounds.min(), bounds.max())?;
        assert_eq!(calls, 4_096);
        assert_eq!(route.points.first(), Some(&bounds.min()));
        assert_eq!(route.points.last(), Some(&bounds.max()));
        assert_eq!(route.portals, 14);
        assert!(route.points.len() <= 4_096);
        Ok(())
    }

    #[test]
    fn hierarchy_has_same_reachability_as_flat_reference() -> Result<(), RouteError> {
        let bounds = RouteBounds::new([-9, -9], 20, 20)?;
        let first = bounds.min();
        let goal = bounds.max();
        let end = bounds.area() - 1;
        let mut state = 0x4a85_6171u32;
        for _ in 0..40 {
            let mut cells = vec![RouteCell::Walkable; bounds.area()];
            for cell in &mut cells {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *cell = match state >> 29 {
                    0 => RouteCell::Unknown,
                    1 => RouteCell::Blocked,
                    _ => RouteCell::Walkable,
                };
            }
            cells[0] = RouteCell::Walkable;
            cells[end] = RouteCell::Walkable;
            let mut reached = vec![false; bounds.area()];
            reached[0] = true;
            let mut queue = VecDeque::from([0]);
            while let Some(cell) = queue.pop_front() {
                for next in bounds.neighbors(cell) {
                    if cells[next] == RouteCell::Walkable && !reached[next] {
                        reached[next] = true;
                        queue.push_back(next);
                    }
                }
            }
            let grid = HierarchicalPath::capture(bounds, |point| {
                bounds
                    .index(point)
                    .map_or(RouteCell::Unknown, |index| cells[index])
            });
            assert_eq!(grid.plan(first, goal).is_ok(), reached[end]);
        }
        Ok(())
    }
}

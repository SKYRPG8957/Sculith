//! Conservative CPU predicates for optional render representations.
//!
//! Nothing here grants permission to suppress simulation, collision, or baseline
//! tracking packets. Occlusion requires a trusted view and opaque bounds.

#[derive(Clone, Copy, Debug)]
pub struct Aabb {
    min: [f64; 3],
    max: [f64; 3],
}

impl Aabb {
    #[must_use]
    pub fn new(min: [f64; 3], max: [f64; 3]) -> Option<Self> {
        (0..3)
            .all(|i| min[i].is_finite() && max[i].is_finite() && min[i] <= max[i])
            .then_some(Self { min, max })
    }
}

/// Planes have inward-facing normals, in the same space as the bounds.
/// Returns true only if the entire AABB is strictly outside a valid plane.
#[must_use]
pub fn outside_frustum(bounds: Aabb, planes: &[[f64; 4]; 6]) -> bool {
    planes.iter().any(|plane| {
        let mut support = plane[3];
        let mut magnitude = plane[3].abs();
        let mut has_normal = false;
        for (index, &normal) in plane[..3].iter().enumerate() {
            has_normal |= normal != 0.0;
            let edge = if normal < 0.0 {
                bounds.min[index]
            } else {
                bounds.max[index]
            };
            let term = normal * edge;
            support += term;
            magnitude += term.abs();
        }
        has_normal
            && support.is_finite()
            && magnitude.is_finite()
            && support < -16.0 * f64::EPSILON * magnitude
    })
}

#[derive(Clone, Copy, Debug)]
pub struct ScreenBounds {
    min: [f64; 2],
    max: [f64; 2],
    near: f64,
    far: f64,
}

impl ScreenBounds {
    /// Bounds in a common screen space; depth increases away from the camera.
    #[must_use]
    pub fn new(min: [f64; 2], max: [f64; 2], near: f64, far: f64) -> Option<Self> {
        (near.is_finite()
            && far.is_finite()
            && near > 0.0
            && far >= near
            && (0..2).all(|i| min[i].is_finite() && max[i].is_finite() && min[i] < max[i]))
        .then_some(Self {
            min,
            max,
            near,
            far,
        })
    }

    /// The caller certifies that every sample inside this occluder rectangle is opaque.
    /// The bounds of a projected mesh are not themselves proof of opaque coverage.
    #[must_use]
    pub fn hides(self, target: Self) -> bool {
        let depth_epsilon = 16.0 * f64::EPSILON * target.near.max(self.far);
        self.far + depth_epsilon < target.near
            && (0..2).all(|i| self.min[i] < target.min[i] && self.max[i] > target.max[i])
    }
}

/// Three-way answer for a graph of confirmed open portals in a sealed map.
///
/// Incomplete graphs (unloaded cells, unknown or changed door state) cannot hide anything.
/// Edges are directed; undirected portals must be supplied in both directions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reachability {
    Reachable,
    Disconnected,
    Unknown,
}

/// Bounded graph traversal. If the work limit or index validity is uncertain,
/// return Unknown. The caller may hide only on Disconnected.
#[must_use]
pub fn portal_reachability(
    open_neighbors: &[&[usize]],
    start: usize,
    target: usize,
    graph_is_complete: bool,
    budget: usize,
) -> Reachability {
    const MAX_CELLS: usize = 4096;
    let count = open_neighbors.len();
    if !graph_is_complete || count > MAX_CELLS || start >= count || target >= count {
        return Reachability::Unknown;
    }
    let mut reached = vec![false; count];
    let mut pending = vec![start];
    reached[start] = true;
    let mut remaining = budget.min(16_384);
    while let Some(cell) = pending.pop() {
        if cell == target {
            return Reachability::Reachable;
        }
        for &next in open_neighbors[cell] {
            if remaining == 0 || next >= count {
                return Reachability::Unknown;
            }
            remaining -= 1;
            if !reached[next] {
                reached[next] = true;
                pending.push(next);
            }
        }
    }
    Reachability::Disconnected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frustum_accepts_intersection_and_tangency() {
        let planes = [[1.0, 0.0, 0.0, 0.0]; 6];
        let outside = Aabb::new([-3.0; 3], [-2.0; 3]).unwrap();
        let touching = Aabb::new([-3.0; 3], [0.0; 3]).unwrap();
        let crossing = Aabb::new([-3.0; 3], [1.0; 3]).unwrap();
        assert!(outside_frustum(outside, &planes));
        assert!(!outside_frustum(touching, &planes));
        assert!(!outside_frustum(crossing, &planes));
        assert!(!outside_frustum(outside, &[[0.0, 0.0, 0.0, -1.0]; 6]));
    }

    #[test]
    fn occlusion_requires_opaque_extent_and_strict_depth() {
        let target = ScreenBounds::new([1.0; 2], [2.0; 2], 5.0, 6.0).unwrap();
        let front = ScreenBounds::new([0.0; 2], [3.0; 2], 2.0, 4.0).unwrap();
        let intersect = ScreenBounds::new([0.0; 2], [3.0; 2], 3.0, 5.5).unwrap();
        let partial = ScreenBounds::new([0.0; 2], [1.8; 2], 2.0, 4.0).unwrap();
        let touch = ScreenBounds::new([0.0; 2], [2.0; 2], 2.0, 4.0).unwrap();
        assert!(front.hides(target));
        assert!(!target.hides(front));
        assert!(!intersect.hides(target));
        assert!(!partial.hides(target));
        assert!(!touch.hides(target));
        assert!(ScreenBounds::new([0.0; 2], [3.0; 2], 0.0, 5.0).is_none());
    }

    #[test]
    fn portal_reachability_handles_closed_edges_cycles_and_budget() {
        let graph: &[&[usize]] = &[&[1], &[0, 2], &[1], &[]];
        assert_eq!(
            portal_reachability(graph, 0, 2, true, 8),
            Reachability::Reachable
        );
        assert_eq!(
            portal_reachability(graph, 0, 3, true, 8),
            Reachability::Disconnected
        );
        assert_eq!(
            portal_reachability(graph, 0, 3, false, 8),
            Reachability::Unknown
        );
        assert_eq!(
            portal_reachability(graph, 0, 3, true, 1),
            Reachability::Unknown
        );
        assert_eq!(
            portal_reachability(&[&[3], &[]], 0, 1, true, 8),
            Reachability::Unknown
        );
    }
}

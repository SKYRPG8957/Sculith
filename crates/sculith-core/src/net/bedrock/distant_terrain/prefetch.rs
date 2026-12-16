//! Candidate selection for opt-in summary prefetch, independent of chunk I/O.
use super::region::Grid;

const MAX_LOOKAHEAD_CHUNKS: i32 = 4;
const WORLD_CHUNK_EDGE: i32 = 1_875_000;

/// Predict one region crossing from an observed adjacent movement. The
/// prediction is outside the current survey rectangle, not merely ahead
/// among existing work. For a diagonal, the first cardinal edge to cross
/// wins. Returns none for stationary/teleport/invalid input.
pub(super) fn forward_region(previous: Grid, center: Grid, radius: u8) -> Option<Grid> {
    if [previous.0, previous.1, center.0, center.1]
        .into_iter()
        .any(|c| !(-WORLD_CHUNK_EDGE..=WORLD_CHUNK_EDGE).contains(&c))
    {
        return None;
    }
    let dx = center.0 - previous.0;
    let dz = center.1 - previous.1;
    if (dx == 0 && dz == 0) || dx.abs() > 1 || dz.abs() > 1 {
        return None;
    }
    let reach = i32::from(radius) * 4 + 2;
    let crossing = |coord: i32, step: i32| {
        if step == 0 {
            return None;
        }
        let edge = coord + reach * step;
        if !(-WORLD_CHUNK_EDGE..=WORLD_CHUNK_EDGE).contains(&edge) {
            return None;
        }
        let here = edge.div_euclid(32);
        let ahead = (edge + MAX_LOOKAHEAD_CHUNKS * step)
            .clamp(-WORLD_CHUNK_EDGE, WORLD_CHUNK_EDGE)
            .div_euclid(32);
        if ahead == here {
            return None;
        }
        let offset = edge.rem_euclid(32);
        let steps = if step > 0 { 32 - offset } else { offset + 1 };
        Some((ahead, steps))
    };
    let x = crossing(center.0, dx);
    let z = crossing(center.1, dz);
    // With only one warm slot, choose whichever edge enters demand first.
    // Keep X as the tie-break so equal moves produce a stable result.
    match (x, z) {
        (Some((x, xs)), Some((_, zs))) if xs <= zs => Some((x, center.1.div_euclid(32))),
        (_, Some((z, _))) => Some((center.0.div_euclid(32), z)),
        (Some((x, _)), None) => Some((x, center.1.div_euclid(32))),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prediction_is_a_new_region_at_the_frontier_both_directions() {
        assert_eq!(forward_region((24, 0), (25, 0), 1), Some((1, 0)));
        assert_eq!(forward_region((-24, -1), (-25, -1), 1), Some((-2, -1)));
        assert_eq!(forward_region((0, 0), (1, 0), 1), None);
    }

    #[test]
    fn diagonal_motion_warms_the_first_axis_to_enter_demand() {
        assert_eq!(forward_region((21, 24), (22, 25), 1), Some((0, 1)));
        assert_eq!(forward_region((24, 21), (25, 22), 1), Some((1, 0)));
        assert_eq!(forward_region((24, 24), (25, 25), 1), Some((1, 0)));
        assert_eq!(forward_region((-22, -24), (-23, -25), 1), Some((-1, -2)));
    }

    #[test]
    fn signed_world_edge_regions_are_eligible_but_not_beyond_the_border() {
        assert_eq!(
            forward_region((-1_874_969, 0), (-1_874_970, 0), 1),
            Some((-58_594, 0))
        );
        assert_eq!(
            forward_region((1_874_968, 0), (1_874_969, 0), 1),
            Some((58_593, 0))
        );
        assert_eq!(forward_region((-1_874_998, 0), (-1_874_999, 0), 1), None);
        assert_eq!(forward_region((1_874_998, 0), (1_874_999, 0), 1), None);
    }

    #[test]
    fn only_adjacent_valid_moves_can_trigger_read() {
        assert_eq!(forward_region((25, 0), (25, 0), 1), None);
        assert_eq!(forward_region((2, 0), (25, 0), 1), None);
        assert_eq!(forward_region((i32::MIN, 0), (i32::MAX, 0), 1), None);
    }
}

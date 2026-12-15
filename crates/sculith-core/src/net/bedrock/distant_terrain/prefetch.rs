//! Candidate selection for opt-in summary prefetch, independent of chunk I/O.
use super::region::Grid;

const MAX_LOOKAHEAD_CHUNKS: i32 = 4;
const LAST_REGION: u32 = 58_593;

/// Predict one region crossing from an observed adjacent movement. The
/// prediction is outside the current survey rectangle, not merely ahead
/// among existing work. Returns none for stationary/teleport/invalid input.
pub(super) fn forward_region(previous: Grid, center: Grid, radius: u8) -> Option<Grid> {
    const BORDER: u32 = 1_875_000;
    if [previous.0, previous.1, center.0, center.1]
        .into_iter()
        .any(|c| c.unsigned_abs() > BORDER)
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
        let ahead = (edge + MAX_LOOKAHEAD_CHUNKS * step).div_euclid(32);
        (ahead != edge.div_euclid(32) && ahead.unsigned_abs() <= LAST_REGION).then_some(ahead)
    };
    crossing(center.0, dx)
        .map(|x| (x, center.1.div_euclid(32)))
        .or_else(|| crossing(center.1, dz).map(|z| (center.0.div_euclid(32), z)))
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
    fn only_adjacent_valid_moves_can_trigger_read() {
        assert_eq!(forward_region((25, 0), (25, 0), 1), None);
        assert_eq!(forward_region((2, 0), (25, 0), 1), None);
        assert_eq!(forward_region((i32::MIN, 0), (i32::MAX, 0), 1), None);
    }
}

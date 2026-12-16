//! Short-lived direction hint; it never creates chunk demand or requests I/O.

#[derive(Debug, Default)]
pub(super) struct DirectionHint {
    previous: Option<[i32; 2]>,
    delta: [i64; 2],
    remaining: u8,
}

impl DirectionHint {
    pub(super) fn observe(&mut self, center: [i32; 2]) {
        if let Some(previous) = self.previous.replace(center) {
            let dx = i64::from(center[0]) - i64::from(previous[0]);
            let dz = i64::from(center[1]) - i64::from(previous[1]);
            if dx == 0 && dz == 0 {
                self.remaining = self.remaining.saturating_sub(1);
            } else if dx.abs() <= 1 && dz.abs() <= 1 {
                self.delta = [dx, dz];
                self.remaining = 6;
            } else {
                // A larger jump should not leave a stale prediction.
                self.remaining = 0;
            }
        }
    }

    pub(super) fn key(&self, position: [i32; 2], center: [i32; 2]) -> (u128, i64, i32, i32) {
        let dx = i64::from(position[0]) - i64::from(center[0]);
        let dz = i64::from(position[1]) - i64::from(center[1]);
        let x = u128::from(dx.unsigned_abs());
        let z = u128::from(dz.unsigned_abs());
        let ahead = if self.remaining == 0 {
            0
        } else {
            dx * self.delta[0] + dz * self.delta[1]
        };
        // Forward-facing columns only win at equal distance. In particular,
        // no far prediction can advance ahead of the player's own column.
        (x * x + z * z, -ahead, position[0], position[1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_precedes_forward_and_forward_breaks_distance_ties() {
        let mut hint = DirectionHint::default();
        hint.observe([-3, 0]);
        hint.observe([-2, 0]);
        let center = [-2, 0];
        assert!(hint.key(center, center) < hint.key([-1, 0], center));
        assert!(hint.key([-1, 0], center) < hint.key([-3, 0], center));
    }

    #[test]
    fn stops_reversals_and_large_jumps_update_the_hint() {
        let mut hint = DirectionHint::default();
        hint.observe([-1, 0]);
        hint.observe([0, 0]);
        for _ in 0..6 {
            hint.observe([0, 0]);
        }
        assert!(hint.key([-1, 0], [0, 0]) < hint.key([1, 0], [0, 0]));
        hint.observe([1, 0]);
        hint.observe([0, 0]);
        assert!(hint.key([-1, 0], [0, 0]) < hint.key([1, 0], [0, 0]));
        hint.observe([100, 0]);
        assert!(hint.key([99, 0], [100, 0]) < hint.key([101, 0], [100, 0]));
    }

    #[test]
    fn extreme_world_coordinates_do_not_overflow() {
        let mut hint = DirectionHint::default();
        hint.observe([i32::MIN, i32::MIN]);
        hint.observe([i32::MAX, i32::MAX]);
        assert!(hint.key([i32::MIN, i32::MIN], [i32::MAX, i32::MAX]).0 > u128::from(u64::MAX));
    }
}

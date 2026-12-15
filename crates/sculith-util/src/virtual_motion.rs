//! Opt-in, bounded ground motion for plugin-owned carts and props.
//!
//! These limits apply to coarse cached surface samples, not live collisions.
use serde::{Deserialize, Serialize};

pub const SUBBLOCKS: u16 = 256;
pub const MAX_CELLS_PER_STEP: u8 = 4;
const MAX_SPEED: u16 = SUBBLOCKS * MAX_CELLS_PER_STEP as u16;
const MAX_GRADE: u8 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidProfile {
    Speed,
    Acceleration,
    Grade,
}

/// Horizontal units are 1/256 block per host step, not wall-clock rates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroundProfile {
    speed: u16,
    acceleration: u16,
    ascent: u8,
    descent: u8,
}

impl GroundProfile {
    pub const fn new(
        speed: u16,
        acceleration: u16,
        ascent: u8,
        descent: u8,
    ) -> Result<Self, InvalidProfile> {
        if speed == 0 || speed > MAX_SPEED {
            return Err(InvalidProfile::Speed);
        }
        if acceleration == 0 || acceleration > speed {
            return Err(InvalidProfile::Acceleration);
        }
        if ascent > MAX_GRADE || descent > MAX_GRADE {
            return Err(InvalidProfile::Grade);
        }
        Ok(Self {
            speed,
            acceleration,
            ascent,
            descent,
        })
    }

    pub(crate) fn available(self, previous: GroundMotion) -> (u8, GroundMotion) {
        let speed = previous
            .speed
            .saturating_add(self.acceleration)
            .min(self.speed);
        let travel = speed + previous.remainder.min(SUBBLOCKS - 1);
        (
            (travel / SUBBLOCKS) as u8,
            GroundMotion {
                speed,
                remainder: travel % SUBBLOCKS,
            },
        )
    }

    pub(crate) const fn allows_grade(self, current: i32, next: i32) -> bool {
        let allowed = if next >= current {
            self.ascent
        } else {
            self.descent
        };
        next.abs_diff(current) <= allowed as u32
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroundDelay {
    Accelerating,
    TerrainUnknown,
    GradeBlocked,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct GroundMotion {
    speed: u16,
    remainder: u16,
}

impl GroundMotion {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde evaluates its skip_serializing_if predicate on a reference"
    )]
    pub(crate) const fn is_resting(&self) -> bool {
        self.speed == 0 && self.remainder == 0
    }

    pub(crate) const fn is_valid(self) -> bool {
        self.speed <= MAX_SPEED
            && self.remainder < SUBBLOCKS
            && (self.speed != 0 || self.remainder == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incoherent_or_unbounded_profiles() {
        assert_eq!(
            GroundProfile::new(MAX_SPEED + 1, 1, 0, 0),
            Err(InvalidProfile::Speed)
        );
        assert_eq!(
            GroundProfile::new(SUBBLOCKS, SUBBLOCKS + 1, 0, 0),
            Err(InvalidProfile::Acceleration)
        );
        assert_eq!(
            GroundProfile::new(SUBBLOCKS, 1, MAX_GRADE + 1, 0),
            Err(InvalidProfile::Grade)
        );
        assert!(GroundProfile::new(MAX_SPEED, MAX_SPEED, 0, 0).is_ok());
    }
}

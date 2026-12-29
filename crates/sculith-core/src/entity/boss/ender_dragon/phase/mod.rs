use crate::entity::boss::ender_dragon::EnderDragonEntity;
use sculith_util::math::vector3::Vector3;
use std::sync::Arc;

mod charging;
mod circling;
mod dying;
mod hovering;
mod landing;
mod landing_approach;
mod sit_attacking;
mod sit_breathing;
mod sit_scanning;
mod strafing;
mod taking_off;

pub use charging::ChargingPhase;
pub use circling::CirclingPhase;
pub use dying::DyingPhase;
pub use hovering::HoveringPhase;
pub use landing::LandingPhase;
pub use landing_approach::LandingApproachPhase;
pub use sit_attacking::SitAttackingPhase;
pub use sit_breathing::SitBreathingPhase;
pub use sit_scanning::SitScanningPhase;
pub use strafing::StrafingPhase;
pub use taking_off::TakingOffPhase;

pub trait Phase: Send + Sync {
    fn get_type(&self) -> EnderDragonPhase;
    fn tick(&self, dragon: &EnderDragonEntity);
    fn begin(&self, _dragon: &EnderDragonEntity) {}
    fn end(&self, _dragon: &EnderDragonEntity) {}
    fn is_sitting(&self) -> bool {
        self.get_type().is_sitting()
    }
    fn get_fly_speed(&self) -> f32 {
        0.6
    }
    fn get_turn_speed(&self, horizontal_speed: f32) -> f32 {
        let speed = horizontal_speed + 1.0;
        0.7 / speed.min(40.0) / speed
    }
    fn get_fly_target_location(&self) -> Option<Vector3<f64>> {
        None
    }
}

/// The discriminants are Java's tracked phase IDs and index the phase table below.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EnderDragonPhase {
    #[default]
    Circling = 0,
    Strafing = 1,
    LandingApproach = 2,
    Landing = 3,
    TakingOff = 4,
    SitBreathing = 5,
    SitScanning = 6,
    SitAttacking = 7,
    Charging = 8,
    Dying = 9,
    Hovering = 10,
}

impl EnderDragonPhase {
    #[must_use]
    pub const fn is_sitting(self) -> bool {
        matches!(
            self,
            Self::SitScanning | Self::SitAttacking | Self::SitBreathing
        )
    }

    #[must_use]
    pub const fn network_id(self) -> i32 {
        self as i32
    }
}

pub struct PhaseManager {
    phases: [Arc<dyn Phase>; 11],
}

impl Default for PhaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PhaseManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            phases: [
                Arc::new(CirclingPhase),
                Arc::new(StrafingPhase),
                Arc::new(LandingApproachPhase),
                Arc::new(LandingPhase),
                Arc::new(TakingOffPhase),
                Arc::new(SitBreathingPhase),
                Arc::new(SitScanningPhase),
                Arc::new(SitAttackingPhase),
                Arc::new(ChargingPhase),
                Arc::new(DyingPhase),
                Arc::new(HoveringPhase),
            ],
        }
    }

    pub(super) fn phase_from_id(&self, id: i32) -> Option<EnderDragonPhase> {
        let index = usize::try_from(id).ok()?;
        Some(self.phases.get(index)?.get_type())
    }

    #[must_use]
    pub fn get_phase(&self, phase_type: EnderDragonPhase) -> Arc<dyn Phase> {
        self.phases[phase_type as usize].clone()
    }
}

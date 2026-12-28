pub mod engine;
pub mod storage;

pub use engine::LightEngine;

pub mod runtime;
pub use runtime::DynamicLightEngine;

use sculith_data::{BlockDirection, BlockState};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum SkyShape {
    Open,
    Bottom,
    Solid,
}

/// A daylight detector or lower slab has open space at the top of its cell.
/// The bottom face blocks light crossing that face, without shading the cell itself.
#[inline]
pub(crate) const fn sky_filter(state: &BlockState) -> (u8, SkyShape) {
    if state.opacity == 0
        && state.can_occlude()
        && state.sided_transparency()
        && state.is_side_solid(BlockDirection::Down)
        && !state.is_side_solid(BlockDirection::Up)
    {
        return (0, SkyShape::Bottom);
    }
    let opacity = if state.opacity == 0 && state.can_occlude() {
        1
    } else {
        state.opacity
    };
    let shape = if state.is_solid_render() {
        SkyShape::Solid
    } else {
        SkyShape::Open
    };
    (opacity, shape)
}

use sculith_macros::sculith_block;

use crate::block::BlockBehaviour;

#[sculith_block("minecraft:tinted_glass")]
pub struct TintedGlassBlock;

impl BlockBehaviour for TintedGlassBlock {}

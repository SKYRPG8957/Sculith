use sculith_macros::sculith_block;

use crate::block::{BlockBehaviour, PathComputationType};

#[sculith_block("minecraft:soul_sand")]
pub struct SoulSandBlock;

impl BlockBehaviour for SoulSandBlock {
    fn is_pathfindable(
        &self,
        _state: &sculith_data::BlockState,
        _computation_type: PathComputationType,
    ) -> bool {
        false
    }
}

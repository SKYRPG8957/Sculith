use sculith_macros::sculith_block;

use crate::block::{BlockBehaviour, PathComputationType};

#[sculith_block("minecraft:mud")]
pub struct MudBlock;

impl BlockBehaviour for MudBlock {
    fn is_pathfindable(
        &self,
        _state: &sculith_data::BlockState,
        _computation_type: PathComputationType,
    ) -> bool {
        false
    }
}

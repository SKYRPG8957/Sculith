use crate::block::{BlockBehaviour, OnPlaceArgs};
use sculith_data::BlockStateId;
use sculith_data::block_properties::WallTorchLikeProperties;
use sculith_macros::sculith_block_from_tag;

#[sculith_block_from_tag("minecraft:glazed_terracotta")]
pub struct GlazedTerracottaBlock;

impl BlockBehaviour for GlazedTerracottaBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut prop = WallTorchLikeProperties::default(args.block);
        prop.facing = args
            .player
            .living_entity
            .entity
            .get_horizontal_facing()
            .opposite();
        prop.to_state_id(args.block)
    }
}

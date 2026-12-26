use super::ignition::Ignition;
use crate::{
    block::registry::BlockActionResult,
    entity::player::Player,
    item::{ItemBehaviour, ItemMetadata},
    server::Server,
};
use sculith_data::{Block, BlockDirection, item::Item, item_stack::ItemStack};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

pub struct FireChargeItem;

impl ItemMetadata for FireChargeItem {
    fn ids() -> Box<[u16]> {
        [Item::FIRE_CHARGE.id].into()
    }
}

impl ItemBehaviour for FireChargeItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        Ignition::use_from_player(item, player, location, face, block)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

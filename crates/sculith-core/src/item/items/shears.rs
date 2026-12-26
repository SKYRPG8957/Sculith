use std::any::Any;

use crate::block::registry::BlockActionResult;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use sculith_data::block_properties::BlockProperties;
use sculith_data::block_properties::CaveVinesLikeProperties;
use sculith_data::block_properties::KelpLikeProperties;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::{Block, BlockDirection, BlockStateId};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

pub struct ShearsItem;

impl ItemMetadata for ShearsItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::SHEARS.id])
    }
}

impl ItemBehaviour for ShearsItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        let state_id = world.get_block_state_id(&location);

        handle_growing_plant(item, player, &location, block, state_id)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn handle_growing_plant(
    item: &mut ItemStack,
    player: &Player,
    location: &BlockPos,
    block: &Block,
    state_id: BlockStateId,
) -> BlockActionResult {
    let new_state_id = if KelpLikeProperties::handles_block_id(block.id) {
        let mut props = KelpLikeProperties::from_state_id(state_id);
        if props.age >= 25 {
            return BlockActionResult::Pass;
        }
        props.age = 25;
        props.to_state_id(block)
    } else if CaveVinesLikeProperties::handles_block_id(block.id) {
        let mut props = CaveVinesLikeProperties::from_state_id(state_id);
        if props.age >= 25 {
            return BlockActionResult::Pass;
        }
        props.age = 25;
        props.to_state_id(block)
    } else {
        return BlockActionResult::Pass;
    };

    let world = player.world();
    if state_id.to_block() != block
        || !world.set_block_from_item(
            player,
            *location,
            state_id,
            new_state_id,
            BlockFlags::NOTIFY_ALL,
        )
    {
        return BlockActionResult::Fail;
    }
    world.emit_game_event(GameEvent::BlockChange.name(), location.to_f64());
    world.play_sound(
        Sound::BlockGrowingPlantCrop,
        SoundCategory::Blocks,
        &location.to_f64(),
    );
    if player.gamemode.load() != sculith_util::GameMode::Creative {
        let _ = item.damage_item(1);
    }
    BlockActionResult::Success
}

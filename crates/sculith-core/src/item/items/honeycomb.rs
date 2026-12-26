use std::sync::Arc;

use crate::block::UseWithItemArgs;
use crate::block::entities::BlockEntity;
use crate::block::registry::BlockActionResult;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use crate::world::World;
use sculith_data::block_transformer::get_waxed;
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockDirection};
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

pub struct HoneyCombItem;

impl ItemMetadata for HoneyCombItem {
    fn ids() -> Box<[u16]> {
        [Item::HONEYCOMB.id].into()
    }
}

impl ItemBehaviour for HoneyCombItem {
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
        let result = wax_block(&world, Some(player), location, block);
        if result.consumes_action() {
            item.decrement_unless_creative(player.gamemode.load(), 1);
        }
        result
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Waxes the block at `location` if it has a waxed equivalent, emitting the wax
/// particles and sound on success.
pub(crate) fn try_wax_block(world: &Arc<World>, location: BlockPos, block: &Block) -> bool {
    wax_block(world, None, location, block).consumes_action()
}

fn wax_block(
    world: &Arc<World>,
    player: Option<&Player>,
    location: BlockPos,
    block: &Block,
) -> BlockActionResult {
    let Some(replacement) = get_waxed(block.id) else {
        return BlockActionResult::Pass;
    };
    let Some(state) = world
        .get_block_state_id_if_loaded(&location)
        .filter(|s| s.to_block() == block)
    else {
        return BlockActionResult::Fail;
    };
    let next = replacement.to_block().with_properties_of(block, state);
    let Some(changed) = super::transform::apply(world, player, location, state, next) else {
        return BlockActionResult::Fail;
    };
    for pos in std::iter::once(location).chain(changed.other_chest) {
        world.emit_game_event(GameEvent::BlockChange.name(), pos.to_f64());
        world.sync_world_event(WorldEvent::ParticlesWaxOn, pos, 0);
    }
    world.play_sound(
        Sound::ItemHoneycombWaxOn,
        SoundCategory::Blocks,
        &location.to_f64(),
    );
    BlockActionResult::Success
}

impl HoneyCombItem {
    pub fn apply_to_sign(
        &self,
        args: &UseWithItemArgs<'_>,
        block_entity: &Arc<dyn BlockEntity>,
        sign_entity: &crate::block::entities::sign::SignEntityRef<'_>,
    ) -> BlockActionResult {
        if sign_entity.is_waxed() {
            return BlockActionResult::PassToDefaultBlockAction;
        }
        sign_entity.set_waxed(true);

        args.world.update_block_entity(block_entity);
        args.world
            .sync_world_event(WorldEvent::ParticlesWaxOn, *args.position, 0);
        args.world.play_sound(
            Sound::ItemHoneycombWaxOn,
            SoundCategory::Blocks,
            &args.position.to_f64(),
        );

        BlockActionResult::Success
    }
}

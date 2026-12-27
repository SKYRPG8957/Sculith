use std::sync::Arc;

use sculith_data::BlockStateId;
use sculith_data::block_properties::{VaultLikeProperties, VaultState};
use sculith_macros::sculith_block;

use crate::block::entities::vault::VaultBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::block::{BlockBehaviour, OnPlaceArgs, PlacedArgs, UseWithItemArgs};

#[sculith_block("minecraft:vault")]
pub struct VaultBlock;

impl BlockBehaviour for VaultBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = VaultLikeProperties::default(args.block);
        props.facing = args
            .player
            .living_entity
            .entity
            .get_horizontal_facing()
            .opposite();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let entity = VaultBlockEntity::new(*args.position);
        args.world.add_block_entity(Arc::new(entity));
    }

    fn use_with_item(&self, mut args: UseWithItemArgs<'_>) -> BlockActionResult {
        if args.item_stack.is_empty() {
            return BlockActionResult::PassToDefaultBlockAction;
        }
        let (block, state) = args.world.get_block_and_state_id(args.position);
        if block != args.block
            || VaultLikeProperties::from_state_id(state).vault_state != VaultState::Active
        {
            return BlockActionResult::PassToDefaultBlockAction;
        }
        let Some(block_entity) = args.world.get_block_entity(args.position) else {
            return BlockActionResult::PassToDefaultBlockAction;
        };
        let Some(vault) = block_entity.as_any().downcast_ref::<VaultBlockEntity>() else {
            return BlockActionResult::PassToDefaultBlockAction;
        };
        vault.insert_key(&mut args);
        BlockActionResult::SuccessServer
    }
}

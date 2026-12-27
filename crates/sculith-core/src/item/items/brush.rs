use crate::{
    block::{blocks::brushable_block::BrushableBlock, registry::BlockActionResult},
    entity::{
        EntityBase,
        player::{ItemUseSnapshot, Player},
    },
    item::{ItemBehaviour, ItemMetadata},
    server::Server,
};
use sculith_data::{
    Block, BlockDirection,
    data_component_impl::EquipmentSlot,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
};
use sculith_util::{
    Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use std::{any::Any, sync::PoisonError};

pub struct BrushItem;

impl ItemMetadata for BrushItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::BRUSH.id])
    }
}

impl BrushItem {
    pub const USE_DURATION: i32 = 200;

    fn active_hand(player: &Player) -> Option<Hand> {
        *player
            .living_entity
            .active_hand
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ItemBehaviour for BrushItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        if !server.content.item(&Item::BRUSH)
            || !player.may_apply_item_to_block(item, block)
            || world.item_build_access(player, location).is_none()
            || world.get_block(&location) != block
        {
            return BlockActionResult::Fail;
        }
        let Some(hand) = [Hand::Right, Hand::Left].into_iter().find(|hand| {
            let held = player.inventory.get_stack_in_hand(*hand);
            held.uid == item.uid && held.are_equal(item)
        }) else {
            return BlockActionResult::Fail;
        };
        // Bedrock can repeat UseItem transactions while the button is held.
        let running = Self::active_hand(player) == Some(hand)
            && player
                .living_entity
                .item_in_use
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|active| active.uid == item.uid && active.are_equal(item));
        if !running {
            player
                .living_entity
                .set_active_hand(hand, item.clone(), Self::USE_DURATION);
        }
        BlockActionResult::Consume
    }

    fn on_use_tick(&self, stack: &ItemStack, user: &dyn EntityBase, remaining_use_ticks: i32) {
        let Some(player) = user.get_player() else {
            return;
        };
        let Some(hand) = Self::active_hand(player) else {
            return;
        };
        let held = ItemUseSnapshot::new(player, hand);
        if !player.living_entity.is_alive()
            || held.stack.uid != stack.uid
            || !held.stack.are_equal(stack)
        {
            player.living_entity.clear_active_hand();
            return;
        }
        let world = held.world();
        let (start, end) = self.get_start_and_end_pos(player);
        let Some((pos, face, _)) = world.ray_trace_block(start, end, false) else {
            player.living_entity.clear_active_hand();
            return;
        };
        // Java BrushItem.onUseTick starts the first sweep five ticks into a hold.
        if (Self::USE_DURATION - remaining_use_ticks + 1) % 10 != 5 {
            return;
        }
        let block = world.get_block(&pos);
        if !BrushableBlock::supports(block) {
            world.play_sound(
                Sound::ItemBrushBrushingGeneric,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
            );
            return;
        }
        let slot = match hand {
            Hand::Right => EquipmentSlot::MAIN_HAND,
            Hand::Left => EquipmentSlot::OFF_HAND,
        };
        let Some(index) = player.inventory.equipment_slot_index(&slot) else {
            return;
        };
        if BrushableBlock::stroke(world, &pos, block, face, Some((player, &held)))
            && held.unchanged(player)
        {
            player.damage_inventory_slot(&slot, index, &held.stack, 1);
        }
    }

    fn get_use_duration(&self) -> i32 {
        Self::USE_DURATION
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests;

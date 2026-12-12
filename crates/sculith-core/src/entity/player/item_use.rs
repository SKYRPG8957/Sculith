use std::sync::Arc;

use sculith_data::{
    Block, BlockStateId,
    data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl},
    entity::EntityType,
    item_stack::ItemStack,
};
use sculith_inventory::{
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandler},
};
use sculith_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer, java::client::play::CSetPlayerInventory,
};
use sculith_util::{GameMode, Hand, math::position::BlockPos};

use crate::{
    block::{BlockPlacement, blocks::doors::door_companion},
    plugin::player::player_interact_event::{InteractAction, PlayerInteractEvent},
    server::Server,
    world::World,
};

use super::Player;

pub struct ItemUseSnapshot {
    pub(crate) stack: ItemStack,
    hand: Hand,
    selected: u8,
    mode: GameMode,
    world: Arc<World>,
}

impl ItemUseSnapshot {
    pub(crate) fn new(player: &Player, hand: Hand) -> Self {
        Self {
            stack: player.inventory.get_stack_in_hand(hand),
            hand,
            selected: player.inventory.get_selected_slot(),
            mode: player.gamemode.load(),
            world: player.world(),
        }
    }

    pub(crate) const fn world(&self) -> &Arc<World> {
        &self.world
    }

    /// Checks the clicked block and held item after the interaction callback.
    pub(crate) fn block_interaction(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        placement: &BlockPlacement,
    ) -> Option<&'static Block> {
        let position = placement.clicked_pos;
        let adjacent = position.offset(placement.clicked_face.to_offset());
        let (block, state) = self.world.get_block_and_state_id(&position);
        let accepted = if !server.content.item(self.stack.item) {
            false
        } else if server.plugin_manager.has_handlers::<PlayerInteractEvent>() {
            let adjacent_state = self.world.get_block_state_id(&adjacent);
            let companion = door_companion(position, state)
                .filter(|&pos| pos != adjacent)
                .map(|pos| (pos, self.world.get_block_state_id(&pos)));
            let mut event = PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                block,
                Some(position),
            );
            server.plugin_manager.fire_blocking(server, &mut event);
            !event.cancelled
                && self.world.get_block_state_id(&position) == state
                && self.world.get_block_state_id(&adjacent) == adjacent_state
                && companion.is_none_or(|(pos, old)| self.world.get_block_state_id(&pos) == old)
        } else {
            true
        };

        let in_reach = player.can_interact_with_block_at(&position, 1.0);
        if accepted && in_reach && self.unchanged(player) {
            return Some(block);
        }

        if in_reach && Arc::ptr_eq(&self.world, &player.world()) {
            player.correct_clicked_blocks(position, adjacent, Some(state));
        }
        self.correct(player);
        None
    }

    pub(crate) fn unchanged(&self, player: &Player) -> bool {
        let current = player.inventory.get_stack_in_hand(self.hand);
        Arc::ptr_eq(&self.world, &player.world())
            && self.mode == player.gamemode.load()
            && self.selected == player.inventory.get_selected_slot()
            && self.stack.uid == current.uid
            && self.stack.are_equal(&current)
    }

    pub(crate) fn correct(&self, player: &Player) {
        let (slot, equipment) = match self.hand {
            Hand::Right => (usize::from(self.selected), EquipmentSlot::MAIN_HAND),
            Hand::Left => (PlayerInventory::OFF_HAND_SLOT, EquipmentSlot::OFF_HAND),
        };
        let stack = player.inventory.get_slot(slot);
        player.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot as i32).into(),
            &ItemStackSerializer::from(stack.clone()),
        ));
        if self.hand == Hand::Left || self.selected == player.inventory.get_selected_slot() {
            player
                .living_entity
                .send_equipment_changes(&[(equipment, stack)]);
        }
        // Correct predicted consumption without clearing use state written by a callback.
        player.send_health();
    }
}

impl Player {
    pub(crate) fn try_equip_held_item(&self, hand: Hand, held: &mut ItemStack) {
        let equipment_slot = held
            .get_data_component::<EquippableImpl>()
            .filter(|equippable| {
                let allowed = equippable.allowed_entities.as_ref();
                equippable.swappable
                    && (equippable.slot.slot_type() == EquipmentType::HumanoidArmor
                        || matches!(equippable.slot, EquipmentSlot::OffHand(_)))
                    && allowed.is_none_or(|ids| ids.contains(&EntityType::PLAYER))
            })
            .map(|equippable| equippable.slot.clone());
        let Some(slot) = equipment_slot else {
            return;
        };

        // 오프핸드도 같은 장비 맵에 있으므로 손 슬롯을 수정하기 전에 락을 해제한다.
        let current_equipped = self
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&slot);
        let gamemode = self.gamemode.load();
        if (current_equipped.has_prevent_armor_change() && gamemode != GameMode::Creative)
            || current_equipped.are_items_and_components_equal(held)
        {
            return;
        }

        // 크리에이티브 복사 장착 시에도 새 스택 UID를 발급해 Bedrock 요청 ID 충돌을 막는다.
        let equipped = held.copy_with_count(1);
        if held.item_count <= 1 {
            if gamemode != GameMode::Creative || !current_equipped.is_empty() {
                *held = current_equipped;
            }
        } else {
            held.decrement_unless_creative(gamemode, 1);
            if !current_equipped.is_empty() {
                self.inventory.offer(current_equipped, false, self);
            }
        }

        self.enqueue_equipment_change(&slot, &equipped);
        self.inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&slot, equipped);
        self.inventory.set_stack_in_hand(hand, held.clone());
        self.player_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_content_updates();
    }

    pub(crate) fn correct_clicked_blocks(
        &self,
        position: BlockPos,
        adjacent: BlockPos,
        predicted: Option<BlockStateId>,
    ) {
        let world = self.world();
        let state = world.get_block_state_id(&position);
        self.send_block_change(position, state.as_u16());
        self.send_block_change(adjacent, world.get_block_state_id(&adjacent).as_u16());
        if self.client.bedrock().is_some()
            && let Some(other) = door_companion(position, predicted.unwrap_or(state))
            && other != adjacent
            && world.is_in_build_limit(other)
        {
            self.send_block_change(other, world.get_block_state_id(&other).as_u16());
        }
    }
}

use std::sync::Arc;

use sculith_data::{
    Block, BlockStateId,
    data_component_impl::{CanPlaceOnImpl, EquipmentSlot, EquipmentType, EquippableImpl},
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
    block::{
        BlockPlacement,
        blocks::{bed, chests, vertical},
    },
    plugin::player::player_interact_event::{InteractAction, PlayerInteractEvent},
    server::Server,
    world::World,
};

use super::Player;

fn paired_position(position: BlockPos, state: BlockStateId) -> Option<BlockPos> {
    bed::companion(position, state)
        .or_else(|| chests::ChestLink::for_half(position, state).map(|link| link.position))
        .or_else(|| vertical::companion(position, state))
}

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

    /// Item behaviours without a hand argument may call user code before changing a block.
    /// Retain no inventory lock and accept the result only for the same session and stacks.
    pub(crate) fn check_block_hook(
        world: &Arc<World>,
        player: &Player,
        run: impl FnOnce(Arc<Player>) -> bool,
    ) -> bool {
        let actor = || {
            world
                .get_player_by_uuid(player.gameprofile.id)
                .filter(|p| std::ptr::eq(p.as_ref(), player) && Arc::ptr_eq(&p.world(), world))
        };
        let Some(live) = actor() else {
            return false;
        };
        let hands = [Hand::Right, Hand::Left].map(|hand| Self::new(player, hand));
        run(live) && hands.iter().all(|hand| hand.unchanged(player)) && actor().is_some()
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
            let companion = paired_position(position, state)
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

        self.correct_block_use(player, placement, Some(state));
        None
    }

    pub(crate) fn correct_block_use(
        &self,
        player: &Player,
        placement: &BlockPlacement,
        predicted: Option<BlockStateId>,
    ) {
        let position = placement.clicked_pos;
        if Arc::ptr_eq(&self.world, &player.world())
            && player.can_interact_with_block_at(&position, 1.0)
        {
            let adjacent = position.offset(placement.clicked_face.to_offset());
            player.correct_clicked_blocks(position, adjacent, predicted);
        }
        self.correct(player);
    }

    pub(crate) fn record_block_use(&self, player: &Player) {
        if !self.stack.is_empty() {
            player.increment_stat(
                sculith_data::statistic::StatisticCategory::Used,
                i32::from(self.stack.item.id),
                1,
            );
        }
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
    /// Adventure predicates refer to the clicked support. The block that actually
    /// changes still needs its own spawn and build-marker permissions.
    pub(crate) fn may_apply_item_to_block(&self, stack: &ItemStack, clicked: &Block) -> bool {
        match self.gamemode.load() {
            GameMode::Spectator => false,
            GameMode::Adventure => stack
                .get_data_component::<CanPlaceOnImpl>()
                .is_some_and(|predicate| predicate.matches_block(clicked)),
            _ => self.may_build(),
        }
    }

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

    pub(crate) fn correct_predicted_block(
        &self,
        world: &World,
        pos: BlockPos,
        state: BlockStateId,
    ) {
        self.send_block_change(pos, state.as_u16());
        // Bedrock stores the dye of a bed and the links of a double chest in
        // block actors. Restoring only their block states loses that information.
        if let Some(client) = self.client.bedrock()
            && (bed::is_bed(state.to_block()) || chests::is_chest(state.to_block()))
            && let Some(actor) = world.get_block_entity(&pos)
            && let Some(data) = actor.bedrock_block_actor_data(state)
        {
            client.try_enqueue_client_packet(
                &sculith_protocol::bedrock::client::block_actor_data::CBlockActorData::new(
                    pos, data,
                ),
            );
        }
    }

    pub(super) fn correct_pair_break(
        &self,
        world: &Arc<World>,
        position: BlockPos,
        previous: BlockStateId,
    ) {
        let Some(other) = paired_position(position, previous) else {
            return;
        };
        if Arc::ptr_eq(world, &self.world()) && self.can_interact_with_block_at(&position, 1.0) {
            for pos in [position, other] {
                if let Some(state) = world.get_block_state_id_if_loaded(&pos) {
                    self.correct_predicted_block(world, pos, state);
                }
            }
        }
    }

    pub(crate) fn correct_clicked_blocks(
        &self,
        position: BlockPos,
        adjacent: BlockPos,
        predicted: Option<BlockStateId>,
    ) {
        let world = self.world();
        let state = world.get_block_state_id(&position);
        self.correct_predicted_block(&world, position, state);
        self.correct_predicted_block(&world, adjacent, world.get_block_state_id(&adjacent));
        if let Some(other) = paired_position(position, predicted.unwrap_or(state))
            && other != adjacent
            && world.is_in_build_limit(other)
        {
            self.correct_predicted_block(&world, other, world.get_block_state_id(&other));
        }
    }
}

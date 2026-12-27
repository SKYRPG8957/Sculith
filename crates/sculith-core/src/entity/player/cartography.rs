use super::Player;
use crate::{
    entity::EntityBase, plugin::api::events::player::player_drop_item::PlayerDropItemEvent,
    server::Server, world::World,
};
use sculith_data::item_stack::ItemStack;
use sculith_inventory::{
    cartography_table_screen_handler::{CartographyTableScreenHandler, record_cartography},
    screen_handler::{ScreenHandler, SharedScreenHandler},
};
use sculith_protocol::java::server::play::{SClickSlot, SlotActionType};
use sculith_util::{GameMode, math::position::BlockPos};
use std::sync::{Arc, PoisonError};

impl Player {
    // The spawn hook runs before assigning a fresh map ID. Publish the resolved
    // stack, not the client prediction, before the first entity metadata packet.
    pub(crate) fn try_drop_cartography(
        &self,
        preview: &ItemStack,
        commit: impl FnOnce() -> Option<ItemStack>,
    ) -> bool {
        let entity = self.prepare_drop(preview.clone());
        let world = entity.get_entity().world.load_full();
        if !world.spawn_entity_with_init(
            entity.clone(),
            || {
                let Some(stack) = commit() else {
                    return false;
                };
                *entity
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = stack;
                true
            },
            EntityBase::init_data_tracker,
        ) {
            return false;
        }
        self.record_drop(preview);
        true
    }
}

pub(super) struct TableClick {
    screen: SharedScreenHandler,
    world: Arc<World>,
    position: Option<BlockPos>,
    mode: GameMode,
    stacks: Vec<ItemStack>,
    cursor: ItemStack,
}

fn unchanged(a: &ItemStack, b: &ItemStack) -> bool {
    a.uid == b.uid && a.are_equal(b)
}

impl TableClick {
    pub(super) fn capture(
        player: &Player,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
    ) -> Option<Self> {
        let state = handler
            .as_any()
            .downcast_ref::<CartographyTableScreenHandler>()?
            .get_behaviour();
        Some(Self {
            screen: screen.clone(),
            world: player.world(),
            position: player.open_container_pos.load(),
            mode: player.gamemode.load(),
            stacks: state.slots.iter().map(|s| s.get_cloned_stack()).collect(),
            cursor: state
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        })
    }

    pub(super) fn current(
        &self,
        player: &Player,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
    ) -> bool {
        let state = handler.get_behaviour();
        Arc::ptr_eq(&self.screen, screen)
            && Arc::ptr_eq(&self.world, &player.world())
            && self.position == player.open_container_pos.load()
            && player.gamemode.load() == self.mode
            && handler.as_any().is::<CartographyTableScreenHandler>()
            && player.can_use_screen(handler)
            && unchanged(
                &self.cursor,
                &state
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            && self.stacks.len() == state.slots.len()
            && self
                .stacks
                .iter()
                .zip(&state.slots)
                .all(|(before, slot)| unchanged(before, &slot.get_cloned_stack()))
    }

    pub(super) fn take(&self, player: &Arc<Player>, server: &Arc<Server>, packet: &SClickSlot) {
        let preview = &self.stacks[2];
        if preview.is_empty()
            || !self.stacks[..3]
                .iter()
                .all(|stack| server.content.item(stack.item))
        {
            return;
        }
        let commit = || self.commit(player, packet);
        if packet.mode == SlotActionType::Throw {
            if !self.cursor.is_empty() || !matches!(packet.button, 0 | 1) {
                return;
            }
            let mut event = PlayerDropItemEvent::new(
                player.clone(),
                preview.item.registry_key.to_string(),
                preview.item_count,
            );
            server.plugin_manager.fire_blocking(server, &mut event);
            if event.cancelled || !player.try_drop_cartography(preview, commit) {
                return;
            }
        } else if commit().is_none() {
            return;
        }
        // A result bypasses the generic swap code. Notify viewers only once
        // the final map ID has been resolved and the screen lock released.
        if packet.mode == SlotActionType::Swap && packet.button == SClickSlot::BUTTON_OFFHAND_SWAP {
            let stack = player.inventory.get_slot(
                sculith_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT,
            );
            player.sync_screen_slot_equipment(45, &stack);
        } else if matches!(
            packet.mode,
            SlotActionType::QuickMove | SlotActionType::Swap
        ) {
            let selected = usize::from(player.inventory.get_selected_slot());
            let held = player.inventory.get_slot(selected);
            if self
                .stacks
                .get(CartographyTableScreenHandler::USE_ROW_SLOT_START + selected)
                .is_some_and(|before| !before.are_equal(&held))
            {
                player.sync_screen_slot_equipment(36 + selected, &held);
            }
        }
        record_cartography(player.as_ref(), preview);
    }

    fn commit(&self, player: &Player, packet: &SClickSlot) -> Option<ItemStack> {
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(&self.screen, &current) {
            return None;
        }
        let handler = current.lock().unwrap_or_else(PoisonError::into_inner);
        let table = handler
            .as_any()
            .downcast_ref::<CartographyTableScreenHandler>()?;
        if !self.current(player, &current, &*handler) {
            table.refresh(player);
            return None;
        }
        let result = table.take_result(player, &packet.mode, i32::from(packet.button));
        if result.is_none() {
            table.refresh(player);
        }
        result
    }
}

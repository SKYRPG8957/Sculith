//! A merchant preview is virtual. Charge the buyer only after both drop
//! hooks approve the item and the same offer is still payable.
use super::Player;
use crate::{plugin::api::events::player::player_drop_item::PlayerDropItemEvent, world::World};
use sculith_data::item_stack::ItemStack;
use sculith_inventory::{
    merchant::merchant_screen_handler::MerchantScreenHandler,
    screen_handler::{ScreenHandler, SharedScreenHandler},
};
use sculith_util::GameMode;
use std::sync::{Arc, PoisonError};

pub struct MerchantDrop {
    screen: SharedScreenHandler,
    world: Arc<World>,
    mode: GameMode,
    stacks: [ItemStack; 3],
}

fn cursor_allows_drop(player: &Player, menu: &MerchantScreenHandler) -> bool {
    // Only Java's Throw action requires an empty cursor. Bedrock names the source.
    player.client.bedrock().is_some()
        || menu
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
}

impl MerchantDrop {
    pub(crate) fn capture(
        player: &Player,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
    ) -> Option<Self> {
        let menu = handler.as_any().downcast_ref::<MerchantScreenHandler>()?;
        if !menu.get_behaviour().allow_grab_items || !cursor_allows_drop(player, menu) {
            return None;
        }
        let stacks = std::array::from_fn(|i| menu.inventory.get_stack(i));
        if stacks[2].is_empty() {
            return None;
        }
        Some(Self {
            screen: screen.clone(),
            world: player.world(),
            mode: player.gamemode.load(),
            stacks,
        })
    }

    fn eligible(&self, player: &Player) -> bool {
        !player.client.closed()
            && player.has_client_loaded()
            && player.has_stable_world_membership()
            && !player.living_entity.is_dead_or_dying()
            && self.mode != GameMode::Spectator
            && player.gamemode.load() == self.mode
            && Arc::ptr_eq(&self.world, &player.world())
    }

    fn current(&self, player: &Player) -> bool {
        self.eligible(player)
            && Arc::ptr_eq(
                &self.screen,
                &player
                    .current_screen_handler
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
    }

    pub(crate) fn drop_result(&self, player: &Arc<Player>) -> bool {
        let Some(server) = self.world.server.upgrade() else {
            return false;
        };
        if !self.current(player) {
            return false;
        }
        let output = &self.stacks[2];
        let mut event = PlayerDropItemEvent::new(
            player.clone(),
            output.item.registry_key.to_string(),
            output.item_count,
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled || !self.current(player) {
            return false;
        }
        // Neither the player drop nor entity spawn callback may run under a menu lock.
        player.try_drop_item(output.copy_with_count(output.item_count), || {
            self.commit(player)
        })
    }

    fn commit(&self, player: &Player) -> bool {
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(&self.screen, &current) || !self.eligible(player) {
            return false;
        }
        let mut menu = self.screen.lock().unwrap_or_else(PoisonError::into_inner);
        drop(current);
        let Some(handler) = menu.as_any_mut().downcast_mut::<MerchantScreenHandler>() else {
            return false;
        };
        if !player.can_use_screen(handler)
            || !handler.get_behaviour().allow_grab_items
            || !cursor_allows_drop(player, handler)
            || self.stacks.iter().enumerate().any(|(index, old)| {
                let current = handler.inventory.get_stack(index);
                current.uid != old.uid || !current.are_equal(old)
            })
        {
            return false;
        }
        // A stock or price refresh can also change which offer matches these inputs.
        handler.update_result_slot();
        let result = handler.inventory.get_stack(2);
        result.uid == self.stacks[2].uid
            && result.are_equal(&self.stacks[2])
            && handler.complete_direct_trade(player)
    }
}

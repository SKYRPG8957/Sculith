use super::Player;
use crate::{
    entity::EntityBase,
    plugin::api::events::inventory::{
        prepare_smithing::PrepareSmithingEvent, smith_item::SmithItemEvent,
    },
    plugin::api::events::player::player_drop_item::PlayerDropItemEvent,
    server::Server,
    world::World,
};
use sculith_data::item_stack::ItemStack;
use sculith_inventory::{
    screen_handler::{ScreenHandler, SharedScreenHandler},
    smithing_table_screen_handler::{SmithingTableScreenHandler, record_smithing},
};
use sculith_util::{GameMode, math::position::BlockPos};
use std::sync::{Arc, PoisonError};

impl Player {
    // The inventory plan and Java click both run the player drop hook first.
    // EntitySpawnEvent can still veto the drop, or change the open table.
    pub(crate) fn try_drop_smithing(
        &self,
        output: &ItemStack,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let entity = self.prepare_drop(output.clone());
        let world = entity.get_entity().world.load_full();
        if !world.spawn_entity_with_init(entity, commit, EntityBase::init_data_tracker) {
            return false;
        }
        self.record_drop(output);
        true
    }

    pub(crate) fn allow_smithing(
        self: &Arc<Self>,
        server: &Arc<Server>,
        result: &ItemStack,
    ) -> bool {
        let item = result.item.registry_key.to_string();
        let mut event = SmithItemEvent::new(self.clone(), item.clone());
        let mut preview = PrepareSmithingEvent::new(self.clone(), Some(item));
        server.plugin_manager.fire_blocking(server, &mut event);
        server.plugin_manager.fire_blocking(server, &mut preview);
        !event.cancelled
    }
}

// Java runs inventory plugins before taking the menu lock. A plugin can replace the
// input stacks or close and reopen an entirely different table during that interval.
pub(super) struct OutputClick {
    screen: SharedScreenHandler,
    world: Arc<World>,
    position: Option<BlockPos>,
    mode: GameMode,
    stacks: [ItemStack; 4],
    cursor: ItemStack,
}

impl OutputClick {
    pub(super) fn capture(
        player: &Player,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
    ) -> Option<Self> {
        let table = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()?;
        let state = table.get_behaviour();
        Some(Self {
            screen: screen.clone(),
            world: player.world(),
            position: player.open_container_pos.load(),
            mode: player.gamemode.load(),
            stacks: std::array::from_fn(|i| state.slots[i].get_cloned_stack()),
            cursor: state
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        })
    }

    pub(super) fn single_output(&self) -> bool {
        self.stacks[3].item_count == 1 && self.stacks[1].get_max_stack_size() == 1
    }

    pub(super) fn drop_result(&self, player: &Arc<Player>, server: &Arc<Server>) {
        if !self.cursor.is_empty() {
            return;
        }
        let output = &self.stacks[3];
        let mut event = PlayerDropItemEvent::new(
            player.clone(),
            output.item.registry_key.to_string(),
            output.item_count,
        );
        server.plugin_manager.fire_blocking(server, &mut event);
        if !event.cancelled && player.try_drop_smithing(output, || self.commit_drop(player)) {
            record_smithing(player.as_ref(), output);
        }
    }

    fn commit_drop(&self, player: &Player) -> bool {
        let current = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !Arc::ptr_eq(&current, &self.screen) {
            return false;
        }
        let handler = current.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(table) = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()
        else {
            return false;
        };
        let state = table.get_behaviour();
        if (3 < state.container_slots && !state.allow_grab_items)
            || !state.slots[3].can_take_items(player)
            || !self.current(player, &current, &*handler)
        {
            return false;
        }
        // Take exactly one from each input. A normal safe_take would also
        // trigger callbacks before we have released the table lock.
        for input in &state.slots[..3] {
            let _ = input.take_stack(1);
        }
        table.update_output();
        true
    }

    pub(super) fn current(
        &self,
        player: &Player,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
    ) -> bool {
        let Some(table) = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()
        else {
            return false;
        };
        let state = table.get_behaviour();
        if !Arc::ptr_eq(&self.screen, screen)
            || !Arc::ptr_eq(&self.world, &player.world())
            || player.open_container_pos.load() != self.position
            || player.gamemode.load() != self.mode
            || !player.can_use_screen(handler)
            || !self.cursor.are_equal(
                &state
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            || self.stacks.iter().zip(&state.slots).any(|(before, slot)| {
                let now = slot.get_cloned_stack();
                before.uid != now.uid || !before.are_equal(&now)
            })
        {
            return false;
        }
        let [template, base, addition, result] = &self.stacks;
        !result.is_empty()
            && table
                .result_for(template, base, addition)
                .is_some_and(|expected| result.are_equal(&expected))
    }
}

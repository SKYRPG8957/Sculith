//! Only the approved mutation waits for storage. Replaying the input packet
//! would fire plugin hooks twice and could apply it to a different menu.
use super::{Player, storage_click_target};
use crate::{
    block::{blocks::chests::paired_chest_for_inventory, entities::BlockEntity},
    plugin::{
        HandlerMap,
        api::events::inventory::{
            craft_item::CraftItemEvent, inventory_interact::InventoryInteractEvent,
            prepare_item_craft::PrepareItemCraftEvent,
        },
        player::inventory_interact::InventoryClickEvent,
    },
    server::{Server, StorageTransferError},
    world::World,
};
use sculith_data::{BlockState, item_stack::ItemStack};
use sculith_inventory::{
    double::DoubleInventory,
    generic_container_screen_handler::GenericContainerScreenHandler,
    screen_handler::{ScreenHandler, SharedScreenHandler},
    slot::Slot,
};
use sculith_protocol::java::server::play::{SClickSlot, SlotActionType};
use sculith_util::{GameMode, math::position::BlockPos};
use std::{
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const WAIT: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Queue {
    occupied: AtomicBool,
    head: Mutex<Option<Box<Pending>>>,
}

struct Pending {
    until: Instant,
    packet: SClickSlot,
    before: Snapshot,
}

impl Queue {
    pub(super) fn waiting(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }

    fn insert(&self, click: Pending) -> bool {
        let mut head = self.head.lock().unwrap_or_else(PoisonError::into_inner);
        if self.waiting() {
            return false;
        }
        *head = Some(Box::new(click));
        self.occupied.store(true, Ordering::Release);
        true
    }
}

fn same<T: ?Sized>(before: &Weak<T>, now: &Arc<T>) -> bool {
    std::ptr::addr_eq(before.as_ptr(), Arc::as_ptr(now))
}

fn unchanged(before: &ItemStack, now: &ItemStack) -> bool {
    before.uid == now.uid && before.are_equal(now)
}

struct BlockOwner {
    entity: Weak<dyn BlockEntity>,
    state: &'static BlockState,
}

impl BlockOwner {
    fn capture(world: &World, entity: &Arc<dyn BlockEntity>) -> Option<Self> {
        Some(Self {
            entity: Arc::downgrade(entity),
            state: world.get_block_state_if_loaded(&entity.get_position())?,
        })
    }

    fn current(&self, world: &World, entity: &Arc<dyn BlockEntity>) -> bool {
        same(&self.entity, entity)
            && world
                .get_block_state_if_loaded(&entity.get_position())
                .is_some_and(|state| state.id == self.state.id)
    }
}

pub(super) struct Snapshot {
    screen: Weak<Mutex<dyn ScreenHandler>>,
    world: Weak<World>,
    position: BlockPos,
    primary: BlockOwner,
    paired: Option<BlockOwner>,
    handlers: Weak<HandlerMap>,
    mode: GameMode,
    access: (bool, bool),
    slot: Weak<dyn Slot>,
    source: ItemStack,
    cursor: ItemStack,
    selected: u8,
    held: ItemStack,
    swap: Option<ItemStack>,
}

fn storage<'a>(
    handler: &'a dyn ScreenHandler,
    packet: &SClickSlot,
) -> Option<&'a GenericContainerScreenHandler> {
    match packet.mode {
        SlotActionType::Pickup if matches!(packet.button, 0 | 1) => {}
        SlotActionType::Swap if (0..9).contains(&packet.button) => {}
        _ => return None,
    }
    let container = handler
        .as_any()
        .downcast_ref::<GenericContainerScreenHandler>()?;
    let slot = usize::try_from(packet.slot).ok()?;
    (slot < container.inventory.size()).then_some(container)
}

impl Snapshot {
    pub(super) fn before_hooks(
        player: &Player,
        server: &Server,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
        packet: &SClickSlot,
    ) -> Option<Box<Self>> {
        use crate::plugin::api::events::Payload;

        storage(handler, packet)?;
        // With no click observers there is no pre-hook copy. Capture the
        // approved state only if the checkpoint actually reports Busy.
        let handlers = server.plugin_manager.handlers.load();
        let observes = |name: &str| handlers.get(name).is_some_and(|hooks| !hooks.is_empty());
        let observed = observes(InventoryClickEvent::get_name_static())
            || observes(InventoryInteractEvent::get_name_static())
            || (packet.slot == 0
                && (observes(CraftItemEvent::get_name_static())
                    || observes(PrepareItemCraftEvent::get_name_static())));
        drop(handlers);
        if !observed {
            return None;
        }
        Self::capture(player, server, screen, handler, packet).map(Box::new)
    }

    fn capture(
        player: &Player,
        server: &Server,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
        packet: &SClickSlot,
    ) -> Option<Self> {
        let container = storage(handler, packet)?;
        let world = player.world();
        let position = player.open_container_pos.load()?;
        let entity = world.get_block_entity(&position)?;
        let paired = if let Some(double) = container
            .inventory
            .as_any()
            .downcast_ref::<DoubleInventory>()
        {
            let other = paired_chest_for_inventory(&world, &position, &entity, double)?;
            Some(BlockOwner::capture(&world, &other)?)
        } else {
            if !Arc::ptr_eq(&entity.clone().get_inventory()?, &container.inventory) {
                return None;
            }
            None
        };
        let state = handler.get_behaviour();
        let slot = state.slots.get(usize::try_from(packet.slot).ok()?)?;
        let selected = player.inventory.get_selected_slot();
        Some(Self {
            screen: Arc::downgrade(screen),
            world: Arc::downgrade(&world),
            position,
            primary: BlockOwner::capture(&world, &entity)?,
            paired,
            handlers: Arc::downgrade(&server.plugin_manager.handlers.load_full()),
            mode: player.gamemode.load(),
            access: (state.allow_grab_items, state.allow_put_items),
            slot: Arc::downgrade(slot),
            source: slot.get_cloned_stack(),
            cursor: state
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            selected,
            held: player.inventory.get_slot(usize::from(selected)),
            swap: (packet.mode == SlotActionType::Swap && packet.button as u8 != selected)
                .then(|| player.inventory.get_slot(packet.button as usize)),
        })
    }

    fn live_storage(&self, world: &World, container: &GenericContainerScreenHandler) -> bool {
        let Some(primary) = world.get_block_entity(&self.position) else {
            return false;
        };
        if !self.primary.current(world, &primary) {
            return false;
        }
        match (
            &self.paired,
            container
                .inventory
                .as_any()
                .downcast_ref::<DoubleInventory>(),
        ) {
            (None, None) => primary
                .get_inventory()
                .is_some_and(|inv| Arc::ptr_eq(&inv, &container.inventory)),
            (Some(before), Some(double)) => {
                paired_chest_for_inventory(world, &self.position, &primary, double)
                    .is_some_and(|paired| before.current(world, &paired))
            }
            _ => false,
        }
    }

    pub(super) fn current(
        &self,
        player: &Player,
        server: &Server,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
        packet: &SClickSlot,
    ) -> bool {
        let Some(container) = handler
            .as_any()
            .downcast_ref::<GenericContainerScreenHandler>()
        else {
            return false;
        };
        let state = handler.get_behaviour();
        let world = player.world();
        let Some(slot) = state.slots.get(packet.slot as usize) else {
            return false;
        };
        same(&self.screen, screen)
            && same(&self.world, &world)
            && Some(self.position) == player.open_container_pos.load()
            && server.plugin_manager.handlers.is_current(&self.handlers)
            && self.mode == player.gamemode.load()
            && self.access == (state.allow_grab_items, state.allow_put_items)
            && !player.is_spectator()
            && !container.is_spectator
            && i32::from(state.sync_id) == packet.sync_id.0
            && player.can_use_screen(handler)
            && player.can_interact_with_block_at(&self.position, 4.0)
            && self.live_storage(&world, container)
            && same(&self.slot, slot)
            && slot.get_index() == packet.slot as usize
            && Arc::ptr_eq(&slot.get_inventory(), &container.inventory)
            && unchanged(&self.source, &slot.get_cloned_stack())
            && Arc::ptr_eq(&state.cursor_stack, &player.inventory_cursor)
            && unchanged(
                &self.cursor,
                &state
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            && self.selected == player.inventory.get_selected_slot()
            && unchanged(
                &self.held,
                &player.inventory.get_slot(usize::from(self.selected)),
            )
            && self.swap.as_ref().is_none_or(|expected| {
                unchanged(expected, &player.inventory.get_slot(packet.button as usize))
            })
    }
}

impl Player {
    pub(super) fn defer_storage_click(
        &self,
        server: &Server,
        screen: &SharedScreenHandler,
        handler: &dyn ScreenHandler,
        packet: SClickSlot,
        prior: Option<Box<Snapshot>>,
    ) -> bool {
        if storage(handler, &packet).is_none() || !self.may_resume_click() {
            return false;
        }
        let Some(before) = prior
            .map(|snapshot| *snapshot)
            .or_else(|| Snapshot::capture(self, server, screen, handler, &packet))
        else {
            return false;
        };
        self.java_storage.insert(Pending {
            until: Instant::now() + WAIT,
            packet,
            before,
        })
    }

    fn may_resume_click(&self) -> bool {
        self.client.java().is_some_and(|client| {
            !client.is_closed()
                && client
                    .player
                    .load()
                    .as_deref()
                    .is_some_and(|registered| std::ptr::eq(registered, self))
        }) && self.has_client_loaded()
            && self.has_stable_world_membership()
            && !self.living_entity.is_dead_or_dying()
    }

    pub(super) fn resume_storage_click(self: &Arc<Self>, server: &Arc<Server>) -> bool {
        let queue = &self.java_storage;
        let Some(pending) = queue
            .head
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return false;
        };
        if let Some(pending) = self.try_storage_click(server, pending) {
            *queue.head.lock().unwrap_or_else(PoisonError::into_inner) = Some(pending);
            return false;
        }
        queue.occupied.store(false, Ordering::Release);
        true
    }

    fn try_storage_click(
        self: &Arc<Self>,
        server: &Server,
        pending: Box<Pending>,
    ) -> Option<Box<Pending>> {
        let Some(_change) = self.begin_screen_change() else {
            return (Instant::now() < pending.until).then_some(pending);
        };
        let screen = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut handler = screen.lock().unwrap_or_else(PoisonError::into_inner);
        let packet = &pending.packet;
        if Instant::now() >= pending.until
            || !self.may_resume_click()
            || handler.get_behaviour().revision.load(Ordering::Relaxed) as i32 != packet.revision.0
            || !pending
                .before
                .current(self, server, &screen, &*handler, packet)
        {
            handler.sync_state();
            return None;
        }
        let Some(target) = storage_click_target(&*handler, packet) else {
            handler.sync_state();
            return None;
        };
        let transfer = match server.prepare_storage_transfer(self, &*handler) {
            Ok(Some(transfer)) => transfer,
            Err(StorageTransferError::Busy) => return Some(pending),
            Ok(None) | Err(StorageTransferError::StaleContainer) => {
                handler.sync_state();
                return None;
            }
        };
        let Pending { before, packet, .. } = *pending;
        self.apply_slot_click(&mut *handler, packet, false, || {
            if !before.source.are_equal(&target.stack()) {
                transfer.record();
            }
        });
        None
    }

    pub(super) fn apply_slot_click(
        &self,
        handler: &mut dyn ScreenHandler,
        packet: SClickSlot,
        not_in_sync: bool,
        record: impl FnOnce(),
    ) {
        handler.disable_sync();
        handler.on_slot_click(
            i32::from(packet.slot),
            i32::from(packet.button),
            packet.mode,
            self,
        );
        record();
        for (key, value) in packet.array_of_changed_slots {
            handler.set_received_hash(key as usize, value);
        }
        handler.set_received_cursor_hash(packet.carried_item);
        handler.enable_sync();
        if not_in_sync {
            handler.update_to_client();
        } else {
            handler.send_content_updates();
        }
    }
}

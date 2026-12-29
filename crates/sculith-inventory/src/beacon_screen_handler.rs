use std::{any::Any, sync::Arc};

use sculith_data::{item_stack::ItemStack, screen::WindowType, tag::Taggable};

use crate::{
    Inventory, PropertyDelegate, SimpleInventory,
    player::player_inventory::PlayerInventory,
    screen_handler::{
        InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenHandlerListener,
        ScreenProperty,
    },
    slot::{NormalSlot, Slot},
};

pub struct BeaconScreenHandler {
    pub beacon: Arc<dyn PropertyDelegate>,
    behaviour: ScreenHandlerBehaviour,
}

struct PaymentSlot(NormalSlot);

impl Slot for PaymentSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.0.get_inventory()
    }

    fn get_index(&self) -> usize {
        0
    }

    fn set_id(&self, index: usize) {
        self.0.set_id(index);
    }

    fn mark_dirty(&self) {
        self.0.mark_dirty();
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        stack
            .item
            .has_tag(&sculith_data::tag::Item::MINECRAFT_BEACON_PAYMENT_ITEMS)
    }

    fn get_max_item_count(&self) -> u8 {
        1
    }
}

struct BeaconListener;

impl ScreenHandlerListener for BeaconListener {
    fn on_property_update(&self, screen: &ScreenHandlerBehaviour, property: u8, value: i32) {
        if let Some(sync) = &screen.sync_handler {
            sync.update_property(screen, i32::from(property), value);
        }
    }
}

#[must_use]
pub fn create_beacon_handler(
    sync_id: u8,
    player_inventory: &Arc<PlayerInventory>,
    beacon: Arc<dyn PropertyDelegate>,
) -> BeaconScreenHandler {
    let mut handler = BeaconScreenHandler {
        beacon,
        behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Beacon)),
    };
    for index in 0..3 {
        handler.add_property(ScreenProperty::new(handler.beacon.clone(), index));
    }
    handler.add_listener(Arc::new(BeaconListener));

    // Only the effects are shared. Each viewer owns a separate payment until confirmation.
    let payment = Arc::new(SimpleInventory::new(1));
    handler.add_slot(Arc::new(PaymentSlot(NormalSlot::new(payment, 0))));
    let inventory: Arc<dyn Inventory> = player_inventory.clone();
    handler.add_player_slots(&inventory);
    handler
}

impl BeaconScreenHandler {
    #[must_use]
    pub fn consume_payment(&self) -> bool {
        let slot = &self.behaviour.slots[0];
        let stack = slot.get_stack();
        stack.item_count == 1
            && slot.can_insert(&stack)
            && !slot.get_inventory().remove_stack(0).is_empty()
    }
}

impl ScreenHandler for BeaconScreenHandler {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.drop_inventory(player, self.behaviour.slots[0].get_inventory());
    }

    fn quick_move(&mut self, _player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        const HOTBAR: i32 = 1 + (PlayerInventory::MAIN_SIZE - PlayerInventory::HOTBAR_SIZE) as i32;
        let Some(slot) = self.behaviour.slots.get(slot_index as usize).cloned() else {
            return ItemStack::EMPTY.clone();
        };
        let mut stack = slot.get_stack();
        if stack.is_empty() {
            return ItemStack::EMPTY.clone();
        }
        let original = stack.clone();
        let end = self.behaviour.slots.len() as i32;
        let payment = &self.behaviour.slots[0];
        // Java only quick-moves a single payment. A larger stack moves
        // intact between the hotbar and main inventory, even when eligible.
        let moved = if slot_index == 0 {
            self.insert_item(&mut stack, 1, end, true)
        } else if stack.item_count == 1 && !payment.has_stack() && payment.can_insert(&stack) {
            self.insert_item(&mut stack, 0, 1, false)
        } else if slot_index < HOTBAR {
            self.insert_item(&mut stack, HOTBAR, end, false)
        } else {
            self.insert_item(&mut stack, 1, HOTBAR, false)
        };
        if !moved {
            return ItemStack::EMPTY.clone();
        }
        if stack.is_empty() {
            stack.clear();
        }
        slot.set_stack(stack);
        original
    }
}

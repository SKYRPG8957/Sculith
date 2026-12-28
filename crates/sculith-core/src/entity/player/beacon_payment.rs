//! Recovery for the one item a player has offered but has not spent.

use super::Player;
use sculith_data::{item_stack::ItemStack, tag::Taggable};
use sculith_inventory::{
    Inventory, beacon_screen_handler::BeaconScreenHandler, screen_handler::ScreenHandler,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::{
    num::NonZeroI32,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

const PAYMENT: &str = "SculithBeaconPayment";

enum Payment {
    Open {
        inventory: Weak<dyn Inventory>,
        saved: Option<NonZeroI32>,
    },
    // No room in either main storage or the cursor at login.
    Deferred(ItemStack),
}

#[derive(Default)]
struct State {
    opened: u64,
    payment: Option<Payment>,
}

#[derive(Default)]
pub(super) struct BeaconPayment(Mutex<State>);

fn valid(stack: &ItemStack) -> bool {
    stack.item_count == 1
        && (1..=99).contains(&stack.get_max_stack_size())
        && stack
            .item
            .has_tag(&sculith_data::tag::Item::MINECRAFT_BEACON_PAYMENT_ITEMS)
}

impl BeaconPayment {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn opened(&self, menu: &BeaconScreenHandler) {
        let inventory = menu.get_behaviour().slots[0].get_inventory();
        let mut state = self.lock();
        state.opened = state.opened.wrapping_add(1);
        let saved = match state.payment.take() {
            Some(Payment::Deferred(stack)) => {
                let id = stack.uid;
                inventory.set_stack(0, stack);
                Some(id)
            }
            Some(Payment::Open { .. }) | None => None,
        };
        state.payment = Some(Payment::Open {
            inventory: Arc::downgrade(&inventory),
            saved,
        });
    }

    pub(super) fn closed(&self, menu: &BeaconScreenHandler) {
        let inventory = menu.get_behaviour().slots[0].get_inventory();
        let mut state = self.lock();
        if let Some(Payment::Open {
            inventory: slot, ..
        }) = &state.payment
            && std::ptr::addr_eq(slot.as_ptr(), Arc::as_ptr(&inventory))
        {
            state.payment = None;
        }
    }

    pub(super) fn restore(&self, player: &Player) {
        let mut state = self.lock();
        let Some(Payment::Deferred(mut stack)) = state
            .payment
            .take_if(|entry| matches!(entry, Payment::Deferred(_)))
        else {
            return;
        };
        drop(state);
        player.inventory.insert_stack_anywhere(&mut stack);
        if stack.is_empty() {
            return;
        }
        let mut cursor = player
            .inventory_cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cursor.is_empty() {
            *cursor = stack;
            return;
        }
        drop(cursor);
        self.lock().payment = Some(Payment::Deferred(stack));
    }
}

impl Player {
    // Only the player-file loader accepts this tag. Generic entity NBT edits cannot
    // issue refunds, and a second pass over the same save cannot take it twice.
    pub(crate) fn take_saved_beacon_payment(&self, nbt: &mut NbtCompound) {
        if let Some(NbtTag::Compound(item)) = nbt.child_tags.remove(PAYMENT)
            && item.get_int("count") == Some(1)
            && let Some(stack) = ItemStack::read_item_stack(&item)
            && valid(&stack)
        {
            self.beacon_payment.lock().payment = Some(Payment::Deferred(stack));
        }
    }

    pub(crate) fn beacon_snapshot_state(&self) -> (u64, bool) {
        let state = self.beacon_payment.lock();
        let active = matches!(state.payment, Some(Payment::Open { .. }));
        (state.opened, active)
    }

    // Tick captures own the simulation. Only player-screen edits are regional.
    // Read the private slot without reacquiring the screen or cursor lock.
    pub(crate) fn save_beacon_payment(&self, nbt: &mut NbtCompound) {
        let mut state = self.beacon_payment.lock();
        let stack = match state.payment.as_mut() {
            Some(Payment::Open { inventory, saved }) => {
                let Some(slot) = inventory.upgrade() else {
                    return;
                };
                let stack = slot.get_stack(0);
                if !valid(&stack) {
                    return;
                }
                *saved = Some(stack.uid);
                stack
            }
            Some(Payment::Deferred(stack)) => stack.clone(),
            None => return,
        };
        drop(state);
        let mut item = NbtCompound::new();
        stack.write_item_stack(&mut item);
        nbt.put_compound(PAYMENT, item);
    }

    pub(crate) fn beacon_payment_was_saved(&self, menu: &BeaconScreenHandler) -> bool {
        let inventory = menu.get_behaviour().slots[0].get_inventory();
        let state = self.beacon_payment.lock();
        let Some(Payment::Open {
            inventory: slot,
            saved: Some(id),
        }) = &state.payment
        else {
            return false;
        };
        if !std::ptr::addr_eq(slot.as_ptr(), Arc::as_ptr(&inventory)) {
            return false;
        }
        let stack = inventory.get_stack(0);
        !stack.is_empty() && stack.uid == *id
    }
}

//! Only slots 0 and 1 belong to the player. Slot 2 is a virtual offer.
use super::{CSetPlayerInventory, Player};
use sculith_data::item_stack::ItemStack;
use sculith_inventory::{
    Inventory,
    merchant::merchant_screen_handler::MerchantScreenHandler,
    screen_handler::{InventoryPlayer, ScreenHandler},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

const INPUTS: &str = "SculithMerchantInputs";
const KEYS: [&str; 2] = ["first", "second"];
type Inputs = [ItemStack; 2];

enum Payment {
    Open(Weak<dyn Inventory>),
    // A full main inventory and occupied cursor can leave both stacks unclaimed.
    Deferred(Box<Inputs>),
}

#[derive(Default)]
struct State {
    generation: u64,
    payment: Option<Payment>,
    returning: bool,
}

#[derive(Default)]
pub(super) struct MerchantInputs(Mutex<State>);

impl MerchantInputs {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn opened(&self, menu: &mut MerchantScreenHandler) {
        let mut state = self.lock();
        state.generation = state.generation.wrapping_add(1);
        if let Some(Payment::Deferred(stacks)) = state.payment.take() {
            // The next merchant starts with empty inputs. The player can take
            // the overflow back even without a free slot at login.
            for (slot, stack) in (*stacks).into_iter().enumerate() {
                if !stack.is_empty() {
                    menu.inventory.set_stack(slot, stack);
                }
            }
            menu.update_result_slot();
        }
        state.payment = Some(Payment::Open(Arc::downgrade(&menu.inventory)));
    }

    pub(super) fn returning(&self) -> bool {
        self.lock().returning
    }

    fn closed(&self, menu: &MerchantScreenHandler, overflow: Option<Inputs>) -> u64 {
        let mut state = self.lock();
        if let Some(Payment::Open(slot)) = &state.payment
            && std::ptr::addr_eq(slot.as_ptr(), Arc::as_ptr(&menu.inventory))
        {
            state.generation = state.generation.wrapping_add(1);
            state.payment = overflow.map(|items| Payment::Deferred(Box::new(items)));
        }
        state.generation
    }

    pub(super) fn restore(&self, player: &Player) {
        let Some(Payment::Deferred(mut stacks)) = self
            .lock()
            .payment
            .take_if(|p| matches!(p, Payment::Deferred(_)))
        else {
            return;
        };
        for stack in stacks.iter_mut().filter(|s| !s.is_empty()) {
            player.inventory.insert_stack_anywhere(stack);
            if !stack.is_empty() {
                let mut cursor = player
                    .inventory_cursor
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if cursor.is_empty() {
                    *cursor = std::mem::replace(stack, ItemStack::EMPTY.clone());
                }
            }
        }
        if stacks.iter().any(|s| !s.is_empty()) {
            self.lock().payment = Some(Payment::Deferred(stacks));
        }
    }
}

// Keep the cursor and deferred inputs in the player's save until each spawn
// commits. A nested close must not try to drop that same cursor a second time.
pub(super) struct MerchantRefund<'a> {
    player: &'a Player,
    generation: u64,
    changed: Vec<i16>,
    pending: Vec<(Option<usize>, ItemStack)>,
}

impl Drop for MerchantRefund<'_> {
    fn drop(&mut self) {
        self.player.merchant_inputs.lock().returning = false;
    }
}

impl MerchantRefund<'_> {
    fn offer(&mut self, slot: Option<usize>, stack: &mut ItemStack) {
        self.player
            .inventory
            .offer_to_slots(stack, |i| self.changed.push(i));
        if !stack.is_empty() {
            self.pending.push((slot, stack.clone()));
        }
    }

    fn commit(&self, generation: &mut u64, slot: Option<usize>, expected: &ItemStack) -> bool {
        let mut cursor = self
            .player
            .inventory_cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut state = self.player.merchant_inputs.lock();
        if state.generation != *generation {
            return false;
        }
        let stack = if let Some(index) = slot {
            let Some(Payment::Deferred(inputs)) = &mut state.payment else {
                return false;
            };
            &mut inputs[index]
        } else {
            &mut *cursor
        };
        if stack.uid != expected.uid || !stack.are_equal(expected) {
            return false;
        }
        *stack = ItemStack::EMPTY.clone();
        if let Some(Payment::Deferred(inputs)) = &state.payment
            && inputs.iter().all(ItemStack::is_empty)
        {
            state.payment = None;
        }
        state.generation = state.generation.wrapping_add(1);
        *generation = state.generation;
        true
    }

    pub(super) fn finish(self) {
        let player = self.player;
        let world = player.world();
        let mut generation = self.generation;
        let eligible = || {
            player.player_screen_is_current()
                && Arc::ptr_eq(&world, &player.world())
                && !player.saving_disconnected_inventory()
        };
        for (slot, expected) in &self.pending {
            if !eligible() || player.merchant_inputs.lock().generation != generation {
                break;
            }
            player.try_drop_item(expected.clone(), || {
                eligible() && self.commit(&mut generation, *slot, expected)
            });
        }
        for &slot in &self.changed {
            player.try_send_slot_set_packet(&CSetPlayerInventory::new(
                i32::from(slot).into(),
                &player.inventory.get_slot(slot as usize).into(),
            ));
        }
        if !self.changed.is_empty() || !self.pending.is_empty() {
            player.sync_inventory_to_client();
        }
    }
}

impl Player {
    pub(super) fn saving_disconnected_inventory(&self) -> bool {
        self.client.closed()
            && self
                .world()
                .server
                .upgrade()
                .is_some_and(|server| server.player_data_storage.is_save_enabled())
    }

    // The cursor has first claim on free space on a normal close. On disconnect
    // keep the existing input-first recovery order and never spawn a drop.
    pub(super) fn close_merchant(
        &self,
        menu: &mut MerchantScreenHandler,
    ) -> Option<MerchantRefund<'_>> {
        let mut inputs: Inputs = std::array::from_fn(|i| menu.inventory.remove_stack(i));
        let mut refund = if self.retain_cursor_on_close() {
            for stack in &mut inputs {
                self.inventory.insert_stack_anywhere(stack);
            }
            None
        } else {
            self.merchant_inputs.lock().returning = true;
            let mut refund = MerchantRefund {
                player: self,
                generation: 0,
                changed: Vec::new(),
                pending: Vec::new(),
            };
            refund.offer(
                None,
                &mut self
                    .inventory_cursor
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            for (slot, stack) in inputs.iter_mut().enumerate() {
                refund.offer(Some(slot), stack);
            }
            Some(refund)
        };
        menu.on_closed(self);
        let overflow = inputs.iter().any(|s| !s.is_empty()).then_some(inputs);
        let generation = self.merchant_inputs.closed(menu, overflow);
        if let Some(refund) = &mut refund {
            refund.generation = generation;
        }
        refund
    }

    pub(crate) fn merchant_snapshot_state(&self) -> (u64, bool) {
        let state = self.merchant_inputs.lock();
        (
            state.generation,
            matches!(state.payment, Some(Payment::Open(_))),
        )
    }

    // A simulation-boundary capture already owns the world. Never reacquire
    // the merchant menu here: an explicit backup holds it during capture.
    pub(crate) fn save_merchant_inputs(&self, nbt: &mut NbtCompound) {
        let state = self.merchant_inputs.lock();
        let inputs = match &state.payment {
            Some(Payment::Open(slot)) => {
                let Some(inventory) = slot.upgrade() else {
                    return;
                };
                std::array::from_fn(|i| inventory.get_stack(i))
            }
            Some(Payment::Deferred(stacks)) => (**stacks).clone(),
            None => return,
        };
        drop(state);
        let mut payment = NbtCompound::new();
        for (key, stack) in KEYS.into_iter().zip(inputs) {
            if !stack.is_empty() {
                let mut item = NbtCompound::new();
                stack.write_item_stack(&mut item);
                payment.put_compound(key, item);
            }
        }
        if !payment.child_tags.is_empty() {
            nbt.put_compound(INPUTS, payment);
        }
    }

    // Consume the private tag only from the player-file loader. Entity NBT
    // edits must never create a second refund or synthesize a third slot.
    pub(crate) fn take_saved_merchant_inputs(&self, nbt: &mut NbtCompound) {
        let Some(NbtTag::Compound(items)) = nbt.child_tags.remove(INPUTS) else {
            return;
        };
        let inputs = KEYS.map(|key| {
            items
                .get_compound(key)
                .filter(|item| matches!(item.get_int("count"), Some(1..=99)))
                .and_then(ItemStack::read_item_stack)
                .filter(|s| !s.is_empty() && (s.item_count..=99).contains(&s.get_max_stack_size()))
                .unwrap_or_else(|| ItemStack::EMPTY.clone())
        });
        if inputs.iter().any(|s| !s.is_empty()) {
            self.merchant_inputs.lock().payment = Some(Payment::Deferred(Box::new(inputs)));
        }
    }
}

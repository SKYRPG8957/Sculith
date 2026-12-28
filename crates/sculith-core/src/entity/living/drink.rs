use super::{
    ConsumableImpl, ConsumeAnimation, EntityBase, GameMode, Hand, ItemStack, LivingEntity, Player,
    PlayerInventory, Relaxed, UseRemainderImpl,
};

#[cfg(test)]
mod tests;

/// The stack, including its UID and component patch, lives in `item_in_use`.
/// An off-hand drink stays in that hand even when the hotbar selection changes.
#[derive(Clone, Copy)]
pub(super) struct DrinkUse {
    hand: Hand,
    selected: u8,
    mode: GameMode,
}

impl DrinkUse {
    pub(super) fn new(player: &Player, hand: Hand) -> Self {
        Self {
            hand,
            selected: player.inventory.get_selected_slot(),
            mode: player.gamemode.load(),
        }
    }

    fn slot(self) -> usize {
        match self.hand {
            Hand::Right => usize::from(self.selected),
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        }
    }

    fn current(self, player: &Player) -> bool {
        self.mode != GameMode::Spectator
            && self.mode == player.gamemode.load()
            && player.living_entity.is_alive()
            && (self.hand == Hand::Left || self.selected == player.inventory.get_selected_slot())
    }

    pub(super) fn still_held(self, player: &Player, item: &ItemStack) -> bool {
        if !self.current(player) {
            return false;
        }
        let held = player.inventory.get_slot(self.slot());
        !held.is_empty() && held.uid == item.uid && held.are_equal(item)
    }
}

impl LivingEntity {
    pub(crate) fn is_drink(item: &ItemStack) -> bool {
        item.get_data_component::<ConsumableImpl>()
            .is_some_and(|use_item| use_item.animation == ConsumeAnimation::Drink)
    }

    pub(crate) fn drinking_hand(&self) -> Option<Hand> {
        self.active_drink.load().map(|drink| drink.hand)
    }

    /// Repeated Bedrock click-air inputs must not restart the timer. An identical
    /// drink from the other hand or a new stack starts its own full use.
    pub(crate) fn repeats_bedrock_use(
        &self,
        player: &Player,
        hand: Hand,
        held: &ItemStack,
    ) -> bool {
        if self.item_use_time.load(Relaxed) <= 0 {
            return false;
        }
        let drink = self.active_drink.load();
        self.item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|item| {
                drink.map_or_else(
                    || item.are_items_and_components_equal(held),
                    |source| {
                        source.hand == hand
                            && source.current(player)
                            && item.uid == held.uid
                            && item.are_equal(held)
                    },
                )
            })
    }

    pub(super) fn finish_drink(&self, caller: &dyn EntityBase, item: &ItemStack, drink: DrinkUse) {
        let Some(player) = caller.get_player().filter(|p| drink.current(p)) else {
            self.clear_active_hand();
            return;
        };

        // Prepare the result without touching the inventory. A stack of honey
        // bottles can produce both a remaining stack and a separate empty bottle.
        let mut replacement = item.clone();
        replacement.decrement_unless_creative(drink.mode, 1);
        let mut extra = None;
        if let Some(remainder) = item.get_data_component::<UseRemainderImpl>() {
            let depleted = replacement.is_empty();
            replacement = remainder.convert_into_remainder(
                replacement,
                item.item_count,
                drink.mode == GameMode::Creative,
                |stack| extra = Some(stack.copy_with_count(stack.item_count)),
            );
            if depleted && !replacement.is_empty() {
                // A template's Bedrock stack ID cannot be shared by every bottle.
                replacement = replacement.copy_with_count(replacement.item_count);
            }
        }

        // Recheck the exact stack under the slot lock after the final use tick.
        // No effect, advancement, or extra bottle can escape a failed exchange.
        let slot = drink.slot();
        if !player
            .inventory
            .replace_slot_if_unchanged(slot, item, replacement)
        {
            self.clear_active_hand();
            return;
        }
        self.end_active_hand(true);
        if let Some(mut extra) = extra {
            player.inventory.insert_stack_anywhere(&mut extra);
            if !extra.is_empty() {
                player.drop_item(extra);
            }
        }
        player.sync_hand_slot(slot, player.inventory.get_slot(slot));
        self.apply_item_consumption(caller, item, true);
    }
}

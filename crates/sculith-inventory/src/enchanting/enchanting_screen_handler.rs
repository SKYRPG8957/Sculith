use std::any::Any;
use std::sync::Arc;

use super::selection;
use crate::inventory::Inventory;
use sculith_data::Enchantment;
use sculith_data::data_component_impl::EnchantableImpl;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::screen::WindowType;
use sculith_data::sound::Sound;
use sculith_data::statistic::{CustomStatistic, StatisticCategory};
use sculith_util::loot_table::LootEnchantOptions;
use sculith_util::random::{RandomImpl, legacy_rand::LegacyRand};

use crate::{
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, offer_or_drop_stack},
    slot::{NormalSlot, Slot},
    window_property::{EnchantmentTable, WindowProperty},
};

struct TableSlot(NormalSlot);

fn is_lapis(stack: &ItemStack) -> bool {
    stack.item == &Item::LAPIS_LAZULI
}

impl Slot for TableSlot {
    fn get_max_item_count(&self) -> u8 {
        if self.get_index() == 0 {
            1
        } else {
            self.0.get_max_item_count()
        }
    }

    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.0.get_inventory()
    }

    fn get_index(&self) -> usize {
        self.0.get_index()
    }

    fn set_id(&self, id: usize) {
        self.0.set_id(id);
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        self.get_index() == 0 || is_lapis(stack)
    }

    fn mark_dirty(&self) {
        self.0.mark_dirty();
    }
}

pub struct EnchantingTableScreenHandler {
    pub inventory: Arc<dyn Inventory>,
    behaviour: ScreenHandlerBehaviour,
    pub level_requirements: [i32; 3],
    pub enchantment_id: [i32; 3],
    pub enchantment_level: [i32; 3],
    pub enchantment_seed: i32,
    pub bookshelf_count: i32,
}

impl EnchantingTableScreenHandler {
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        inventory: &Arc<dyn Inventory>,
        enchantment_seed: i32,
        bookshelf_count: i32,
    ) -> Self {
        let mut handler = Self {
            inventory: inventory.clone(),
            behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Enchantment)),
            level_requirements: [0; 3],
            enchantment_id: [-1; 3],
            enchantment_level: [-1; 3],
            enchantment_seed,
            bookshelf_count,
        };

        // Enchanting slots: 0 is item, 1 is lapis
        for index in 0..2 {
            handler.add_slot(Arc::new(TableSlot(NormalSlot::new(
                inventory.clone(),
                index,
            ))));
        }

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        handler
    }

    pub fn update_enchantments(&mut self, player: &dyn InventoryPlayer) {
        let item = self.inventory.get_stack(0);

        if item.is_empty() || item.item_count != 1 || item.has_enchantments() {
            for i in 0..3 {
                self.level_requirements[i] = 0;
                self.enchantment_id[i] = -1;
                self.enchantment_level[i] = -1;
            }
        } else {
            let enchantability = item
                .get_data_component::<EnchantableImpl>()
                .map_or(0, |e| e.value);

            if enchantability <= 0 {
                for i in 0..3 {
                    self.level_requirements[i] = 0;
                    self.enchantment_id[i] = -1;
                    self.enchantment_level[i] = -1;
                }
            } else {
                let mut random = LegacyRand::from_seed(self.enchantment_seed as u64);

                for i in 0..3 {
                    let level = self.calculate_level_requirement(&mut random, i);
                    self.level_requirements[i] = level;
                }

                for i in 0..3 {
                    if self.level_requirements[i] > 0 {
                        let mut random = self.create_enchantment_random(i);
                        let enchantments = Self::get_enchantment_list(
                            &mut random,
                            &item,
                            self.level_requirements[i],
                        );
                        if enchantments.is_empty() {
                            self.enchantment_id[i] = -1;
                            self.enchantment_level[i] = -1;
                        } else {
                            let clue_index =
                                random.next_bounded_i32(enchantments.len() as i32) as usize;
                            let clue = enchantments[clue_index];
                            self.enchantment_id[i] = clue.0.id as i32;
                            self.enchantment_level[i] = clue.1;
                        }
                    } else {
                        self.enchantment_id[i] = -1;
                        self.enchantment_level[i] = -1;
                    }
                }

                if player.fire_prepare_item_enchant_event(
                    &item,
                    &mut self.level_requirements,
                    &mut self.enchantment_id,
                    &mut self.enchantment_level,
                    self.bookshelf_count,
                ) {
                    for i in 0..3 {
                        self.level_requirements[i] = 0;
                        self.enchantment_id[i] = -1;
                        self.enchantment_level[i] = -1;
                    }
                }
            }
        }
        self.send_property_updates();
    }

    fn calculate_level_requirement(&self, random: &mut LegacyRand, slot: usize) -> i32 {
        let b = self.bookshelf_count.clamp(0, 15);
        let level = random.next_bounded_i32(8) + 1 + (b >> 1) + random.next_bounded_i32(b + 1);

        let cost = match slot {
            0 => (level / 3).max(1),
            1 => level * 2 / 3 + 1,
            2 => level.max(b * 2),
            _ => return 0,
        };
        if cost <= slot as i32 { 0 } else { cost }
    }

    const fn create_enchantment_random(&self, slot: usize) -> LegacyRand {
        LegacyRand::from_seed(self.enchantment_seed.wrapping_add(slot as i32) as u64)
    }

    fn get_enchantment_list(
        random: &mut LegacyRand,
        item: &ItemStack,
        level: i32,
    ) -> Vec<(&'static Enchantment, i32)> {
        if level <= 0 || item.item_count != 1 {
            return Vec::new();
        }
        let options = LootEnchantOptions::Tag("minecraft:in_enchanting_table".into());
        let mut results = selection::roll(item, random, &options, level);
        if item.item == &Item::BOOK && results.len() > 1 {
            results.remove(random.next_bounded_i32(results.len() as i32) as usize);
        }
        results
    }

    fn send_property_updates(&self) {
        if let Some(sync_handler) = self.behaviour.sync_handler.as_ref() {
            for i in 0..3 {
                let (id, val) = WindowProperty::new(
                    EnchantmentTable::LevelRequirement { slot: i as u8 },
                    self.level_requirements[i] as i16,
                )
                .into_tuple();
                sync_handler.update_property(&self.behaviour, id as i32, val as i32);

                let (id, val) = WindowProperty::new(
                    EnchantmentTable::EnchantmentId { slot: i as u8 },
                    self.enchantment_id[i] as i16,
                )
                .into_tuple();
                sync_handler.update_property(&self.behaviour, id as i32, val as i32);

                let (id, val) = WindowProperty::new(
                    EnchantmentTable::EnchantmentLevel { slot: i as u8 },
                    self.enchantment_level[i] as i16,
                )
                .into_tuple();
                sync_handler.update_property(&self.behaviour, id as i32, val as i32);
            }

            let (id, val) = WindowProperty::new(
                EnchantmentTable::EnchantmentSeed,
                (self.enchantment_seed & 0xFFFF) as i16,
            )
            .into_tuple();
            sync_handler.update_property(&self.behaviour, id as i32, val as i32);
        }
    }
}

impl ScreenHandler for EnchantingTableScreenHandler {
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
        self.inventory.on_close();
        // Return items to player
        for i in 0..2 {
            let stack = self.inventory.remove_stack(i);
            if !stack.is_empty() {
                offer_or_drop_stack(player, stack);
            }
        }
    }

    fn on_button_click(&mut self, player: &dyn InventoryPlayer, id: i32) -> bool {
        if !(0..3).contains(&id) {
            return false;
        }

        let level_req = self.level_requirements[id as usize];
        if level_req <= 0
            || (!player.is_creative() && player.experience_level() < level_req.max(id + 1))
        {
            return false;
        }

        let mut lapis_stack = self.inventory.get_stack(1);
        let lapis_cost = (id + 1) as u8;

        if !player.is_creative()
            && (lapis_stack.is_empty()
                || !is_lapis(&lapis_stack)
                || lapis_stack.item_count < lapis_cost)
        {
            return false;
        }

        // Perform enchantment
        let mut item_stack = self.inventory.get_stack(0);

        if item_stack.is_empty() || item_stack.item_count != 1 || item_stack.has_enchantments() {
            return false;
        }

        let mut random = self.create_enchantment_random(id as usize);
        let mut enchantments = Self::get_enchantment_list(&mut random, &item_stack, level_req);

        if enchantments.is_empty() {
            return false;
        }

        if player.fire_enchant_item_event(&item_stack, id, level_req, &mut enchantments)
            || enchantments.is_empty()
        {
            return false;
        }

        // A plugin may have replaced the input while deciding whether to allow the roll.
        if !item_stack.are_equal(&self.inventory.get_stack(0))
            || (!player.is_creative() && !lapis_stack.are_equal(&self.inventory.get_stack(1)))
        {
            return false;
        }
        if !player.is_creative() {
            player.add_experience_levels(-(id + 1));
            lapis_stack.decrement(lapis_cost);
            self.inventory.set_stack(1, lapis_stack);
        }

        for choice in enchantments {
            selection::add(&mut item_stack, choice);
        }
        self.inventory.set_stack(0, item_stack);

        // Update seed
        player.set_enchantment_seed(rand::random());
        self.enchantment_seed = player.enchantment_seed();

        self.update_enchantments(player);
        self.send_content_updates();

        // Vanilla plays the table use sound at a random pitch in [0.9, 1.0)
        let pitch = rand::random::<f32>().mul_add(0.1, 0.9);
        player.play_block_sound(Sound::BlockEnchantmentTableUse, pitch);

        player.increment_stat(
            StatisticCategory::Custom,
            CustomStatistic::EnchantItem as i32,
            1,
        );

        player.on_enchanted_item(level_req);

        true
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let mut stack_left = ItemStack::EMPTY.clone();
        let slot = self.get_behaviour().slots[slot_index as usize].clone();

        if slot.has_stack() {
            let mut slot_stack = slot.get_stack();
            stack_left = slot_stack.clone();

            if slot_index < 2 {
                // From enchanting to player
                if !self.insert_item(
                    &mut slot_stack,
                    2,
                    self.get_behaviour().slots.len() as i32,
                    true,
                ) {
                    return ItemStack::EMPTY.clone();
                }
            } else {
                // From player to enchanting
                // Lapis check
                if slot_stack.item == &Item::LAPIS_LAZULI {
                    if !self.insert_item(&mut slot_stack, 1, 2, false) {
                        return ItemStack::EMPTY.clone();
                    }
                } else if !self.insert_item(&mut slot_stack, 0, 1, false) {
                    return ItemStack::EMPTY.clone();
                }
            }

            if slot_stack.is_empty() {
                slot.set_stack(ItemStack::EMPTY.clone());
            } else {
                slot.set_stack(slot_stack);
            }

            self.update_enchantments(player);
        }

        stack_left
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: sculith_protocol::java::server::play::SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.internal_on_slot_click(slot_index, button, action_type, player);
        if slot_index == 0 || slot_index == 1 {
            self.update_enchantments(player);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lapis_slot_only_accepts_lapis_lazuli() {
        assert!(is_lapis(&ItemStack::new(1, &Item::LAPIS_LAZULI)));
        assert!(!is_lapis(&ItemStack::new(1, &Item::DIRT)));
    }

    use crate::{SimpleInventory, test_support::DummyPlayer};
    use sculith_data::data_component_impl::StoredEnchantmentsImpl;

    fn menu(player: &DummyPlayer) -> EnchantingTableScreenHandler {
        let slots: Arc<dyn Inventory> = Arc::new(SimpleInventory::new(2));
        EnchantingTableScreenHandler::new(1, &player.inventory, &slots, 0, 15)
    }

    #[test]
    fn a_stack_supplies_one_book_and_pays_for_one_stored_result() {
        let player = DummyPlayer::new(30, false);
        let mut handler = menu(&player);
        let slot = handler.get_behaviour().slots[0].clone();
        let remaining = slot.insert_stack(ItemStack::new(12, &Item::BOOK));
        assert_eq!(remaining.item_count, 11);
        assert_eq!(handler.inventory.get_stack(0).item_count, 1);
        handler
            .inventory
            .set_stack(1, ItemStack::new(6, &Item::LAPIS_LAZULI));
        handler.update_enchantments(&player);
        assert_eq!(handler.level_requirements, [8, 13, 30]);
        let clue = (handler.enchantment_id[2], handler.enchantment_level[2]);
        assert!(handler.on_button_click(&player, 2));
        let result = handler.inventory.get_stack(0);
        assert_eq!(result.item_count, 1);
        assert_eq!(result.item.id, Item::ENCHANTED_BOOK.id);
        assert!(!result.has_enchantments());
        assert!(
            result
                .get_data_component::<StoredEnchantmentsImpl>()
                .is_some_and(|data| data
                    .enchantment
                    .iter()
                    .any(|(enchant, rank)| (enchant.id as i32, *rank) == clue))
        );
        assert_eq!(handler.inventory.get_stack(1).item_count, 3);
        assert_eq!(player.experience_level(), 27);
        assert!(!handler.on_button_click(&player, 2));
        assert_eq!(player.experience_level(), 27);
    }

    #[test]
    fn a_cancelled_offer_or_oversized_input_costs_nothing() {
        let player = DummyPlayer::new(30, false);
        let mut handler = menu(&player);
        handler
            .inventory
            .set_stack(1, ItemStack::new(3, &Item::LAPIS_LAZULI));
        handler
            .inventory
            .set_stack(0, ItemStack::new(1, &Item::BOOK));
        assert!(!handler.on_button_click(&player, 0));
        handler
            .inventory
            .set_stack(0, ItemStack::new(2, &Item::BOOK));
        handler.update_enchantments(&player);
        assert_eq!(handler.level_requirements, [0; 3]);
        handler.level_requirements = [8, 13, 30];
        assert!(!handler.on_button_click(&player, 2));
        assert_eq!(handler.inventory.get_stack(0).item_count, 2);
        assert_eq!(handler.inventory.get_stack(1).item_count, 3);
        assert_eq!(player.experience_level(), 30);
    }

    #[test]
    fn axes_roll_primary_enchantments_and_books_remove_one_extra() {
        let axe = ItemStack::new(1, &Item::DIAMOND_AXE);
        let book = ItemStack::new(1, &Item::BOOK);
        let mut extra_rolls = 0;
        for seed in 0..128 {
            let choices = EnchantingTableScreenHandler::get_enchantment_list(
                &mut LegacyRand::from_seed(seed),
                &axe,
                30,
            );
            assert!(
                choices
                    .iter()
                    .all(|(enchant, _)| enchant.is_primary_item(axe.item))
            );
            assert!(
                choices
                    .iter()
                    .all(|(enchant, _)| *enchant != &Enchantment::SHARPNESS)
            );
            let options = LootEnchantOptions::Tag("minecraft:in_enchanting_table".into());
            let rolled = selection::roll(&book, &mut LegacyRand::from_seed(seed), &options, 30);
            let table = EnchantingTableScreenHandler::get_enchantment_list(
                &mut LegacyRand::from_seed(seed),
                &book,
                30,
            );
            assert_eq!(table.len(), rolled.len() - usize::from(rolled.len() > 1));
            extra_rolls += usize::from(rolled.len() > 1);
        }
        // Fixed legacy seeds make this deterministic. A half-power first extra
        // roll would lose nearly half these outcomes.
        assert!(extra_rolls > 60, "{extra_rolls}");
    }
}

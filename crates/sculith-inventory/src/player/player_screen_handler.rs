//! Player inventory screen handler.
//!
//! This module handles the player's inventory screen (opened with E key).
//! It includes:
//! - The 2x2 crafting grid (inventory crafting)
//! - Armor slots (head, chest, legs, feet)
//! - Main inventory (27 slots)
//! - Hotbar (9 slots)
//! - Offhand slot
//!
//! # Slot Layout
//!
//! The player screen handler uses the following slot indices:
//! - 0: Crafting result
//! - 1-4: Crafting grid (2x2)
//! - 5-8: Armor slots (head, chest, legs, feet)
//! - 9-35: Main inventory
//! - 36-44: Hotbar
//! - 45: Offhand

use super::player_inventory::PlayerInventory;
use crate::crafting::crafting_inventory::CraftingInventory;
use crate::crafting::crafting_screen_handler::CraftingScreenHandler;
use crate::crafting::recipes::RecipeFinderScreenHandler;
use crate::inventory::Inventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, sync_cursor_and_properties,
};
use crate::slot::{ArmorSlot, NormalSlot, Slot};
use sculith_data::data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl};
use sculith_data::item_stack::ItemStack;
use sculith_data::screen::WindowType;
use std::any::Any;
use std::ops::Range;
use std::sync::{Arc, RwLockWriteGuard};

/// Screen handler for the player's inventory.
///
/// Manages the player's inventory UI including crafting, armor, and
/// the main inventory. This is the default screen shown when pressing E.
pub struct PlayerScreenHandler {
    /// Core screen handler behavior (slots, sync ID, listeners).
    behaviour: ScreenHandlerBehaviour,
    /// The 2x2 crafting grid inventory.
    crafting_inventory: Arc<CraftingInventory>,
    player_inventory: Arc<PlayerInventory>,
    original_slots: Box<[Arc<dyn Slot>]>,
}

impl RecipeFinderScreenHandler for PlayerScreenHandler {}

impl CraftingScreenHandler<CraftingInventory> for PlayerScreenHandler {}

// TODO: Fully implement this
impl PlayerScreenHandler {
    const MAIN_SLOT_START: usize = 9;
    const MAIN_SLOT_END: usize = Self::MAIN_SLOT_START + PlayerInventory::MAIN_SIZE;
    const OFF_HAND: usize = Self::MAIN_SLOT_END;

    /// Equipment slot order for armor display.
    const EQUIPMENT_SLOT_ORDER: [EquipmentSlot; 4] = [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ];

    /// Checks if a slot index is in the hotbar.
    ///
    /// Hotbar slots are 36-44 in the protocol (0-indexed 36-44).
    #[must_use]
    pub fn is_in_hotbar(slot: u8) -> bool {
        (36..=45).contains(&slot)
    }

    /// Gets a slot by its index.
    pub fn get_slot(&self, slot: usize) -> Arc<dyn Slot> {
        self.behaviour.slots[slot].clone()
    }

    /// Gets the same crafting inventory used by the personal screen's input slots.
    #[must_use]
    pub fn crafting_inventory(&self) -> Arc<CraftingInventory> {
        self.crafting_inventory.clone()
    }

    /// Keeps the crafting inputs stable while the region prepares and applies an edit.
    #[must_use]
    pub fn try_crafting_inputs(&self) -> Option<RwLockWriteGuard<'_, Vec<ItemStack>>> {
        self.crafting_inventory.items.try_write().ok()
    }

    /// Creates a new player screen handler.
    ///
    /// # Arguments
    /// - `player_inventory` - The player's inventory
    /// - `window_type` - The window type (usually None for player inventory)
    /// - `sync_id` - The synchronization ID
    pub fn new(
        player_inventory: &Arc<PlayerInventory>,
        window_type: Option<WindowType>,
        sync_id: u8,
        provider: Option<Arc<dyn crate::crafting::recipe_provider::RecipeProvider>>,
    ) -> Self {
        let crafting_inventory = Arc::new(CraftingInventory::new(2, 2));

        let mut player_screen_handler = Self {
            behaviour: ScreenHandlerBehaviour::new(sync_id, window_type),
            crafting_inventory: crafting_inventory.clone(),
            player_inventory: player_inventory.clone(),
            original_slots: Box::default(),
        };

        player_screen_handler.add_recipe_slots(crafting_inventory, provider);

        // Add armor slots (head, chest, legs, feet)
        for i in 0..4 {
            player_screen_handler.add_slot(Arc::new(ArmorSlot::new(
                player_inventory.clone(),
                PlayerInventory::OFF_HAND_SLOT - 1 - i,
                Self::EQUIPMENT_SLOT_ORDER[i].clone(),
            )));
        }

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();

        // Add main inventory and hotbar
        player_screen_handler.add_player_slots(&player_inventory);
        player_screen_handler.add_slot(Arc::new(NormalSlot::new(
            player_inventory,
            PlayerInventory::OFF_HAND_SLOT,
        )));
        player_screen_handler.original_slots =
            player_screen_handler.behaviour.slots.as_slice().into();

        player_screen_handler
    }

    fn has_original_slots(&self, range: Range<usize>) -> bool {
        self.behaviour
            .slots
            .get(range.clone())
            .is_some_and(|slots| {
                slots
                    .iter()
                    .zip(&self.original_slots[range])
                    .all(|(slot, original)| Arc::ptr_eq(slot, original))
            })
    }

    #[inline]
    fn slot_matches(&self, index: usize, stack: &ItemStack) -> bool {
        let state = &self.behaviour;
        state.tracked_stacks[index].are_equal(stack)
            && (state.disable_sync
                || state.previous_tracked_stacks[index]
                    .received_stack
                    .as_ref()
                    .is_some_and(|previous| previous.are_equal(stack)))
    }

    fn inputs_and_equipment_are_synchronized(&self) -> bool {
        const FIRST_ARMOR: usize = PlayerScreenHandler::MAIN_SLOT_START - 4;
        if !self.has_original_slots(1..Self::MAIN_SLOT_START)
            || !self.has_original_slots(Self::OFF_HAND..Self::OFF_HAND + 1)
        {
            return false;
        }
        // Never hold an inventory guard across a listener or while taking the other guard.
        {
            let Ok(inputs) = self.crafting_inventory.items.try_read() else {
                return false;
            };
            if inputs.len() != FIRST_ARMOR - 1
                || !inputs
                    .iter()
                    .enumerate()
                    .all(|(i, stack)| self.slot_matches(1 + i, stack))
            {
                return false;
            }
        }
        let inventory = &self.player_inventory;
        let Ok(equipment) = inventory.entity_equipment.try_lock() else {
            return false;
        };
        let matches = |index, slot| {
            let stack = inventory
                .equipment_slots
                .get(&slot)
                .and_then(|key| equipment.equipment.get(key))
                .unwrap_or(ItemStack::EMPTY);
            self.slot_matches(index, stack)
        };
        // The original armor slots are in reverse inventory order. Offhand
        // shares the same equipment lock, so it needs no separate stack clone.
        (FIRST_ARMOR..Self::MAIN_SLOT_START).all(|index| {
            matches(
                index,
                PlayerInventory::OFF_HAND_SLOT - 1 - (index - FIRST_ARMOR),
            )
        }) && matches(Self::OFF_HAND, PlayerInventory::OFF_HAND_SLOT)
    }

    fn main_slots_are_synchronized(&self) -> bool {
        if !self.has_original_slots(Self::MAIN_SLOT_START..Self::MAIN_SLOT_END) {
            return false;
        }
        let Ok(stacks) = self.player_inventory.main_inventory.try_read() else {
            return false;
        };
        let (hotbar, main) = stacks.split_at(PlayerInventory::HOTBAR_SIZE);
        main.iter()
            .chain(hotbar)
            .enumerate()
            .all(|(offset, stack)| self.slot_matches(Self::MAIN_SLOT_START + offset, stack))
    }

    fn sync_slots(&mut self, slots: Range<usize>) {
        for slot in slots {
            let stack = self.behaviour.slots[slot].get_cloned_stack();
            self.behaviour.update_tracked_slot(slot, &stack);
            self.check_slot_updates(slot, stack);
        }
    }
}

impl ScreenHandler for PlayerScreenHandler {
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

    fn send_content_updates(&mut self) {
        let end = self.behaviour.slots.len();
        let prefix_end = Self::MAIN_SLOT_START.min(end);
        // Resolve crafting output first. Replaced, changed and hash-only slots
        // still use the ordered callbacks, which may modify later slots.
        self.sync_slots(0..end.min(1));
        let equipment_current = self.inputs_and_equipment_are_synchronized();
        if !equipment_current {
            self.sync_slots(1..prefix_end);
        }
        let start = if self.main_slots_are_synchronized() {
            // A callback in either preceding range can replace the offhand.
            Self::MAIN_SLOT_END + usize::from(equipment_current)
        } else {
            prefix_end
        };
        self.sync_slots(start..end);
        sync_cursor_and_properties(self);
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        //TODO: this.craftingResultInventory.clear();
        self.drop_inventory(player, self.crafting_inventory.clone());
    }

    /// Performs quick move (shift-click) for the given slot.
    ///
    /// The quick move logic depends on the source slot:
    /// - Crafting result (0) -> Player inventory (from end)
    /// - Crafting grid (1-4) -> Player inventory (from start)
    /// - Armor slots (5-8) -> Player inventory, unequips
    /// - Armor items -> Armor slots if empty
    /// - Offhand items -> Offhand slot if empty
    /// - Main inventory (9-35) -> Hotbar
    /// - Hotbar (36-44) -> Main inventory
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let slot = self.get_behaviour().slots[slot_index as usize].clone();

        if slot.has_stack() && slot.can_take_items(player) {
            let mut slot_stack = slot.get_stack();
            let stack_prev = slot_stack.clone();

            let equipment_slot = slot_stack
                .get_data_component::<EquippableImpl>()
                .map_or(&EquipmentSlot::MAIN_HAND, |equippable| equippable.slot);

            // Quick move logic based on source slot
            let success = if slot_index == 0 {
                // From crafting result slot (0) -> Player Inventory (9-45, from end)
                self.insert_item(&mut slot_stack, 9, 45, true)
            } else if (1..5).contains(&slot_index) {
                // From craft ingredient slots (1-4) -> Player Inventory (9-45, from start)
                self.insert_item(&mut slot_stack, 9, 45, false)
            } else if (5..9).contains(&slot_index) {
                // From armour slots (5-8) -> Player Inventory (9-45, from start)
                let result = self.insert_item(&mut slot_stack, 9, 45, false);

                if result {
                    player.enqueue_equipment_change(equipment_slot, ItemStack::EMPTY);
                }
                result
            } else if equipment_slot.slot_type() == EquipmentType::HumanoidArmor
                && self
                    .get_slot((8 - equipment_slot.get_entity_slot_id()) as usize)
                    .get_cloned_stack()
                    .is_empty()
                && self
                    .get_slot((8 - equipment_slot.get_entity_slot_id()) as usize)
                    .can_insert(&slot_stack)
            {
                // Into empty armour slots (5-8)
                let index = 8 - equipment_slot.get_entity_slot_id();
                let result = self.insert_item(&mut slot_stack, index, index + 1, false);

                if result {
                    let equipped = self.get_slot(index as usize).get_cloned_stack();
                    player.enqueue_equipment_change(equipment_slot, &equipped);
                }
                result
            } else if matches!(equipment_slot, EquipmentSlot::OffHand(_))
                && slot_index != 45
                && self.get_slot(45).get_cloned_stack().is_empty()
            {
                // Into empty offhand slot (45)
                let index = 45;
                let result = self.insert_item(&mut slot_stack, index, index + 1, false);

                if result {
                    player.enqueue_equipment_change(&EquipmentSlot::OFF_HAND, &stack_prev);
                }
                result
            } else if slot_index == 45 {
                // From offhand (45) -> Player Inventory (9-44)
                let result = self.insert_item(&mut slot_stack, 9, 45, false);

                if result {
                    // The remainder stays in the offhand, an empty one clears it
                    let remaining = if slot_stack.is_empty() {
                        ItemStack::EMPTY
                    } else {
                        &slot_stack
                    };
                    player.enqueue_equipment_change(&EquipmentSlot::OFF_HAND, remaining);
                }
                result
            } else if (9..36).contains(&slot_index) {
                // From main inventory (9-35) -> Hotbar (36-44)
                self.insert_item(&mut slot_stack, 36, 45, false)
            } else if (36..45).contains(&slot_index) {
                // From hotbar (36-44) -> Main inventory (9-35)
                self.insert_item(&mut slot_stack, 9, 36, false)
            } else {
                // Fallback to moving into the player inventory area
                self.insert_item(&mut slot_stack, 9, 45, false)
            };

            if !success {
                return ItemStack::EMPTY.clone();
            }

            let stack = slot_stack.clone();

            if stack.is_empty() {
                slot.set_stack_prev(ItemStack::EMPTY.clone(), stack_prev.clone());
            } else {
                slot.set_stack(stack.clone());
            }

            if stack.item_count == stack_prev.item_count {
                return ItemStack::EMPTY.clone();
            }

            let mut taken_stack = stack_prev.clone();
            taken_stack.set_count(stack_prev.item_count - stack.item_count);
            slot.on_take_item(player, &taken_stack);

            if slot_index == 0 {
                // From crafting result slot (0)
                // Notify the result slot to refill
                slot.on_quick_move_crafted(stack.clone(), stack_prev.clone());
                // For crafting result slot, drop any remaining items
                if !stack.is_empty() {
                    player.drop_item(stack, false);
                }
            }

            return stack_prev;
        }

        // Nothing changed
        ItemStack::EMPTY.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_equipment::EntityEquipment;
    use sculith_data::Enchantment;
    use sculith_data::data_component_impl::{EnchantmentsImpl, IDSet, IdOr};
    use sculith_data::entity::EntityType;
    use sculith_data::item::Item;
    use sculith_data::sound::Sound;
    use sculith_data::statistic::StatisticCategory;
    use sculith_protocol::java::client::play::{
        CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
        CSetPlayerInventory, CSetSelectedSlot,
    };
    use sculith_protocol::java::server::play::SlotActionType;
    use std::borrow::Cow;
    use std::sync::Mutex;

    struct TestPlayer {
        inventory: Arc<PlayerInventory>,
        creative: bool,
        equipment_changes: Mutex<Vec<(EquipmentSlot, ItemStack)>>,
        property_packets: Mutex<Vec<(i16, i16)>>,
    }

    impl InventoryPlayer for TestPlayer {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn drop_item(&self, _item: ItemStack, _retain_ownership: bool) {}
        fn get_inventory(&self) -> Arc<PlayerInventory> {
            self.inventory.clone()
        }
        fn has_infinite_materials(&self) -> bool {
            self.creative
        }
        fn is_creative(&self) -> bool {
            self.creative
        }
        fn experience_level(&self) -> i32 {
            0
        }
        fn add_experience_levels(&self, _levels: i32) {}
        fn enchantment_seed(&self) -> i32 {
            0
        }
        fn set_enchantment_seed(&self, _seed: i32) {}
        fn enqueue_inventory_packet(&self, _: &CSetContainerContent, _: Option<WindowType>) {}
        fn enqueue_slot_packet(&self, _: &CSetContainerSlot, _: Option<WindowType>, _: usize) {}
        fn enqueue_cursor_packet(&self, _: &CSetCursorItem) {}
        fn enqueue_property_packet(&self, packet: &CSetContainerProperty, _: Option<WindowType>) {
            self.property_packets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((packet.property, packet.value));
        }
        fn enqueue_slot_set_packet(&self, _: &CSetPlayerInventory) {}
        fn enqueue_set_held_item_packet(&self, _: &CSetSelectedSlot) {}
        fn enqueue_equipment_change(&self, slot: &EquipmentSlot, stack: &ItemStack) {
            self.equipment_changes
                .lock()
                .unwrap()
                .push((slot.clone(), stack.clone()));
        }
        fn award_experience(&self, _amount: i32) {}
        fn increment_stat(&self, _: StatisticCategory, _: i32, _: i32) {}
        fn play_block_sound(&self, _: Sound, _: f32) {}
    }

    fn make_handler(creative: bool) -> (PlayerScreenHandler, TestPlayer) {
        let inv = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(crate::build_equipment_slots()),
        ));
        let handler = PlayerScreenHandler::new(&inv, None, 0, None);
        let player = TestPlayer {
            inventory: inv,
            creative,
            equipment_changes: Mutex::new(Vec::new()),
            property_packets: Mutex::default(),
        };
        (handler, player)
    }

    struct MenuProperties<const N: usize>([std::sync::atomic::AtomicI32; N]);

    impl<const N: usize> crate::PropertyDelegate for MenuProperties<N> {
        fn get_property(&self, index: i32) -> i32 {
            self.0[index as usize].load(std::sync::atomic::Ordering::Relaxed)
        }

        fn set_property(&self, index: i32, value: i32) {
            self.0[index as usize].store(value, std::sync::atomic::Ordering::Relaxed);
        }

        fn get_properties_size(&self) -> i32 {
            N as i32
        }
    }

    fn packets(player: &TestPlayer) -> Vec<(i16, i16)> {
        player
            .property_packets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[test]
    fn menu_property_packets_follow_each_viewer_even_without_slot_changes() {
        use crate::{
            PropertyDelegate, SimpleInventory,
            generic_container_screen_handler::create_generic_9x3, screen_handler::ScreenProperty,
            sync_handler::SyncHandler,
        };
        let chest = Arc::new(SimpleInventory::new(27));
        let cursor = Arc::new(MenuProperties([(-1).into()]));
        let mut viewers = [1, 2].map(|id| {
            let (_, player) = make_handler(false);
            let player = Arc::new(player);
            let mut menu = create_generic_9x3(id, &player.inventory, chest.clone(), &*player);
            menu.get_behaviour_mut().window_type = Some(WindowType::Jukebox);
            menu.add_property(ScreenProperty::new(cursor.clone(), 0));
            let sync = Arc::new(SyncHandler::new());
            sync.store_player(player.clone());
            menu.update_sync_handler(sync);
            (menu, player)
        });

        // A jukebox can take a newly inserted disc before the next slot scan.
        // Its cursor still has to advance on both menus.
        viewers[1].0.disable_sync();
        cursor.set_property(0, 6);
        for (menu, _) in &mut viewers {
            menu.send_content_updates();
            menu.send_content_updates();
        }
        assert_eq!(packets(&viewers[0].1), [(0, -1), (0, 6)]);
        assert_eq!(packets(&viewers[1].1), [(0, -1)]);
        viewers[1].0.enable_sync();
        viewers[1].0.send_content_updates();
        cursor.set_property(0, 7);
        for (menu, player) in &mut viewers {
            menu.update_to_client();
            menu.send_content_updates();
            assert_eq!(packets(player), [(0, -1), (0, 6), (0, 7)]);
            assert_eq!(menu.get_behaviour().tracked_property_values, [7]);
        }
    }

    #[test]
    fn beacon_sends_one_change_per_property_and_preserves_the_index() {
        use crate::{
            PropertyDelegate, beacon_screen_handler::create_beacon_handler,
            sync_handler::SyncHandler,
        };
        let (_, player) = make_handler(false);
        let player = Arc::new(player);
        let state = Arc::new(MenuProperties([4, -1, -1].map(Into::into)));
        let mut menu = create_beacon_handler(3, &player.inventory, state.clone());
        let sync = Arc::new(SyncHandler::new());
        sync.store_player(player.clone());
        menu.update_sync_handler(sync);
        state.set_property(1, 2);
        state.set_property(2, 8);
        menu.send_content_updates();
        menu.send_content_updates();
        state.set_property(1, 3);
        menu.send_content_updates();
        assert_eq!(
            packets(&player),
            [(0, 4), (1, -1), (2, -1), (1, 2), (2, 8), (1, 3)]
        );
        assert_eq!(menu.get_behaviour().tracked_property_values, [4, 3, 8]);
    }

    #[test]
    fn settled_inputs_and_armor_recheck_changes_and_slot_replacements() {
        let (mut handler, player) = make_handler(false);
        handler.send_content_updates();
        assert!(handler.inputs_and_equipment_are_synchronized());
        let input = ItemStack::new(3, &Item::STONE);
        let helmet = ItemStack::new(1, &Item::IRON_HELMET);
        handler.crafting_inventory.set_stack(3, input.clone());
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert!(handler.behaviour.tracked_stacks[4].are_equal(&input));
        assert!(handler.inputs_and_equipment_are_synchronized());

        player.inventory.set_stack(39, helmet.clone());
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert!(handler.behaviour.tracked_stacks[5].are_equal(&helmet));
        assert!(handler.inputs_and_equipment_are_synchronized());
        handler.behaviour.previous_tracked_stacks[5].received_stack = None;
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert!(handler.inputs_and_equipment_are_synchronized());

        handler.behaviour.slots[5] = Arc::new(NormalSlot::new(player.inventory, 0));
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert!(handler.behaviour.tracked_stacks[5].is_empty());
    }

    #[test]
    fn personal_inventory_rescans_changed_contents_and_replaced_slots() {
        let (mut handler, player) = make_handler(false);
        assert!(!handler.main_slots_are_synchronized());
        handler.send_content_updates();
        assert!(handler.main_slots_are_synchronized());

        let item = ItemStack::new(4, &Item::STONE);
        player.inventory.set_slot(0, item.clone());
        assert!(!handler.main_slots_are_synchronized());
        handler.send_content_updates();
        assert!(handler.behaviour.tracked_stacks[36].are_equal(&item));
        assert!(handler.main_slots_are_synchronized());

        handler.behaviour.slots[9] = Arc::new(NormalSlot::new(player.inventory, 0));
        assert!(!handler.main_slots_are_synchronized());
        handler.send_content_updates();
        assert!(handler.behaviour.tracked_stacks[9].are_equal(&item));
    }

    #[test]
    fn binding_curse_blocks_non_creative_unequip_and_ctrl_q_hang() {
        let (mut handler, survival_player) = make_handler(false);
        let mut cursed_helmet = ItemStack::new(1, &Item::DIAMOND_HELMET);
        let binding = Enchantment::from_name("minecraft:binding_curse").unwrap();
        cursed_helmet.set_data_component(EnchantmentsImpl {
            enchantment: Cow::Owned(vec![(binding, 1)]),
        });
        handler.get_slot(5).set_stack(cursed_helmet);

        // Pickup, QuickMove, and Throw (Ctrl+Q) must all leave the cursed helmet in slot 5
        handler.on_slot_click(5, 0, SlotActionType::Pickup, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        handler.on_slot_click(5, 0, SlotActionType::QuickMove, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        handler.on_slot_click(5, 1, SlotActionType::Throw, &survival_player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        // Creative player CAN unequip it
        let creative_player = TestPlayer {
            inventory: survival_player.inventory,
            creative: true,
            equipment_changes: Mutex::new(Vec::new()),
            property_packets: Mutex::default(),
        };
        handler.on_slot_click(5, 0, SlotActionType::QuickMove, &creative_player);
        assert!(handler.get_slot(5).get_stack().is_empty());
    }

    #[test]
    fn allowed_entities_blocks_non_player_equippables_and_drag_clamps_max_stack() {
        let (mut handler, player) = make_handler(false);
        let mut wolf_helmet = ItemStack::new(1, &Item::STICK);
        wolf_helmet.set_data_component(EquippableImpl {
            slot: &EquipmentSlot::HEAD,
            equip_sound: IdOr::Id(Sound::ItemArmorEquipGeneric),
            asset_id: None,
            camera_overlay: None,
            allowed_entities: Some(IDSet::IDs(Cow::Borrowed(&[&EntityType::WOLF]))),
            dispensable: true,
            swappable: true,
            damage_on_hurt: true,
            equip_on_interact: false,
            can_be_sheared: false,
            shearing_sound: IdOr::Id(Sound::ItemShearsSnip),
        });
        handler.get_slot(9).set_stack(wolf_helmet);
        handler.on_slot_click(9, 0, SlotActionType::QuickMove, &player);
        assert!(handler.get_slot(5).get_stack().is_empty());

        handler
            .get_slot(10)
            .set_stack(ItemStack::new(1, &Item::DIAMOND_HELMET));
        handler.on_slot_click(10, 0, SlotActionType::QuickMove, &player);
        assert_eq!(
            handler.get_slot(5).get_stack().item.id,
            Item::DIAMOND_HELMET.id
        );

        // Left-dragging 20 ender pearls (max_stack_size = 16) across 1 empty slot vs 2 empty slots:
        // Put 20 pearls on cursor (cheated test stack) and drag across slots 10 and 11 (10 each <= 16),
        // then put 2 unstackable swords on cursor and drag across slots 12 and 13 -> 1 each!
        *handler
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ItemStack::new(4, &Item::DIAMOND_SWORD);
        handler.on_slot_click(-999, 0, SlotActionType::QuickCraft, &player); // start left drag
        handler.on_slot_click(12, 1, SlotActionType::QuickCraft, &player);
        handler.on_slot_click(13, 1, SlotActionType::QuickCraft, &player);
        handler.on_slot_click(-999, 2, SlotActionType::QuickCraft, &player); // end left drag
        assert_eq!(handler.get_slot(12).get_stack().item_count, 1);
        assert_eq!(handler.get_slot(13).get_stack().item_count, 1);
    }

    #[test]
    fn swap_key_broadcasts_armor_and_offhand_equipment_changes() {
        let (mut handler, player) = make_handler(false);
        let mut chestplate = ItemStack::new(1, &Item::DIAMOND_CHESTPLATE);
        chestplate.add_enchantment(&Enchantment::PROTECTION, 4);
        player.inventory.set_stack(2, chestplate);

        handler.on_slot_click(6, 2, SlotActionType::Swap, &player);
        let mut changes = player
            .equipment_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].0 == EquipmentSlot::CHEST);
        assert_eq!(changes[0].1.item.id, Item::DIAMOND_CHESTPLATE.id);
        changes.clear();
        drop(changes);

        handler.on_slot_click(6, 40, SlotActionType::Swap, &player);
        let changes = player.equipment_changes.lock().unwrap();
        assert_eq!(changes.len(), 2);
        assert!(changes[0].0 == EquipmentSlot::CHEST);
        assert!(changes[0].1.is_empty());
        assert!(changes[1].0 == EquipmentSlot::OFF_HAND);
        assert_eq!(changes[1].1.item.id, Item::DIAMOND_CHESTPLATE.id);
    }

    #[test]
    fn offhand_observes_listener_changes_and_replaced_slots_in_the_same_pass() {
        use crate::screen_handler::ScreenHandlerListener;

        struct EquipShield(Arc<PlayerInventory>);

        impl ScreenHandlerListener for EquipShield {
            fn on_slot_update(&self, _: &ScreenHandlerBehaviour, slot: u8, _: ItemStack) {
                if slot == 36 {
                    self.0.set_stack(
                        PlayerInventory::OFF_HAND_SLOT,
                        ItemStack::new(1, &Item::SHIELD),
                    );
                }
            }
        }

        let (mut handler, player) = make_handler(false);
        let index = PlayerScreenHandler::OFF_HAND;
        handler.send_content_updates();
        handler.add_listener(Arc::new(EquipShield(player.inventory.clone())));
        assert!(handler.inputs_and_equipment_are_synchronized());
        player
            .inventory
            .set_stack(0, ItemStack::new(2, &Item::STONE));
        handler.send_content_updates();
        assert_eq!(
            handler.behaviour.tracked_stacks[index].item.id,
            Item::SHIELD.id
        );
        assert!(handler.inputs_and_equipment_are_synchronized());

        let mut shield = ItemStack::new(1, &Item::SHIELD);
        shield.set_damage(11);
        player
            .inventory
            .set_stack(PlayerInventory::OFF_HAND_SLOT, shield);
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.disable_sync();
        handler.send_content_updates();
        assert_eq!(handler.behaviour.tracked_stacks[index].get_damage(), 11);
        handler.enable_sync();
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert!(handler.inputs_and_equipment_are_synchronized());

        handler.behaviour.slots[index] = Arc::new(NormalSlot::new(player.inventory, 0));
        assert!(!handler.inputs_and_equipment_are_synchronized());
        handler.send_content_updates();
        assert_eq!(
            handler.behaviour.tracked_stacks[index].item.id,
            Item::STONE.id
        );
    }

    #[test]
    fn personal_inventory_syncs_slot_metadata_once() {
        use crate::screen_handler::ScreenHandlerListener;
        use std::sync::atomic::Ordering;

        #[derive(Default)]
        struct SlotUpdates(Mutex<Vec<(u8, Option<i32>, i32)>>);

        impl ScreenHandlerListener for SlotUpdates {
            fn on_slot_update(
                &self,
                behaviour: &ScreenHandlerBehaviour,
                slot: u8,
                stack: ItemStack,
            ) {
                let index = usize::from(slot);
                assert!(behaviour.tracked_stacks[index].are_equal(&stack));
                let previous_damage = behaviour.previous_tracked_stacks[index]
                    .received_stack
                    .as_ref()
                    .map(ItemStack::get_damage);
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((slot, previous_damage, stack.get_damage()));
            }
        }

        const HELMET_SLOT: usize = 5;
        let (mut handler, _) = make_handler(false);
        let mut helmet = ItemStack::new(1, &Item::DIAMOND_HELMET);
        helmet.set_damage(7);
        handler.get_slot(HELMET_SLOT).set_stack(helmet.clone());
        handler.send_content_updates();

        let updates = Arc::new(SlotUpdates::default());
        handler.add_listener(updates.clone());
        let old_revision = handler.behaviour.revision.load(Ordering::Relaxed);
        helmet.set_damage(19);
        handler.get_slot(HELMET_SLOT).set_stack(helmet.clone());
        handler.send_content_updates();

        assert!(handler.behaviour.tracked_stacks[HELMET_SLOT].are_equal(&helmet));
        assert!(
            handler.behaviour.previous_tracked_stacks[HELMET_SLOT]
                .received_stack
                .as_ref()
                .is_some_and(|stack| stack.are_equal(&helmet))
        );
        let revision = handler.behaviour.revision.load(Ordering::Relaxed);
        assert_eq!(revision, old_revision + 1);
        handler.send_content_updates();
        assert_eq!(handler.behaviour.revision.load(Ordering::Relaxed), revision);
        let updates = updates
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(updates.as_slice(), [(5, Some(7), 19)]);
    }
}

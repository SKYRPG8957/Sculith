use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};

use crate::player::player_inventory::PlayerInventory;
use crate::screen_handler::{InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour};
use crate::slot::Slot;

use crate::inventory::Inventory;
use crate::inventory::SimpleInventory;
use sculith_data::data_component_impl::{MapIdImpl, MapPostProcessingImpl};
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::screen::WindowType;
use sculith_data::sound::Sound;
use sculith_data::statistic::StatisticCategory;
use sculith_data::tag::{self, Taggable};
use sculith_protocol::java::server::play::SlotActionType;

#[must_use]
pub fn is_map_item(stack: &ItemStack) -> bool {
    !stack.is_empty()
        && stack.item.has_tag(&tag::Item::MINECRAFT_CLONABLE_MAPS)
        && stack.get_data_component::<MapIdImpl>().is_some()
}

#[must_use]
pub const fn is_additional_item(stack: &ItemStack) -> bool {
    stack.item.id == Item::PAPER.id
        || stack.item.id == Item::MAP.id
        || stack.item.id == Item::GLASS_PANE.id
}

/// Validate the actual saved map, even when making an unchanged copy.
/// A preview carries a pending operation and must never be accepted as an input.
#[must_use]
pub fn cartography_map_state(
    player: &dyn InventoryPlayer,
    map: &ItemStack,
    additional: &ItemStack,
) -> Option<(bool, i8)> {
    if !is_map_item(map)
        || additional.is_empty()
        || map.uid == additional.uid
        || map.item_count > map.get_max_stack_size()
        || additional.item_count > additional.get_max_stack_size()
        || pending(map)
    {
        return None;
    }
    let id = map.get_data_component::<MapIdImpl>()?.id;
    let (locked, scale) = player.map_state(id)?;
    if id < 0 || !(0..=4).contains(&scale) {
        return None;
    }
    Some((locked, scale))
}

#[must_use]
pub fn cartography_result(
    player: &dyn InventoryPlayer,
    map: &ItemStack,
    additional: &ItemStack,
) -> Option<ItemStack> {
    let (locked, scale) = cartography_map_state(player, map, additional)?;
    if additional.item.id == Item::MAP.id {
        return (map.get_max_stack_size() >= 2).then(|| map.copy_with_count(2));
    }
    if locked {
        return None;
    }
    let operation = if additional.item.id == Item::PAPER.id
        && scale < 4
        && map.item.has_tag(&tag::Item::MINECRAFT_EXTENDABLE_MAPS)
    {
        MapPostProcessingImpl::SCALE
    } else if additional.item.id == Item::GLASS_PANE.id {
        MapPostProcessingImpl::LOCK
    } else {
        return None;
    };
    let mut result = map.copy_with_count(1);
    result.set_data_component(operation);
    Some(result)
}

fn pending(stack: &ItemStack) -> bool {
    stack
        .get_data_component::<MapPostProcessingImpl>()
        .and_then(|v| v.processing)
        .is_some()
}

/// Run only once the complete destination is reserved and plugin checks have passed.
/// A failed map allocation leaves the pending marker intact; do not charge either input.
#[must_use]
pub fn finish_cartography(player: &dyn InventoryPlayer, output: &mut ItemStack) -> bool {
    let Some(id) = output.get_data_component::<MapIdImpl>().map(|v| v.id) else {
        return false;
    };
    if !pending(output) {
        return true;
    }
    player.on_crafted_post_process(output);
    !pending(output)
        && output
            .get_data_component::<MapIdImpl>()
            .is_some_and(|v| v.id >= 0 && v.id != id)
}

pub fn record_cartography(player: &dyn InventoryPlayer, output: &ItemStack) {
    player.increment_stat(
        StatisticCategory::Crafted,
        i32::from(output.item.id),
        i32::from(output.item_count),
    );
    player.play_block_sound(Sound::UiCartographyTableTakeResult, 1.0);
}

// For a shift click, the hotbar is searched backwards before the main inventory.
// Two clones can span two partial stacks. No destination is modified until both fit.
fn shift_result(player: &dyn InventoryPlayer, output: &mut ItemStack) -> Option<()> {
    let inventory = player.get_inventory();
    let mut slots = inventory
        .main_inventory
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut indices = (0..9).rev().chain((9..slots.len()).rev());
    let mut remaining = output.item_count;
    let mut merges = Vec::with_capacity(2);
    if !pending(output) {
        for index in indices.clone() {
            let stack = &slots[index];
            if !stack.is_empty() && stack.are_items_and_components_equal(output) {
                let count =
                    remaining.min(stack.get_max_stack_size().saturating_sub(stack.item_count));
                if count > 0 {
                    merges.push((index, count));
                    remaining -= count;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    }
    if remaining > 0 {
        let index = indices.find(|&i| slots[i].is_empty())?;
        if !finish_cartography(player, output) {
            return None;
        }
        slots[index] = output.copy_with_count(remaining);
    }
    for (index, count) in merges {
        slots[index].increment(count);
    }
    Some(())
}

fn swap_result(player: &dyn InventoryPlayer, output: &mut ItemStack, button: i32) -> Option<()> {
    let inventory = player.get_inventory();
    if button == 40 {
        let slot = inventory.equipment_slots.get(&40)?;
        let mut equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !equipment.get(slot).is_empty() || !finish_cartography(player, output) {
            return None;
        }
        equipment.put(slot, output.clone());
    } else {
        let mut slots = inventory
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = slots[..9].get_mut(usize::try_from(button).ok()?)?;
        if !slot.is_empty() || !finish_cartography(player, output) {
            return None;
        }
        *slot = output.clone();
    }
    Some(())
}

pub struct CartographyTableScreenHandler {
    behaviour: ScreenHandlerBehaviour,
    pub input_inventory: Arc<SimpleInventory>,
    pub output_inventory: Arc<SimpleInventory>,
}

impl CartographyTableScreenHandler {
    pub const MAP_SLOT: usize = 0;
    pub const ADDITIONAL_SLOT: usize = 1;
    pub const RESULT_SLOT: usize = 2;
    pub const INV_SLOT_START: usize = 3;
    pub const INV_SLOT_END: usize = 30;
    pub const USE_ROW_SLOT_START: usize = 30;
    pub const USE_ROW_SLOT_END: usize = 39;

    pub fn new(sync_id: u8, player_inventory: &Arc<PlayerInventory>) -> Self {
        let behaviour = ScreenHandlerBehaviour::new(sync_id, Some(WindowType::CartographyTable));
        let input_inventory = Arc::new(SimpleInventory::new(2));
        let output_inventory = Arc::new(SimpleInventory::new(1));

        let mut handler = Self {
            behaviour,
            input_inventory: input_inventory.clone(),
            output_inventory: output_inventory.clone(),
        };

        handler.add_slot(Arc::new(CartographyMapSlot::new(
            input_inventory.clone() as Arc<dyn Inventory>,
            0,
        )));
        handler.add_slot(Arc::new(CartographyAdditionalSlot::new(
            input_inventory.clone() as Arc<dyn Inventory>,
            1,
        )));
        handler.add_slot(Arc::new(CartographyResultSlot::new(
            output_inventory as Arc<dyn Inventory>,
            input_inventory as Arc<dyn Inventory>,
            0,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        handler
    }

    pub fn slots_changed(&mut self) {
        self.slots_changed_with_player(None);
    }

    pub fn slots_changed_with_player(&mut self, player: Option<&dyn InventoryPlayer>) {
        self.setup_result_slot_with_player(player);
    }
    pub fn setup_result_slot(&mut self) {
        self.setup_result_slot_with_player(None);
    }
    pub fn setup_result_slot_with_player(&mut self, player: Option<&dyn InventoryPlayer>) {
        if let Some(player) = player {
            self.refresh(player);
        } else {
            self.output_inventory.set_stack(0, ItemStack::EMPTY.clone());
        }
    }
    fn result(&self, player: &dyn InventoryPlayer) -> Option<ItemStack> {
        cartography_result(
            player,
            &self.input_inventory.get_stack(0),
            &self.input_inventory.get_stack(1),
        )
    }
    pub fn refresh(&self, player: &dyn InventoryPlayer) {
        let output = self
            .result(player)
            .unwrap_or_else(|| ItemStack::EMPTY.clone());
        if !self.output_inventory.get_stack(0).are_equal(&output) {
            self.output_inventory.set_stack(0, output);
        }
    }

    /// Java commits a whole recipe in one click. Throw is reserved for the
    /// successful spawn callback, never a speculative drop during menu handling.
    #[must_use]
    pub fn take_result(
        &self,
        player: &dyn InventoryPlayer,
        action: &SlotActionType,
        button: i32,
    ) -> Option<ItemStack> {
        let state = &self.behaviour;
        if player.is_spectator()
            || (Self::RESULT_SLOT < state.container_slots && !state.allow_grab_items)
            || !state.slots[Self::RESULT_SLOT].can_take_items(player)
        {
            return None;
        }
        let mut result = self.result(player)?;
        if !self.output_inventory.get_stack(0).are_equal(&result) {
            return None;
        }
        match action {
            SlotActionType::Pickup if matches!(button, 0 | 1) => {
                let mut cursor = state
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if cursor.is_empty() {
                    if !finish_cartography(player, &mut result) {
                        return None;
                    }
                    *cursor = result.clone();
                } else if !pending(&result)
                    && cursor.are_items_and_components_equal(&result)
                    && cursor
                        .get_max_stack_size()
                        .saturating_sub(cursor.item_count)
                        >= result.item_count
                {
                    cursor.increment(result.item_count);
                } else {
                    return None;
                }
            }
            SlotActionType::QuickMove if matches!(button, 0 | 1) => {
                shift_result(player, &mut result)?;
            }
            SlotActionType::Swap => swap_result(player, &mut result, button)?,
            SlotActionType::Throw if matches!(button, 0 | 1) => {
                if !state
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
                    || !finish_cartography(player, &mut result)
                {
                    return None;
                }
            }
            _ => return None,
        }
        self.input_inventory.remove_stack_specific(0, 1);
        self.input_inventory.remove_stack_specific(1, 1);
        self.refresh(player);
        Some(result)
    }
}

impl ScreenHandler for CartographyTableScreenHandler {
    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        if slot_index == Self::RESULT_SLOT as i32 {
            if action_type != SlotActionType::Throw
                && let Some(output) = self.take_result(player, &action_type, button)
            {
                record_cartography(player, &output);
            }
        } else {
            self.internal_on_slot_click(slot_index, button, action_type, player);
        }
        self.slots_changed_with_player(Some(player));
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let Some(slot) = self.get_behaviour().slots.get(slot_index as usize).cloned() else {
            return ItemStack::EMPTY.clone();
        };
        if !slot.has_stack() {
            return ItemStack::EMPTY.clone();
        }

        if slot_index == Self::RESULT_SLOT as i32 {
            let Some(output) = self.take_result(player, &SlotActionType::QuickMove, 0) else {
                return ItemStack::EMPTY.clone();
            };
            record_cartography(player, &output);
            return output;
        }
        let mut stack = slot.get_cloned_stack();
        let clicked = stack.clone();
        if slot_index != 1 && slot_index != 0 {
            if is_map_item(&stack) {
                if !self.insert_item(&mut stack, 0, 1, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if !is_additional_item(&stack) {
                if (3..30).contains(&slot_index) {
                    if !self.insert_item(&mut stack, 30, 39, false) {
                        return ItemStack::EMPTY.clone();
                    }
                } else if (30..39).contains(&slot_index)
                    && !self.insert_item(&mut stack, 3, 30, false)
                {
                    return ItemStack::EMPTY.clone();
                }
            } else if !self.insert_item(&mut stack, 1, 2, false) {
                return ItemStack::EMPTY.clone();
            }
        } else if !self.insert_item(&mut stack, 3, 39, false) {
            return ItemStack::EMPTY.clone();
        }

        slot.set_stack(if stack.is_empty() {
            ItemStack::EMPTY.clone()
        } else {
            stack.clone()
        });
        slot.mark_dirty();
        self.slots_changed_with_player(Some(player));

        if stack.item_count == clicked.item_count {
            return ItemStack::EMPTY.clone();
        }

        slot.on_take_item(player, &stack);
        self.slots_changed_with_player(Some(player));

        clicked
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.output_inventory.set_stack(0, ItemStack::EMPTY.clone());
        self.drop_inventory(player, self.input_inventory.clone());
    }
}

pub struct CartographyMapSlot {
    inventory: Arc<dyn Inventory>,
    index: usize,
    id: AtomicU8,
}

impl CartographyMapSlot {
    pub fn new(inventory: Arc<dyn Inventory>, index: usize) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for CartographyMapSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        is_map_item(stack)
    }

    fn get_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn get_cloned_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn has_stack(&self) -> bool {
        !self.inventory.get_stack(self.index).is_empty()
    }

    fn set_stack(&self, stack: ItemStack) {
        self.inventory.set_stack(self.index, stack);
    }

    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {}

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

pub struct CartographyAdditionalSlot {
    inventory: Arc<dyn Inventory>,
    index: usize,
    id: AtomicU8,
}

impl CartographyAdditionalSlot {
    pub fn new(inventory: Arc<dyn Inventory>, index: usize) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for CartographyAdditionalSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        is_additional_item(stack)
    }

    fn get_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn get_cloned_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn has_stack(&self) -> bool {
        !self.inventory.get_stack(self.index).is_empty()
    }

    fn set_stack(&self, stack: ItemStack) {
        self.inventory.set_stack(self.index, stack);
    }

    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {}

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

pub struct CartographyResultSlot {
    inventory: Arc<dyn Inventory>,
    input_inventory: Arc<dyn Inventory>,
    last_sound_time: AtomicI64,
    index: usize,
    id: AtomicU8,
}

impl CartographyResultSlot {
    pub fn new(
        inventory: Arc<dyn Inventory>,
        input_inventory: Arc<dyn Inventory>,
        index: usize,
    ) -> Self {
        Self {
            inventory,
            input_inventory,
            last_sound_time: AtomicI64::new(0),
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for CartographyResultSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }

    fn on_take_item(&self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        self.input_inventory.remove_stack_specific(0, 1);
        self.input_inventory.remove_stack_specific(1, 1);
        player.increment_stat(
            StatisticCategory::Crafted,
            stack.item.id as i32,
            stack.item_count as i32,
        );
        let game_time = player.game_time();
        if self.last_sound_time.swap(game_time, Ordering::Relaxed) != game_time {
            player.play_block_sound(Sound::UiCartographyTableTakeResult, 1.0);
        }
        self.mark_dirty();
    }

    fn get_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn get_cloned_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn has_stack(&self) -> bool {
        !self.inventory.get_stack(self.index).is_empty()
    }

    fn set_stack(&self, stack: ItemStack) {
        self.inventory.set_stack(self.index, stack);
    }

    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {}

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

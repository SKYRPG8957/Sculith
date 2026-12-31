use crate::{
    entity_equipment::EntityEquipment, player::player_inventory::PlayerInventory,
    screen_handler::InventoryPlayer,
};
use sculith_data::{item_stack::ItemStack, screen::WindowType};
use sculith_protocol::java::client::play::{
    CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
    CSetPlayerInventory, CSetSelectedSlot,
};
use std::sync::Mutex;
use std::sync::atomic::AtomicI32;
use std::{
    any::Any,
    sync::{Arc, atomic::Ordering},
};

pub struct DummyPlayer {
    pub exp_level: AtomicI32,
    pub creative: bool,
    pub inventory: Arc<PlayerInventory>,
}

impl DummyPlayer {
    pub fn new(exp_level: i32, creative: bool) -> Self {
        Self {
            exp_level: AtomicI32::new(exp_level),
            creative,
            inventory: Arc::new(PlayerInventory::new(
                Arc::new(Mutex::new(EntityEquipment::new())),
                Arc::new(rustc_hash::FxHashMap::default()),
            )),
        }
    }
}

impl InventoryPlayer for DummyPlayer {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn drop_item(&self, _item: ItemStack, _retain_ownership: bool) {}

    fn is_creative(&self) -> bool {
        self.creative
    }

    fn has_infinite_materials(&self) -> bool {
        self.creative
    }

    fn experience_level(&self) -> i32 {
        self.exp_level.load(Ordering::Relaxed)
    }

    fn add_experience_levels(&self, levels: i32) {
        self.exp_level.fetch_add(levels, Ordering::Relaxed);
    }

    fn enchantment_seed(&self) -> i32 {
        0
    }

    fn set_enchantment_seed(&self, _seed: i32) {}

    fn get_inventory(&self) -> Arc<PlayerInventory> {
        self.inventory.clone()
    }

    fn enqueue_inventory_packet(
        &self,
        _packet: &CSetContainerContent,
        _window_type: Option<WindowType>,
    ) {
    }

    fn enqueue_slot_packet(
        &self,
        _packet: &CSetContainerSlot,
        _window_type: Option<WindowType>,
        _total_slots: usize,
    ) {
    }

    fn enqueue_cursor_packet(&self, _packet: &CSetCursorItem) {}

    fn enqueue_property_packet(
        &self,
        _packet: &CSetContainerProperty,
        _window_type: Option<WindowType>,
    ) {
    }

    fn enqueue_slot_set_packet(&self, _packet: &CSetPlayerInventory) {}

    fn enqueue_set_held_item_packet(&self, _packet: &CSetSelectedSlot) {}

    fn enqueue_equipment_change(
        &self,
        _slot: &sculith_data::data_component_impl::EquipmentSlot,
        _stack: &ItemStack,
    ) {
    }

    fn award_experience(&self, _amount: i32) {}

    fn increment_stat(
        &self,
        _category: sculith_data::statistic::StatisticCategory,
        _stat_id: i32,
        _amount: i32,
    ) {
    }

    fn play_block_sound(&self, _sound: sculith_data::sound::Sound, _pitch: f32) {}
}

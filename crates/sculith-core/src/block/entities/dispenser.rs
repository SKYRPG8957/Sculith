use crate::block::entities::BlockEntity;
use rand::{RngExt, rng};
use sculith_data::{data_component_impl::ContainerLootImpl, item_stack::ItemStack};
use sculith_inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use std::any::Any;
use std::array::from_fn;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub struct DispenserBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub metadata: super::ContainerMetadata,
    pub(crate) loot_table: Mutex<Option<String>>,
    pub(crate) loot_table_seed: AtomicI64,
    pub(crate) opening_loot: AtomicBool,
}

impl BlockEntity for DispenserBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // A save during the loot hook must preserve either the original roll
        // or the completed inventory. Never serialize both.
        let pending = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = pending.as_ref() {
            nbt.put_string("LootTable", key.clone());
            let seed = self.loot_table_seed.load(Ordering::Relaxed);
            if seed != 0 {
                nbt.put_long("LootTableSeed", seed);
            }
        } else {
            let items = self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if items.iter().all(ItemStack::is_empty) {
                nbt.put_list("Items", Vec::new());
            } else {
                sync_write_items_to_nbt(items.as_slice(), nbt);
            }
        }
        drop(pending);
        self.metadata.write_nbt(nbt);
    }

    fn from_nbt(nbt: &sculith_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut dispenser = Self {
            metadata: super::ContainerMetadata::from_nbt(nbt),
            ..Self::new(position)
        };
        if let Some(key) = nbt.get_string("LootTable") {
            dispenser.loot_table = Mutex::new(Some(key.to_owned()));
            dispenser.loot_table_seed = AtomicI64::new(nbt.get_long("LootTableSeed").unwrap_or(0));
        } else {
            sculith_inventory::sync_read_items_from_nbt(
                nbt,
                dispenser
                    .items
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
        dispenser
    }

    fn has_loot_table(&self) -> bool {
        self.loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
        if let Some(loot) = stack.get_data_component::<ContainerLootImpl>() {
            let mut pending = self
                .loot_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.loot_table_seed.store(loot.seed, Ordering::Relaxed);
            *pending = Some(loot.loot_table.clone());
            return;
        }
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::apply_container_items_to_slice(stack, &mut *items);
    }

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_name_only(stack);
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
        let pending = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = pending.as_ref() {
            stack.set_data_component(ContainerLootImpl {
                loot_table: key.clone(),
                seed: self.loot_table_seed.load(Ordering::Relaxed),
            });
            return;
        }
        drop(pending);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::collect_container_items_from_slice(&*items, stack);
    }

    fn get_lock(&self) -> Option<sculith_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<sculith_util::text::TextComponent> {
        self.metadata.get_custom_name()
    }

    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self)
    }

    fn is_comparator_dirty(&self) -> bool {
        self.comparator_dirty.load(Ordering::Relaxed)
    }

    fn clear_comparator_dirty(&self) {
        self.comparator_dirty.store(false, Ordering::Relaxed);
    }

    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Ok(items) = self.items.try_read() {
            sync_write_items_to_nbt(items.as_slice(), &mut nbt);
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: sculith_data::BlockStateId,
    ) -> Option<NbtCompound> {
        Some(crate::block::entities::bedrock::build_container_actor(
            "Dispenser",
            self.position,
            None,
        ))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl DispenserBlockEntity {
    pub const INVENTORY_SIZE: usize = 9;
    pub const ID: &'static str = "minecraft:dispenser";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            metadata: super::ContainerMetadata::default(),
            loot_table: Mutex::new(None),
            loot_table_seed: AtomicI64::new(0),
            opening_loot: AtomicBool::new(false),
        }
    }

    pub fn get_random_slot(&self) -> Option<(usize, ItemStack)> {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut occupied = [0; Self::INVENTORY_SIZE];
        let mut count = 0;
        for (index, item) in items.iter().enumerate() {
            if !item.is_empty() {
                occupied[count] = index;
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let slot = occupied[rng().random_range(0..count)];
        Some((slot, items[slot].clone()))
    }
}

impl Inventory for DispenserBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.iter().all(ItemStack::is_empty)
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot].clone()
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone());
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = if !items[slot].is_empty() && amount > 0 {
            items[slot].split(amount)
        } else {
            ItemStack::EMPTY.clone()
        };
        self.mark_dirty();
        res
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items[slot] = stack;
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for DispenserBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}

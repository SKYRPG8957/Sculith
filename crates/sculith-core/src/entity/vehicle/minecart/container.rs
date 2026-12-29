use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};

use sculith_data::item_stack::ItemStack;
use sculith_inventory::generic_container_screen_handler::{create_generic_9x3, create_hopper};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use sculith_inventory::{Clearable, Inventory};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::vector3::Vector3;
use sculith_util::text::TextComponent;

use crate::{
    entity::{Entity, player::Player},
    world::{
        World,
        loot::{ContainerLoot, LootContextParameters},
    },
};

pub struct MinecartInventory {
    items: RwLock<Vec<ItemStack>>,
    size: usize,
    loot_table: Mutex<Option<(String, i64)>>,
    damaging: AtomicBool,
}

impl MinecartInventory {
    pub fn new(size: usize) -> Self {
        Self {
            items: RwLock::new(vec![ItemStack::EMPTY.clone(); size]),
            size,
            loot_table: Mutex::new(None),
            damaging: AtomicBool::new(false),
        }
    }

    pub(crate) fn begin_damage(&self) -> Option<DamageGuard<'_>> {
        if self.damaging.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(DamageGuard(&self.damaging))
    }

    pub fn read_nbt(&self, nbt: &NbtCompound) {
        let loot_table = nbt.get_string("LootTable").map(|loot_table| {
            (
                loot_table.to_owned(),
                nbt.get_long("LootTableSeed").unwrap_or(0),
            )
        });
        let mut items = vec![ItemStack::EMPTY.clone(); self.size];
        self.read_data(nbt, &mut items);
        let mut key = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = items;
        *key = loot_table;
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Snapshot both fields in the same order as the payout. Contention
        // must never turn a populated vehicle into an empty one on disk.
        let key = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((loot_table, seed)) = key.as_ref() {
            nbt.put_string("LootTable", loot_table.clone());
            if *seed != 0 {
                nbt.put_long("LootTableSeed", *seed);
            }
        }
        let mut list = Vec::new();
        for (slot, stack) in items.iter().enumerate() {
            if !stack.is_empty() {
                let mut compound = NbtCompound::new();
                compound.put_byte("Slot", slot as i8);
                stack.write_item_stack(&mut compound);
                list.push(sculith_nbt::tag::NbtTag::Compound(compound));
            }
        }
        if key.is_none() || !list.is_empty() {
            nbt.put_list("Items", list);
        }
    }

    pub fn has_loot_table(&self) -> bool {
        self.loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn roll(key: &str, seed: i64, params: &LootContextParameters<'_>) -> Option<ContainerLoot> {
        let table = params.world.map_or_else(
            || crate::world::loot::get_loot_table(key),
            |world| world.get_loot_table(key),
        )?;
        table.generate_container_loot(seed, params)
    }

    fn fill(mut loot: ContainerLoot, items: &mut [ItemStack]) {
        let available = items
            .iter()
            .enumerate()
            .filter_map(|(slot, item)| item.is_empty().then_some(slot))
            .collect();
        loot.distribute(available, |slot, item| items[slot] = item);
    }

    pub fn unpack_loot(&self, params: &LootContextParameters<'_>) {
        // A destruction hook may inspect the vehicle and then veto the hit.
        if self.damaging.load(Ordering::Acquire) {
            return;
        }
        let current = || {
            self.loot_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let Some(expected) = current().clone() else {
            return;
        };
        // Keep the key visible to saves throughout a cold structure lookup.
        let Some(loot) = Self::roll(&expected.0, expected.1, params) else {
            return;
        };
        let mut key = current();
        if key.as_ref() == Some(&expected) && !self.damaging.load(Ordering::Acquire) {
            let mut items = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::fill(loot, &mut items);
            *key = None;
        }
    }

    pub(crate) fn ready_for_transfer(&self, entity: &Entity) -> bool {
        if !entity.is_alive() {
            return false;
        }
        if self.has_loot_table() {
            let world = entity.world.load();
            self.unpack_loot(&LootContextParameters {
                world: Some(&world),
                position: Some(entity.pos.load()),
                ..Default::default()
            });
            return entity.is_alive() && !self.has_loot_table();
        }
        true
    }

    pub(crate) fn remove_with_contents(
        &self,
        entity: &Entity,
        world: &Arc<World>,
    ) -> Option<Vec<ItemStack>> {
        let expected = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let loot = if let Some((key, seed)) = &expected {
            Some(Self::roll(
                key,
                *seed,
                &LootContextParameters {
                    world: Some(world),
                    position: Some(entity.pos.load()),
                    ..Default::default()
                },
            )?)
        } else {
            None
        };
        let mut contents = vec![ItemStack::EMPTY.clone(); self.size];
        // The transfer callback runs inside the world removal fence. Only
        // move the slots here. Publish maps and spawn drops outside it.
        if !world.remove_entity_into(entity, |claim| {
            let Ok(mut key) = self.loot_table.try_lock() else {
                return;
            };
            if *key != expected || !Arc::ptr_eq(world, &entity.world.load()) {
                return;
            }
            let Ok(mut items) = self.items.try_write() else {
                return;
            };
            if claim() {
                *key = None;
                std::mem::swap(&mut *items, &mut contents);
            }
        }) {
            return None;
        }
        if let Some(loot) = loot {
            Self::fill(loot, &mut contents);
        }
        Some(contents)
    }
}

// No mutex crosses a plugin callback. Nested damage of the same container
// cannot run another destruction hook or claim a second set of drops.
pub struct DamageGuard<'a>(&'a AtomicBool);

impl Drop for DamageGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Inventory for MinecartInventory {
    fn size(&self) -> usize {
        self.size
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.iter().all(ItemStack::is_empty)
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
            .clone()
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone())
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !items[slot].is_empty() && amount > 0 {
            items[slot].split(amount)
        } else {
            ItemStack::EMPTY.clone()
        }
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        self.items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[slot] = stack;
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for MinecartInventory {
    fn clear(&self) {
        self.items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fill_with(|| ItemStack::EMPTY.clone());
    }
}

struct MinecartScreenFactory {
    inventory: Arc<MinecartInventory>,
    title: TextComponent,
    hopper: bool,
}

impl ScreenHandlerFactory for MinecartScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        if self.inventory.has_loot_table() {
            return None;
        }
        let inventory: Arc<dyn Inventory> = self.inventory.clone();
        let handler = if self.hopper {
            create_hopper(sync_id, player_inventory, inventory, player)
        } else {
            create_generic_9x3(sync_id, player_inventory, inventory, player)
        };
        Some(Arc::new(Mutex::new(handler)) as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        self.title.clone()
    }
}

pub fn open(
    entity: &Entity,
    player: &Arc<Player>,
    inventory: &Arc<MinecartInventory>,
    title: TextComponent,
    hopper: bool,
) -> bool {
    if !player.is_spectator() {
        let world = entity.world.load();
        inventory.unpack_loot(&crate::world::loot::LootContextParameters {
            world: Some(&world),
            position: Some(entity.pos.load()),
            this_entity: Some(player.as_ref()),
            luck: player
                .living_entity
                .get_attribute_value(&sculith_data::attributes::Attributes::LUCK)
                as f32,
            ..Default::default()
        });
    }

    if !entity.is_alive() || inventory.has_loot_table() {
        return false;
    }
    player
        .open_handled_screen(
            &MinecartScreenFactory {
                inventory: inventory.clone(),
                title: entity.custom_name.load().as_ref().clone().unwrap_or(title),
                hopper,
            },
            None,
        )
        .is_some()
}

pub(super) fn velocity(
    entity: &Entity,
    inventory: &MinecartInventory,
    velocity: Vector3<f64>,
) -> Vector3<f64> {
    let has_loot = inventory
        .loot_table
        .try_lock()
        .is_ok_and(|guard| guard.is_some());
    let signal = if has_loot {
        0
    } else if let Ok(items) = inventory.items.try_read() {
        let mut total_fill = 0.0;
        let mut has_items = false;
        for stack in items.iter() {
            if !stack.is_empty() {
                let max_count = stack.get_max_stack_size();
                total_fill += f64::from(stack.item_count) / f64::from(max_count);
                has_items = true;
            }
        }
        if has_items {
            let factor = total_fill / inventory.size as f64;
            (factor * 14.0).floor() as u8 + 1
        } else {
            0
        }
    } else {
        0
    };
    let mut friction = if has_loot {
        0.98
    } else {
        0.98 + f64::from(15 - signal) * 0.001
    };
    if entity
        .touching_water
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        friction *= 0.95;
    }
    velocity.multiply(friction, 0.0, friction)
}

#[cfg(test)]
mod loot_tests;

#[cfg(test)]
mod tests {
    use super::MinecartInventory;
    use sculith_data::item::Item;
    use sculith_data::item_stack::ItemStack;
    use sculith_inventory::Inventory;
    use sculith_nbt::compound::NbtCompound;

    #[test]
    fn deferred_mineshaft_loot_is_preserved_until_unpacked() {
        let inventory = std::sync::Arc::new(MinecartInventory::new(27));
        let mut source = NbtCompound::new();
        source.put_string(
            "LootTable",
            "minecraft:chests/abandoned_mineshaft".to_string(),
        );
        source.put_long("LootTableSeed", 1234);
        inventory.read_nbt(&source);

        let mut deferred = NbtCompound::new();
        inventory.write_nbt(&mut deferred);
        assert_eq!(
            deferred.get_string("LootTable"),
            Some("minecraft:chests/abandoned_mineshaft")
        );
        assert_eq!(deferred.get_long("LootTableSeed"), Some(1234));
        assert!(deferred.get_list("Items").is_none());

        inventory.unpack_loot(&crate::world::loot::LootContextParameters::default());
        assert!(!inventory.is_empty());

        let mut unpacked = NbtCompound::new();
        inventory.write_nbt(&mut unpacked);
        assert!(unpacked.get_string("LootTable").is_none());
        assert!(unpacked.get_list("Items").is_some());
    }

    #[test]
    fn chest_minecart_items_round_trip_through_nbt() {
        let inventory = MinecartInventory::new(27);
        inventory.set_stack(8, ItemStack::new(3, &Item::POWERED_RAIL));

        let mut nbt = NbtCompound::new();
        inventory.write_nbt(&mut nbt);

        let restored = MinecartInventory::new(27);
        restored.read_nbt(&nbt);
        let stack = restored.get_stack(8);
        assert_eq!(stack.get_item().id, Item::POWERED_RAIL.id);
        assert_eq!(stack.item_count, 3);
    }
}

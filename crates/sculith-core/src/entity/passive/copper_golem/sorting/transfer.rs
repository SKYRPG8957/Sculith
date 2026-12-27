use super::{
    Arc, ChestBlockEntity, CopperGolemEntity, Inventory, Ordering, Target, TrappedChestBlockEntity,
    World, available, can_sort, halves,
};
use crate::{
    entity::{EntityBase, mob::MobEntity},
    plugin::api::events::inventory::InventoryMoveItemEvent,
};
use sculith_data::{data_component_impl::EquipmentSlot, item_stack::ItemStack};
use sculith_util::math::position::BlockPos;
use sculith_world::chunk::io::Dirtiable;
use std::sync::{RwLock, RwLockWriteGuard};

const LIMIT: u8 = 16;
const HALF: usize = ChestBlockEntity::INVENTORY_SIZE;
type Contents = [ItemStack; HALF];

pub(super) fn position(inv: &Arc<dyn Inventory>) -> Option<BlockPos> {
    inv.as_any()
        .downcast_ref::<ChestBlockEntity>()
        .map(|chest| chest.position)
        .or_else(|| {
            inv.as_any()
                .downcast_ref::<TrappedChestBlockEntity>()
                .map(|chest| chest.position)
        })
}

pub(super) fn unlocked(inv: &Arc<dyn Inventory>) -> bool {
    inv.as_any().downcast_ref::<ChestBlockEntity>().map_or_else(
        || {
            inv.as_any()
                .downcast_ref::<TrappedChestBlockEntity>()
                .is_some_and(|chest| chest.metadata.get_lock().is_none())
        },
        |chest| chest.metadata.get_lock().is_none(),
    )
}

fn contents(inv: &Arc<dyn Inventory>) -> Option<&RwLock<Contents>> {
    let (busy, table, slots) = if let Some(chest) = inv.as_any().downcast_ref::<ChestBlockEntity>()
    {
        (&chest.opening_loot, &chest.loot_table, &chest.items)
    } else {
        let chest = inv.as_any().downcast_ref::<TrappedChestBlockEntity>()?;
        (&chest.opening_loot, &chest.loot_table, &chest.items)
    };
    (!busy.load(Ordering::Acquire) && table.try_lock().ok()?.is_none()).then_some(slots)
}

struct Edit {
    slot: usize,
    before: ItemStack,
    after: ItemStack,
}

pub(super) struct Move {
    before: ItemStack,
    after: ItemStack,
    edits: Vec<Edit>,
}

fn unchanged(a: &ItemStack, b: &ItemStack) -> bool {
    a.are_equal(b) && (a.is_empty() || a.uid == b.uid)
}

impl Move {
    fn authorize(
        &self,
        golem: &CopperGolemEntity,
        world: &World,
        inventory: &Arc<dyn Inventory>,
    ) -> bool {
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let take = self.before.is_empty();
        let cargo = if take { &self.after } else { &self.before };
        if !server.content.item(cargo.item) {
            return false;
        }
        let at = golem.get_entity().block_pos.load();
        // A deposit can straddle the two halves. A plugin may veto either
        // physical chest, before any slots or the real hand have changed.
        for (index, part) in halves(inventory).enumerate() {
            let moved: u32 = self
                .edits
                .iter()
                .filter(|edit| edit.slot / HALF == index)
                .map(|edit| u32::from(edit.before.item_count.abs_diff(edit.after.item_count)))
                .sum();
            if moved == 0 {
                continue;
            }
            let Some(pos) = position(part) else {
                return false;
            };
            let (source, target) = if take { (pos, at) } else { (at, pos) };
            if let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
                InventoryMoveItemEvent::new(
                    source,
                    target,
                    cargo.item.registry_key.to_owned(),
                    moved,
                )
            }) && (event.cancelled
                || event.source_pos != source
                || event.target_pos != target
                || event.item_amount != moved
                || event.item_id != cargo.item.registry_key)
            {
                return false;
            }
        }
        true
    }

    fn still_matches(&self, slots: &[RwLockWriteGuard<'_, Contents>]) -> bool {
        if !self
            .edits
            .iter()
            .all(|edit| unchanged(&edit.before, &slots[edit.slot / HALF][edit.slot % HALF]))
        {
            return false;
        }
        if self.before.is_empty() {
            return true;
        }
        let mut empty = true;
        for stack in slots
            .iter()
            .flat_map(|part| part.iter())
            .filter(|stack| !stack.is_empty())
        {
            if stack.item == self.before.item {
                return true;
            }
            empty = false;
        }
        empty
    }
}

impl Target {
    pub(super) fn plan(&self, golem: &CopperGolemEntity) -> Option<Move> {
        let held = golem.mob_entity.living_entity.held_item_from_equipment();
        if held.is_empty() != self.take {
            return None;
        }
        let mut edits = Vec::new();
        let mut hand = held.clone();
        let mut empty = true;
        let mut same_item = false;
        for slot in 0..self.inventory.size() {
            let before = self.inventory.get_stack(slot);
            if self.take {
                if before.is_empty() {
                    continue;
                }
                let mut after = before.clone();
                hand = after.split(LIMIT);
                if after.is_empty() {
                    after = ItemStack::EMPTY.clone();
                }
                edits.push(Edit {
                    slot,
                    before,
                    after,
                });
                break;
            }
            if !before.is_empty() {
                empty = false;
                same_item |= before.item == held.item;
            }
            // Eligibility compares the item type. Merging additionally
            // requires all components to match, even in a named stack.
            if hand.is_empty() {
                continue;
            }
            let after = if before.is_empty() {
                let count = hand.item_count.min(hand.get_max_stack_size());
                if count == 0 {
                    continue;
                }
                hand.split(count)
            } else if before.are_items_and_components_equal(&hand) {
                let count = before
                    .get_max_stack_size()
                    .saturating_sub(before.item_count)
                    .min(hand.item_count);
                if count == 0 {
                    continue;
                }
                let mut next = before.clone();
                next.increment(count);
                hand.decrement(count);
                next
            } else {
                continue;
            };
            edits.push(Edit {
                slot,
                before,
                after,
            });
        }
        if edits.is_empty() || !(self.take || empty || same_item) {
            return None;
        }
        if hand.is_empty() {
            hand = ItemStack::EMPTY.clone();
        }
        Some(Move {
            before: held,
            after: hand,
            edits,
        })
    }

    pub(super) fn transfer(&self, golem: &CopperGolemEntity, world: &Arc<World>) -> bool {
        let Some(plan) = self.plan(golem) else {
            return false;
        };
        if !plan.authorize(golem, world, &self.inventory) {
            return false;
        }
        let Some(next) = self.commit(golem, world, plan) else {
            return false;
        };
        let complete = self.take || next.is_empty();
        golem
            .mob_entity
            .living_entity
            .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, next)]);
        complete
    }

    fn commit(
        &self,
        golem: &CopperGolemEntity,
        world: &Arc<World>,
        plan: Move,
    ) -> Option<ItemStack> {
        let server = world.server.upgrade()?;
        let _save = server.try_entity_save_guard()?;
        let _snapshot = world.try_entity_snapshot()?;
        let _moves = world.hopper_moves.try_lock().ok()?;
        let entity = golem.get_entity();
        let _motion = entity.hold_actor_motion();
        if !can_sort(golem)
            || !Arc::ptr_eq(world, &entity.world.load_full())
            || !world
                .get_entity_by_uuid(entity.entity_uuid)
                .is_some_and(|mob| std::ptr::eq(mob.get_entity(), entity))
            || !self.current(world, false)
            || !self.close_enough(golem, world)
            || !available(&self.inventory, 1)
        {
            return None;
        }
        let living = &golem.mob_entity.living_entity;
        {
            // Match death-drop lock order. No callbacks or world lookups
            // while the equipment and the ordered pair of slot arrays are held.
            let mut chances = living.equipment_drop_chances.try_lock().ok()?;
            let mut equipment = living.entity_equipment.try_lock().ok()?;
            let mut slots = halves(&self.inventory)
                .map(|part| contents(part)?.try_write().ok())
                .collect::<Option<Vec<_>>>()?;
            if !living.is_alive()
                || entity.is_removed()
                || !unchanged(&plan.before, &equipment.get(&EquipmentSlot::MAIN_HAND))
                || !plan.still_matches(&slots)
            {
                return None;
            }
            for edit in plan.edits {
                slots[edit.slot / HALF][edit.slot % HALF] = edit.after;
            }
            equipment.put(&EquipmentSlot::MAIN_HAND, plan.after.clone());
            if !plan.after.is_empty() {
                chances.insert(EquipmentSlot::MAIN_HAND, MobEntity::GUARANTEED_DROP_CHANCE);
                golem.mob_entity.set_persistence_required();
            }
        }
        self.inventory.mark_dirty();
        for part in halves(&self.inventory) {
            if let Some(pos) = position(part)
                && let Some(chunk) = world.level.loaded_chunks.get(&pos.chunk_position())
            {
                chunk.value().mark_dirty(true);
            }
        }
        Some(plan.after)
    }
}

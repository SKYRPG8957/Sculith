//! Coalesce compatible blast loot before creating actors. The first block
//! contributing to a stack supplies its position. Never merge across blasts.
use rustc_hash::FxHashMap;
use sculith_data::{Block, item_stack::ItemStack};
use sculith_util::math::position::BlockPos;
use std::sync::Arc;

use crate::{
    block::{collect_block_drops, drop_loot, roll_block_drops},
    plugin::{
        api::events::entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
        block::block_drop_item::BlockDropItemEvent,
    },
    world::{World, loot::LootContextParameters},
};

const MERGE_LIMIT: u8 = 16;

#[derive(Default)]
struct Stacks {
    items: Vec<(BlockPos, ItemStack)>,
    // Remember a single partial stack per item ID. Incompatible components
    // always get their own actor without a linear search through named items.
    partial: FxHashMap<u16, usize>,
}

impl Stacks {
    fn add(&mut self, pos: BlockPos, mut next: ItemStack) {
        if next.is_empty() {
            return;
        }
        let id = next.item.id;
        let limit = next.get_max_stack_size().min(MERGE_LIMIT);
        if limit > 1 {
            if let Some(&slot) = self.partial.get(&id) {
                let existing = &mut self.items[slot].1;
                if existing.are_items_and_components_equal(&next) {
                    let count = (limit.saturating_sub(existing.item_count)).min(next.item_count);
                    existing.increment(count);
                    next.decrement(count);
                    if existing.item_count == limit {
                        self.partial.remove(&id);
                    }
                    if next.is_empty() {
                        return;
                    }
                }
            }
            if next.item_count < limit {
                self.partial.insert(id, self.items.len());
            }
        }
        self.items.push((pos, next));
    }
}

pub(super) struct Drops(Option<Stacks>);

impl Drops {
    pub(super) fn new(world: &World) -> Self {
        // Plugins that observe individual drops must see the original count,
        // coordinates and cancellation order, including in-process plugins.
        let direct = world.server.upgrade().is_some_and(|server| {
            let plugins = &server.plugin_manager;
            plugins.try_without_native_code().is_none()
                || plugins.has_handlers::<BlockDropItemEvent>()
                || plugins.has_handlers::<ItemSpawnEvent>()
                || plugins.has_handlers::<EntitySpawnEvent>()
                || World::observes_item_delivery(&server)
        });
        Self((!direct).then(Stacks::default))
    }

    pub(super) fn collect(
        &mut self,
        world: &Arc<World>,
        block: &Block,
        pos: &BlockPos,
        params: &LootContextParameters,
    ) {
        let Some(stacks) = &mut self.0 else {
            drop_loot(world, block, pos, false, params);
            return;
        };
        let items = roll_block_drops(world, block, params);
        for stack in collect_block_drops(world, block, pos, items, || world.get_block_entity(pos)) {
            stacks.add(*pos, stack);
        }
    }

    pub(super) fn publish(self, world: &Arc<World>) {
        if let Some(stacks) = self.0 {
            let items = stacks
                .items
                .into_iter()
                .filter_map(|(pos, stack)| world.prepare_block_drop(&pos, stack))
                .filter(|item| world.approve_spawn(item.as_ref()))
                .collect();
            world.publish_items(items);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::item::Item;

    #[test]
    fn blast_loot_keeps_count_components_and_first_position() {
        let mut drops = Stacks::default();
        for x in 0..35 {
            drops.add(BlockPos::new(x, 64, 0), ItemStack::new(1, &Item::STONE));
        }
        let mut named = ItemStack::new(1, &Item::STONE);
        named.set_custom_name("Signpost".into());
        drops.add(BlockPos::new(35, 64, 0), named);
        for x in 36..38 {
            drops.add(
                BlockPos::new(x, 64, 0),
                ItemStack::new(1, &Item::TOTEM_OF_UNDYING),
            );
        }
        let counts: Vec<_> = drops
            .items
            .iter()
            .map(|(pos, s)| (pos.0.x, s.item_count, s.has_custom_name()))
            .collect();
        assert_eq!(
            counts,
            [
                (0, 16, false),
                (16, 16, false),
                (32, 3, false),
                (35, 1, true),
                (36, 1, false),
                (37, 1, false)
            ]
        );
    }
}

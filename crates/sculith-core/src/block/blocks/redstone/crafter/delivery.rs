use super::{
    Arc, Block, BlockDirection, BlockPos, BlockStateId, CrafterBlock, CrafterBlockEntity,
    CrafterLikeProperties, HopperBlockEntity, Inventory, ItemStack, Orientation, World, WorldEvent,
    orientation_to_front, to_data3d,
};
use crate::block::blocks::chests::paired_chest_for_inventory;
use sculith_inventory::double::DoubleInventory;

/// Stage all outputs together. A returned bucket may need space that was
/// still empty before the recipe result (or the previous bucket) was placed.
struct Destination {
    live: Arc<dyn Inventory>,
    before: Vec<ItemStack>,
    after: Vec<ItemStack>,
    disabled: Option<[bool; CrafterBlockEntity::INVENTORY_SIZE]>,
}

impl Destination {
    fn new(live: Arc<dyn Inventory>) -> Self {
        let disabled = live
            .as_any()
            .downcast_ref::<CrafterBlockEntity>()
            .map(CrafterBlockEntity::slot_mask);
        let before: Vec<_> = (0..live.size()).map(|slot| live.get_stack(slot)).collect();
        let after = before.clone();
        Self {
            live,
            before,
            after,
            disabled,
        }
    }

    fn insert(&mut self, stack: &mut ItemStack, side: BlockDirection) {
        let limit = self.live.get_max_count_per_stack();
        let single =
            self.disabled.is_some() || stack.item_count > limit.min(stack.get_max_stack_size());
        while !stack.is_empty() {
            let amount = if single { 1 } else { stack.item_count };
            let mut part = stack.split(amount);
            if self.live.is_sided() {
                for &slot in self.live.get_slots_for_face(side) {
                    if part.is_empty() {
                        break;
                    }
                    self.try_slot(slot, &mut part, side, limit);
                }
            } else {
                for slot in 0..self.after.len() {
                    if part.is_empty() {
                        break;
                    }
                    self.try_slot(slot, &mut part, side, limit);
                }
            }
            if !part.is_empty() {
                stack.increment(part.item_count);
                break;
            }
        }
    }

    fn try_slot(&mut self, slot: usize, stack: &mut ItemStack, side: BlockDirection, limit: u8) {
        let allowed = if let Some(mask) = &self.disabled {
            CrafterBlockEntity::accepts_slot(&self.after, mask, slot)
        } else {
            HopperBlockEntity::can_place_item_in_container(
                self.live.as_ref(),
                stack,
                slot,
                Some(side),
            )
        };
        if allowed && let Some(current) = self.after.get_mut(slot) {
            HopperBlockEntity::merge_slot(current, stack, limit);
        }
    }

    fn unchanged(&self) -> bool {
        self.live.size() == self.before.len()
            && self.disabled
                == self
                    .live
                    .as_any()
                    .downcast_ref::<CrafterBlockEntity>()
                    .map(CrafterBlockEntity::slot_mask)
            && self.before.iter().enumerate().all(|(slot, stack)| {
                let live = self.live.get_stack(slot);
                stack.uid == live.uid && stack.are_equal(&live)
            })
    }

    fn publish(self) {
        let was_empty = self.before.iter().all(ItemStack::is_empty);
        let mut changed = false;
        for (slot, (old, new)) in self.before.iter().zip(self.after).enumerate() {
            if !old.are_equal(&new) {
                self.live.set_stack(slot, new);
                changed = true;
            }
        }
        if changed {
            HopperBlockEntity::finish_insertion(None, self.live.as_ref(), was_empty);
        }
    }
}

struct Delivery {
    position: BlockPos,
    state: BlockStateId,
    direction: BlockDirection,
    destination: Option<Destination>,
}

impl Delivery {
    fn commit(
        self,
        world: &Arc<World>,
        source: &CrafterBlockEntity,
        expected: &[ItemStack],
    ) -> bool {
        let (front, state) = world.get_block_and_state_id(&self.position);
        if state != self.state {
            return false;
        }
        let owner = world.get_block_entity(&self.position);
        if let Some(target) = &self.destination
            && front != &Block::COMPOSTER
        {
            let live = if let Some(owner) = &owner {
                if let Some(double) = target.live.as_any().downcast_ref::<DoubleInventory>() {
                    paired_chest_for_inventory(world, &self.position, owner, double).is_some()
                } else {
                    owner
                        .clone()
                        .get_inventory()
                        .is_some_and(|actual| Arc::ptr_eq(&actual, &target.live))
                }
            } else {
                HopperBlockEntity::still_has_container(world, &self.position, &target.live)
            };
            if !live {
                return false;
            }
        }

        // Serialize with adjacent hopper transfers, never across plugin events.
        let moves = world
            .hopper_moves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (block, source_state) = world.get_block_and_state_id(&source.position);
        if block != &Block::CRAFTER
            || orientation_to_front(CrafterLikeProperties::from_state_id(source_state).orientation)
                != self.direction
            || !source.is_live(world)
            || self
                .destination
                .as_ref()
                .is_some_and(|target| !target.unchanged())
        {
            return false;
        }
        let checkpoint = if let Some(target) = &self.destination
            && owner.is_some()
            && front != &Block::COMPOSTER
            && let Some(server) = world.server.upgrade()
        {
            let Some(live) = world.get_block_entity(&source.position) else {
                return false;
            };
            let Ok(checkpoint) =
                server.prepare_hopper_storage_transfer(world, live, &self.position, &target.live)
            else {
                return false;
            };
            checkpoint
        } else {
            None
        };
        if !source.consume_recipe(expected) {
            return false;
        }
        // These inventories can notify other blocks synchronously in set_stack
        // or mark_dirty. They must not re-enter the hopper lock.
        if front == &Block::COMPOSTER
            || front == &Block::JUKEBOX
            || front == &Block::CHISELED_BOOKSHELF
        {
            drop(moves);
        }
        if let Some(target) = self.destination {
            target.publish();
        }
        if let Some(checkpoint) = checkpoint {
            checkpoint.record();
        }
        true
    }
}

pub(super) fn deliver(
    world: &Arc<World>,
    source: &CrafterBlockEntity,
    expected: &[ItemStack],
    orientation: Orientation,
    outputs: Vec<ItemStack>,
) -> bool {
    let direction = orientation_to_front(orientation);
    let position = source.position.offset(direction.to_offset());
    let state = world.get_block_state_id(&position);
    let mut destination =
        HopperBlockEntity::get_container_at(world, &position).map(Destination::new);
    let mut drops = Vec::new();
    for mut stack in outputs {
        if let Some(target) = &mut destination {
            target.insert(&mut stack, direction.opposite());
        }
        if !stack.is_empty() {
            drops.push(CrafterBlock::make_drop(
                world,
                &source.position,
                stack,
                direction,
            ));
        }
    }
    let count = drops.len();
    let delivery = Delivery {
        position,
        state,
        direction,
        destination,
    };
    if !world.spawn_item_batch(drops, || delivery.commit(world, source, expected)) {
        return false;
    }
    for _ in 0..count {
        world.sync_world_event(WorldEvent::SoundCrafterCraft, source.position, 0);
        world.sync_world_event(
            WorldEvent::ParticlesShootWhiteSmoke,
            source.position,
            to_data3d(direction),
        );
    }
    true
}

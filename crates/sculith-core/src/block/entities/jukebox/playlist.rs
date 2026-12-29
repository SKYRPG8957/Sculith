//! A playlist borrows one real disc from the chest directly above. The
//! previous disc goes into the incoming disc's slot, even in a full chest.
use super::{
    Arc, BlockEntity, ItemStack, JukeboxBlock, JukeboxBlockEntity, JukeboxPlayableImpl,
    JukeboxSong, Ordering, World,
};
use crate::{
    block::entities::{chest::ChestBlockEntity, trapped_chest::TrappedChestBlockEntity},
    plugin::api::events::inventory::InventoryMoveItemEvent,
};
use sculith_data::{
    BlockId, BlockStateId, block_properties::JukeboxLikeProperties, world::WorldEvent,
};
use sculith_util::math::position::BlockPos;
use sculith_world::{chunk::io::Dirtiable, world::BlockFlags};
use std::sync::RwLock;

type Slots = [ItemStack; ChestBlockEntity::INVENTORY_SIZE];

fn slots(chest: &dyn BlockEntity) -> Option<&RwLock<Slots>> {
    let (busy, table, items) =
        if let Some(actor) = chest.as_any().downcast_ref::<ChestBlockEntity>() {
            (&actor.opening_loot, &actor.loot_table, &actor.items)
        } else {
            let actor = chest.as_any().downcast_ref::<TrappedChestBlockEntity>()?;
            (&actor.opening_loot, &actor.loot_table, &actor.items)
        };
    // Never unpack deferred loot or race its first-open payout from a tick.
    (!busy.load(Ordering::Acquire) && table.try_lock().ok()?.is_none()).then_some(items)
}

fn song(stack: &ItemStack) -> Option<JukeboxSong> {
    if stack.item_count != 1 || stack.is_empty() {
        return None;
    }
    let key = stack.get_data_component::<JukeboxPlayableImpl>()?.song;
    JukeboxSong::from_name(key.strip_prefix("minecraft:").unwrap_or(key))
}

fn next_slot(items: &Slots, cursor: Option<i32>) -> Option<usize> {
    // Java clamps a saved position to [-1, size] before incrementing.
    let first = (cursor.unwrap_or(-1).clamp(-1, items.len() as i32) + 1) as usize;
    (0..items.len())
        .map(|offset| (first + offset) % items.len())
        .find(|&index| song(&items[index]).is_some())
}

fn unchanged(live: &ItemStack, snapshot: &ItemStack) -> bool {
    live.are_equal(snapshot) && (live.is_empty() || live.uid == snapshot.uid)
}

struct Advance {
    state: BlockStateId,
    chest: Arc<dyn BlockEntity>,
    previous: ItemStack,
    cursor: Option<i32>,
    next: Option<(usize, ItemStack)>,
}

impl Advance {
    fn plan(world: &World, jukebox: &JukeboxBlockEntity) -> Option<Self> {
        let pos = &jukebox.position;
        let state = world.get_block_state_id_if_loaded(pos)?;
        if state.to_block_id() != BlockId::JUKEBOX {
            return None;
        }
        let props = JukeboxLikeProperties::from_state_id(state);
        if !props.playlist_mode && !props.has_record {
            return None;
        }
        let chest = JukeboxBlock::playlist_container(world, pos)?;
        if chest.get_lock().is_some() {
            return None;
        }
        let slot = jukebox.record_stack.try_lock().ok()?;
        if slot.item.is_empty() == props.has_record
            || (props.has_record && song(&slot.item).is_none())
        {
            return None;
        }
        let next = {
            let items = slots(chest.as_ref())?.try_read().ok()?;
            next_slot(&items, slot.cursor).map(|index| (index, items[index].clone()))
        };
        if next.is_none() && slot.item.is_empty() && slot.cursor.is_none() {
            return None;
        }
        Some(Self {
            state,
            chest,
            previous: slot.item.clone(),
            cursor: slot.cursor,
            next,
        })
    }

    fn authorized(&self, world: &World, pos: BlockPos) -> bool {
        let (Some((_, incoming)), Some(server)) = (&self.next, world.server.upgrade()) else {
            return true;
        };
        // No locks across plugins. Both directions must agree to the exact
        // move, including the return leg when a record was already present.
        let allow = |source, target, stack: &ItemStack| {
            server.content.item(stack.item)
                && server
                    .plugin_manager
                    .fire_blocking_lazy(&server, || {
                        InventoryMoveItemEvent::new(
                            source,
                            target,
                            stack.item.registry_key.to_owned(),
                            1,
                        )
                    })
                    .is_none_or(|event| {
                        !event.cancelled
                            && event.source_pos == source
                            && event.target_pos == target
                            && event.item_amount == 1
                            && event.item_id == stack.item.registry_key
                    })
        };
        allow(pos.up(), pos, incoming)
            && (self.previous.is_empty() || allow(pos, pos.up(), &self.previous))
    }

    fn current(&self, items: &Slots) -> bool {
        let selected = next_slot(items, self.cursor);
        self.next.as_ref().map_or_else(
            || selected.is_none(),
            |(index, item)| selected == Some(*index) && unchanged(&items[*index], item),
        )
    }

    // Called inside the conditional block write. Both actors are in the same
    // chunk. Only take nonblocking locks here and run no world callbacks.
    fn apply(
        &self,
        world: &World,
        jukebox: &JukeboxBlockEntity,
        exchange: bool,
        selected: Option<JukeboxSong>,
    ) -> Option<()> {
        let pos = &jukebox.position;
        let actors = world
            .block_entities
            .try_get(&pos.chunk_position())
            .present()?;
        if !std::ptr::eq(
            actors
                .get(pos)?
                .as_any()
                .downcast_ref::<JukeboxBlockEntity>()?,
            jukebox,
        ) || !Arc::ptr_eq(actors.get(&pos.up())?, &self.chest)
        {
            return None;
        }
        let mut slot = jukebox.record_stack.try_lock().ok()?;
        let mut items = slots(self.chest.as_ref())?.try_write().ok()?;
        if jukebox.song_length_ticks.load(Ordering::Relaxed) != 0
            || slot.cursor != self.cursor
            || !unchanged(&slot.item, &self.previous)
            || !self.current(&items)
        {
            return None;
        }
        if exchange && let Some((index, _)) = &self.next {
            std::mem::swap(&mut slot.item, &mut items[*index]);
        }
        // Even a veto advances the cursor, but only a committed exchange moves
        // a stack. With no candidate, Java clears the cursor and keeps the disc.
        slot.cursor = self.next.as_ref().map(|(index, _)| *index as i32);
        if let Some(song) = selected {
            jukebox
                .start_playing(song.length_in_ticks() + JukeboxBlockEntity::SONG_END_PADDING_TICKS);
        } else {
            jukebox.mark_dirty();
        }
        Some(())
    }

    fn commit(&self, world: &Arc<World>, jukebox: &JukeboxBlockEntity) -> Option<JukeboxSong> {
        let pos = &jukebox.position;
        let exchange = self.next.is_some() && self.authorized(world, *pos);
        let selected = if exchange {
            song(&self.next.as_ref()?.1)
        } else {
            song(&self.previous)
        };
        let replacement = JukeboxBlock::with_record(self.state, selected.is_some());
        let moves = world.hopper_moves.try_lock().ok()?;
        let owner = world.get_block_entity(pos)?;
        if !std::ptr::eq(
            owner.as_any().downcast_ref::<JukeboxBlockEntity>()?,
            jukebox,
        ) || !Arc::ptr_eq(&JukeboxBlock::playlist_container(world, pos)?, &self.chest)
            || self.chest.get_lock().is_some()
        {
            return None;
        }
        let inventory = self.chest.clone().get_inventory()?;
        let checkpoint = if exchange && let Some(server) = world.server.upgrade() {
            server
                .prepare_hopper_storage_transfer(world, owner, &pos.up(), &inventory)
                .ok()?
        } else {
            None
        };
        world.write_block_state_if(pos, replacement, |chunk, live| {
            if live != self.state || self.apply(world, jukebox, exchange, selected).is_none() {
                return false;
            }
            chunk.mark_dirty(true);
            true
        })?;
        if exchange {
            inventory.mark_dirty();
            if let Some(checkpoint) = checkpoint {
                checkpoint.record();
            }
        }
        drop(moves);
        if replacement != self.state {
            world.on_block_state_set(pos, self.state, replacement, BlockFlags::NOTIFY_LISTENERS);
        }
        selected
    }
}

impl JukeboxBlockEntity {
    pub(super) fn advance_playlist(&self, world: &Arc<World>) -> bool {
        let Some(song) = Advance::plan(world, self).and_then(|plan| plan.commit(world, self))
        else {
            return false;
        };
        world.sync_world_event(
            WorldEvent::SoundPlayJukeboxSong,
            self.position,
            song.get_id() as i32,
        );
        true
    }
}

#[cfg(test)]
mod tests;

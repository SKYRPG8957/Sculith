//! Deferred loot for individual dispensers and single or paired chests.
use super::chests::{chest_actor_matches, is_chest, is_chest_blocked};
use crate::{
    block::entities::{
        BlockEntity, chest::ChestBlockEntity, dispenser::DispenserBlockEntity,
        trapped_chest::TrappedChestBlockEntity,
    },
    entity::player::advancement::trigger::AdvancementTrigger,
    entity::{EntityBase, player::Player},
    plugin::api::events::world::LootGenerateEvent,
    world::World,
    world::loot::{ContainerLoot, LootContextParameters},
};
use sculith_data::{Block, BlockStateId, attributes::Attributes, item_stack::ItemStack};
use sculith_inventory::Inventory;
use sculith_util::GameMode;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};

// Keep the deferred key visible to saves and to the plugin inspecting this
// container. A nested open (including one through the other half) cannot reroll it.
struct Opening<'a> {
    actor: &'a Arc<dyn BlockEntity>,
    state: BlockStateId,
    busy: &'a AtomicBool,
    pending: &'a Mutex<Option<String>>,
    original: Option<String>,
    seed: i64,
    slots: &'a RwLock<[ItemStack]>,
    inventory: Arc<dyn Inventory>,
}

impl<'a> Opening<'a> {
    fn reserve(world: &World, actor: &'a Arc<dyn BlockEntity>) -> Option<Self> {
        let state = world.get_block_state_id_if_loaded(&actor.get_position())?;
        let inventory = actor.clone().get_inventory()?;
        let block = state.to_block();
        let (busy, pending, seed, slots) = if block.id == Block::DISPENSER.id {
            let trap = actor.as_any().downcast_ref::<DispenserBlockEntity>()?;
            (
                &trap.opening_loot,
                &trap.loot_table,
                trap.loot_table_seed.load(Ordering::Relaxed),
                &trap.items as &RwLock<[ItemStack]>,
            )
        } else if !is_chest(block) || !chest_actor_matches(block, actor.as_ref()) {
            return None;
        } else if let Some(chest) = actor.as_any().downcast_ref::<ChestBlockEntity>() {
            (
                &chest.opening_loot,
                &chest.loot_table,
                chest.loot_table_seed,
                &chest.items as &RwLock<[ItemStack]>,
            )
        } else {
            let chest = actor.as_any().downcast_ref::<TrappedChestBlockEntity>()?;
            (
                &chest.opening_loot,
                &chest.loot_table,
                chest.loot_table_seed,
                &chest.items as &RwLock<[ItemStack]>,
            )
        };
        busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        let original = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Some(Self {
            actor,
            state,
            busy,
            pending,
            original,
            seed,
            slots,
            inventory,
        })
    }

    fn current(&self, world: &World, ignore_obstruction: bool) -> bool {
        let pos = self.actor.get_position();
        world.get_block_state_id_if_loaded(&pos) == Some(self.state)
            && world
                .get_block_entity(&pos)
                .is_some_and(|live| Arc::ptr_eq(&live, self.actor))
            && (ignore_obstruction || !is_chest_blocked(world, &pos))
    }

    fn fill(&self, loot: &mut ContainerLoot) {
        let mut slots = self
            .slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let available = slots
            .iter()
            .enumerate()
            .filter_map(|(index, stack)| stack.is_empty().then_some(index))
            .collect();
        loot.distribute(available, |slot, item| slots[slot] = item);
        self.inventory.mark_dirty();
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

pub fn unpack_dispenser(
    world: &World,
    actor: &Arc<dyn BlockEntity>,
    player: Option<&Arc<Player>>,
) -> Option<()> {
    unpack(world, actor, None, player, true)
}

pub(super) fn unpack(
    world: &World,
    first: &Arc<dyn BlockEntity>,
    second: Option<&Arc<dyn BlockEntity>>,
    player: Option<&Arc<Player>>,
    ignore_obstruction: bool,
) -> Option<()> {
    if !first.has_loot_table() && !second.is_some_and(|actor| actor.has_loot_table()) {
        return Some(());
    }
    let halves = std::iter::once(first)
        .chain(second)
        .map(|actor| Opening::reserve(world, actor))
        .collect::<Option<Vec<_>>>()?;
    let current = || {
        player.is_none_or(|p| {
            p.gamemode.load() != GameMode::Spectator && std::ptr::eq(world, p.world().as_ref())
        }) && halves
            .iter()
            .all(|half| half.current(world, ignore_obstruction))
    };
    let server = world.server.upgrade();
    let mut payouts = Vec::with_capacity(halves.len());
    for half in &halves {
        let Some(original) = &half.original else {
            payouts.push(None);
            continue;
        };
        if !current() {
            return None;
        }
        let key = if let Some(server) = &server
            && let Some(event) = server
                .plugin_manager
                .fire_blocking_lazy(server, || LootGenerateEvent::new(original.clone()))
        {
            if event.cancelled || !current() {
                return None;
            }
            event.loot_table
        } else {
            original.clone()
        };
        // Resolve after the hook so a plugin can supply or redirect a table.
        let table = world.get_loot_table(&key)?;
        let params = LootContextParameters {
            world: Some(world),
            position: Some(half.actor.get_position().to_f64()),
            this_entity: player.map(|p| p.as_ref() as &dyn EntityBase),
            luck: player.map_or(0.0, |p| {
                p.living_entity.get_attribute_value(&Attributes::LUCK) as f32
            }),
            ..Default::default()
        };
        payouts.push(Some((
            key,
            table.generate_container_loot(half.seed, &params),
        )));
    }
    if !current() {
        return None;
    }

    // The transaction is at most two chests. No world or plugin calls are
    // made while holding either key, and a veto leaves both halves deferred.
    {
        let mut keys: Vec<_> = halves
            .iter()
            .map(|half| {
                half.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect();
        if halves
            .iter()
            .zip(&keys)
            .any(|(half, key)| half.original != **key)
        {
            return None;
        }
        for ((half, key), payout) in halves.iter().zip(&mut keys).zip(&mut payouts) {
            if let Some((_, loot)) = payout {
                half.fill(loot);
                **key = None;
            }
        }
    }
    if let Some(player) = player {
        for (loot_table_id, _) in payouts.into_iter().flatten() {
            player.trigger_advancement(AdvancementTrigger::PlayerGeneratesContainerLoot {
                loot_table_id,
            });
        }
    }
    current().then_some(())
}

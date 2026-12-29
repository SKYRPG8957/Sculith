//! Deferred loot for individual dispensers, decorated pots and single or paired chests.
use super::chests::{chest_actor_matches, is_chest, is_chest_blocked};
use crate::{
    block::entities::{
        BlockEntity, chest::ChestBlockEntity, decorated_pot::DecoratedPotBlockEntity,
        dispenser::DispenserBlockEntity, trapped_chest::TrappedChestBlockEntity,
    },
    entity::player::advancement::trigger::AdvancementTrigger,
    entity::{EntityBase, player::Player},
    plugin::api::events::world::LootGenerateEvent,
    world::World,
    world::loot::{ContainerLoot, LootContextParameters},
};
use sculith_data::{Block, BlockStateId, attributes::Attributes, item_stack::ItemStack};
use sculith_inventory::Inventory;
use sculith_util::{GameMode, math::position::BlockPos};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};

// Keep the deferred key visible to saves and to the plugin inspecting this
// container. A nested open (including one through the other half) cannot reroll it.
struct Opening<'a> {
    actor: &'a Arc<dyn BlockEntity>,
    state: BlockStateId,
    _reservation: Reservation<'a>,
    pending: &'a Mutex<Option<String>>,
    original: Option<String>,
    seed: i64,
    slots: Option<&'a RwLock<[ItemStack]>>,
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
                Some(&trap.items as &RwLock<[ItemStack]>),
            )
        } else if block.id == Block::DECORATED_POT.id {
            let pot = actor.as_any().downcast_ref::<DecoratedPotBlockEntity>()?;
            (
                &pot.opening_loot,
                &pot.loot_table,
                pot.loot_table_seed.load(Ordering::Relaxed),
                None,
            )
        } else if !is_chest(block) || !chest_actor_matches(block, actor.as_ref()) {
            return None;
        } else if let Some(chest) = actor.as_any().downcast_ref::<ChestBlockEntity>() {
            (
                &chest.opening_loot,
                &chest.loot_table,
                chest.loot_table_seed,
                Some(&chest.items as &RwLock<[ItemStack]>),
            )
        } else {
            let chest = actor.as_any().downcast_ref::<TrappedChestBlockEntity>()?;
            (
                &chest.opening_loot,
                &chest.loot_table,
                chest.loot_table_seed,
                Some(&chest.items as &RwLock<[ItemStack]>),
            )
        };
        let reservation = Reservation::try_acquire(busy)?;
        let original = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        Some(Self {
            actor,
            state,
            _reservation: reservation,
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

    fn roll(
        &self,
        world: &World,
        original: &str,
        player: Option<&Arc<Player>>,
        current: impl Fn() -> bool,
    ) -> Option<(String, ContainerLoot)> {
        let key = if let Some(server) = &world.server.upgrade()
            && let Some(event) = server
                .plugin_manager
                .fire_blocking_lazy(server, || LootGenerateEvent::new(original.to_owned()))
        {
            if event.cancelled || !current() {
                return None;
            }
            event.loot_table
        } else {
            original.to_owned()
        };
        // Resolve after the hook so a plugin can supply or redirect a table.
        let table = world.get_loot_table(&key)?;
        let params = LootContextParameters {
            world: Some(world),
            position: Some(self.actor.get_position().to_f64()),
            this_entity: player.map(|p| p.as_ref() as &dyn EntityBase),
            luck: player.map_or(0.0, |p| {
                p.living_entity.get_attribute_value(&Attributes::LUCK) as f32
            }),
            ..Default::default()
        };
        Some((key, table.generate_container_loot(self.seed, &params)?))
    }

    fn fill(&self, loot: &mut ContainerLoot) {
        let Some(slots) = self.slots else {
            if self.inventory.is_empty() {
                loot.distribute(vec![0], |i, stack| self.inventory.set_stack(i, stack));
            }
            return;
        };
        let mut slots = slots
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

pub struct Reservation<'a>(&'a AtomicBool);

impl<'a> Reservation<'a> {
    pub(crate) fn try_acquire(busy: &'a AtomicBool) -> Option<Self> {
        busy.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Self(busy))
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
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
    let mut payouts = Vec::with_capacity(halves.len());
    for half in &halves {
        let Some(original) = &half.original else {
            payouts.push(None);
            continue;
        };
        if !current() {
            return None;
        }
        payouts.push(Some(half.roll(world, original, player, current)?));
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

// Removing a deferred container may require a cold structure lookup. Prepare
// its contents before changing either block. The detached inventory scatters
// exactly once after the state comparison succeeds.
pub fn pending_removal(
    world: &World,
    position: &BlockPos,
    block: &Block,
    flags: BlockFlags,
) -> Option<Arc<dyn BlockEntity>> {
    if block.default_state.block_entity_type == u16::MAX
        || flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK)
        || !(block.id == Block::DECORATED_POT.id
            || block.id == Block::DISPENSER.id
            || is_chest(block))
    {
        return None;
    }
    world
        .get_block_entity(position)
        .filter(|a| a.has_loot_table())
}

pub struct PendingRemoval<'a> {
    opening: Opening<'a>,
    loot: ContainerLoot,
}

impl<'a> PendingRemoval<'a> {
    pub(crate) fn prepare(
        world: &World,
        actor: &'a Arc<dyn BlockEntity>,
        player: Option<&Arc<Player>>,
    ) -> Option<Self> {
        let opening = Opening::reserve(world, actor)?;
        let key = opening.original.as_ref()?;
        let (_, loot) = opening.roll(world, key, player, || opening.current(world, true))?;
        Some(Self { opening, loot })
    }

    pub(crate) fn current(&self, world: &World) -> bool {
        self.opening.current(world, true)
            && self.opening.original
                == *self
                    .opening
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn scatter(mut self, world: &Arc<World>, position: &BlockPos) {
        let mut maps = self.loot.take_pending_maps();
        self.opening.fill(&mut self.loot);
        self.opening
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        world.scatter_inventory_with_maps(position, &self.opening.inventory, &mut maps);
    }
}

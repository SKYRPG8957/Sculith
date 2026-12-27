//! Gold stays in the piglin's offhand until the entire barter is approved.
//! The receipt identifies the payer for a refund, never a second copy of the item.
use super::{PiglinAi, PiglinEntity};
use crate::{
    entity::{Entity, item::ItemEntity, player::Player},
    plugin::api::events::entity::piglin_barter::PiglinBarterEvent,
    world::World,
};
use sculith_data::{
    data_component_impl::EquipmentSlot, entity::EntityType, item::Item, item_stack::ItemStack,
    statistic::StatisticCategory,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{GameMode, Hand, atomic_cell::AtomicCell};
use std::{
    num::NonZeroI32,
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

#[derive(Clone, Copy)]
struct Receipt {
    coin: NonZeroI32,
    payer: Option<Uuid>,
    creative: bool,
    refund: bool,
}

#[derive(Default)]
pub(super) struct Barter {
    busy: AtomicBool,
    receipt: AtomicCell<Option<Receipt>>,
}

// Equipment, spawn and barter hooks may immediately interact with this mob again.
pub(super) struct Reservation<'a>(&'a AtomicBool);

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Barter {
    pub(super) fn reserve(&self) -> Option<Reservation<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Reservation(&self.busy))
    }

    pub(super) fn clear(&self) {
        self.receipt.store(None);
    }

    pub(super) fn write(&self, nbt: &mut NbtCompound, held: &ItemStack) {
        if let Some(receipt) = self.receipt.load().filter(|receipt| {
            receipt.coin == held.uid && !held.is_empty() && PiglinAi::is_barter_currency(held)
        }) {
            if let Some(id) = receipt.payer {
                nbt.put_uuid("SculithBarterPlayer", id);
            }
            if receipt.creative {
                nbt.put_bool("SculithBarterCreative", true);
            }
            if receipt.refund {
                nbt.put_bool("SculithBarterRefund", true);
            }
        }
    }

    pub(super) fn read(&self, nbt: &NbtCompound, held: &ItemStack) {
        self.receipt.store(
            (!held.is_empty() && PiglinAi::is_barter_currency(held)).then(|| Receipt {
                coin: held.uid,
                payer: nbt.get_uuid("SculithBarterPlayer"),
                creative: nbt.get_bool("SculithBarterCreative").unwrap_or(false),
                refund: nbt.get_bool("SculithBarterRefund").unwrap_or(false),
            }),
        );
    }
}

fn same(a: &ItemStack, b: &ItemStack) -> bool {
    a.uid == b.uid && a.are_equal(b)
}

// Caller holds the piglin equipment slot. Never wait for the player's inventory
// here, and never overwrite a click that refers to a previous stack.
fn charge(player: &Player, hand: Hand, expected: &ItemStack, after: ItemStack) -> bool {
    let inventory = &player.inventory;
    match hand {
        Hand::Right => {
            let Ok(mut main) = inventory.main_inventory.try_write() else {
                return false;
            };
            let slot = &mut main[usize::from(inventory.get_selected_slot())];
            if !same(slot, expected) {
                return false;
            }
            *slot = after;
        }
        Hand::Left => {
            let Ok(mut gear) = inventory.entity_equipment.try_lock() else {
                return false;
            };
            if !same(&gear.get(&EquipmentSlot::OFF_HAND), expected) {
                return false;
            }
            gear.put(&EquipmentSlot::OFF_HAND, after);
        }
    }
    true
}

impl PiglinEntity {
    fn can_barter_in(&self, world: &World) -> bool {
        let living = &self.mob_entity.living_entity;
        self.is_adult()
            && living.is_alive()
            && !living.dead.load(Ordering::Relaxed)
            && std::ptr::eq(living.entity.world.load().as_ref(), world)
    }

    pub(super) fn offer_gold(
        &self,
        player: &Player,
        stack: &mut ItemStack,
        hand: Option<Hand>,
    ) -> bool {
        let Some(_reservation) = self.barter.reserve() else {
            return false;
        };
        let world = player.world();
        let mode = player.gamemode.load();
        if stack.is_empty()
            || mode == GameMode::Spectator
            || !PiglinAi::can_admire(self, stack)
            || !self.can_barter_in(&world)
            || !player.living_entity.is_alive()
            || world.server.upgrade().is_some_and(|s| {
                !s.content.entity(&EntityType::PIGLIN) || !s.content.item(&Item::GOLD_INGOT)
            })
        {
            return false;
        }

        let previous = self.off_hand_item();
        if !previous.is_empty() && PiglinAi::is_barter_currency(&previous) {
            return false;
        }
        let living = &self.mob_entity.living_entity;
        let mut after = stack.clone();
        let coin = after.split_unless_creative(mode, 1);
        let mut displaced = Vec::new();
        if !previous.is_empty() {
            displaced.push(Arc::new(ItemEntity::new(
                Entity::new(world.clone(), living.entity.pos.load(), &EntityType::ITEM),
                previous.clone(),
            )));
        }
        // A displaced item must pass its spawn hook before either hand changes.
        if !world.spawn_item_batch(displaced, || {
            if player.gamemode.load() != mode
                || !Arc::ptr_eq(&player.world(), &world)
                || !player.living_entity.is_alive()
                || !self.can_barter_in(&world)
                || !PiglinAi::can_admire(self, stack)
            {
                return false;
            }
            let mut gear = living
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !same(&gear.get(&EquipmentSlot::OFF_HAND), &previous)
                || hand.is_some_and(|side| !charge(player, side, stack, after.clone()))
            {
                return false;
            }
            gear.put(&EquipmentSlot::OFF_HAND, coin.clone());
            self.barter.receipt.store(Some(Receipt {
                coin: coin.uid,
                payer: Some(player.gameprofile.id),
                creative: mode == GameMode::Creative,
                refund: false,
            }));
            self.admire_gold_item();
            drop(gear);
            self.mob_entity
                .set_guaranteed_drop(&EquipmentSlot::OFF_HAND);
            *self
                .admiring_item
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(coin);
            true
        }) {
            return false;
        }
        *stack = after;
        self.stop_walking();
        living.send_equipment_changes(&[(EquipmentSlot::OFF_HAND, self.off_hand_item())]);
        if hand.is_some() && mode != GameMode::Creative {
            player.increment_stat(StatisticCategory::Used, i32::from(Item::GOLD_INGOT.id), 1);
        }
        true
    }

    fn take_coin(
        &self,
        world: &World,
        expected: &ItemStack,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        if !self.can_barter_in(world) {
            return false;
        }
        let living = &self.mob_entity.living_entity;
        let mut gear = living
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut held = gear.get(&EquipmentSlot::OFF_HAND);
        if !same(&held, expected) || !commit() {
            return false;
        }
        held.decrement(1);
        let next = (!held.is_empty()).then_some(held);
        gear.put(
            &EquipmentSlot::OFF_HAND,
            next.clone().unwrap_or_else(|| ItemStack::EMPTY.clone()),
        );
        self.barter.clear();
        if next.is_some() {
            self.admire_gold_item();
        }
        drop(gear);
        *self
            .admiring_item
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next;
        true
    }

    fn throw_barter(&self, world: &Arc<World>, held: &ItemStack, items: Vec<ItemStack>) -> bool {
        if !self.can_barter_in(world) || !same(&self.off_hand_item(), held) {
            return false;
        }
        let drops = PiglinAi::prepare_barter(self, items);
        if drops.is_empty()
            || !world.spawn_item_batch(drops, || self.take_coin(world, held, || true))
        {
            return false;
        }
        self.mob_entity.living_entity.swing_off_hand();
        true
    }

    fn refund_coin(&self, world: &Arc<World>, held: &ItemStack, receipt: Receipt) -> bool {
        if !self.can_barter_in(world) || !same(&self.off_hand_item(), held) {
            return false;
        }
        if receipt.creative {
            return self.take_coin(world, held, || true);
        }
        self.barter.receipt.store(Some(Receipt {
            refund: true,
            ..receipt
        }));
        let mut coin = held.copy_with_count(1);
        if let Some(player) = receipt.payer.and_then(|id| world.get_player_by_uuid(id))
            && player.living_entity.is_alive()
            && Arc::ptr_eq(&player.world(), world)
            && let Some(plan) = player.inventory.plan_pickup(&coin)
            && self.take_coin(world, held, || {
                player.inventory.commit_pickup(plan, &mut coin, || true)
            })
        {
            player.sync_inventory_to_client();
            return true;
        }
        // No slot, offline or a ground pickup. If a plugin blocks even the
        // returned coin, keep it equipped and retry only the refund.
        if self.throw_barter(world, held, vec![coin]) {
            return true;
        }
        if same(&self.off_hand_item(), held) {
            self.admire_gold_item();
        }
        false
    }

    pub(super) fn settle_barter(&self, held: &ItemStack) {
        let living = &self.mob_entity.living_entity;
        let world = living.entity.world.load_full();
        if !self.can_barter_in(&world) || held.is_empty() {
            return;
        }
        let receipt = self
            .barter
            .receipt
            .load()
            .filter(|r| r.coin == held.uid)
            .unwrap_or(Receipt {
                coin: held.uid,
                payer: None,
                creative: false,
                refund: false,
            });
        let paid = if receipt.refund {
            false
        } else {
            let mut input = held.clone();
            input.set_count(1);
            let mut event = PiglinBarterEvent::new(
                living.entity.entity_id,
                input,
                PiglinAi::get_barter_response_items(self),
            );
            let server = world.server.upgrade();
            if let Some(server) = &server {
                server.plugin_manager.fire_blocking(server, &mut event);
            }
            !event.cancelled
                && server.is_none_or(|s| {
                    event
                        .outcome
                        .iter()
                        .all(|stack| stack.is_empty() || s.content.item(stack.item))
                })
                && self.throw_barter(&world, held, event.outcome)
        };
        if paid || self.refund_coin(&world, held, receipt) {
            living.send_equipment_changes(&[(EquipmentSlot::OFF_HAND, self.off_hand_item())]);
        }
    }
}

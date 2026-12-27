//! A milk bucket is not stackable. The empty buckets and the free slot
//! must change together, or neither changes when a drop is rejected.
use std::sync::{Arc, PoisonError, atomic::Ordering};

use sculith_data::{
    data_component_impl::EquipmentSlot,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_util::{GameMode, Hand, math::position::BlockPos};

use crate::{
    entity::{
        EntityBase,
        passive::goat::GoatEntity,
        player::{ItemUseSnapshot, Player},
    },
    world::World,
};

fn adult_in(target: &dyn EntityBase, world: &World) -> bool {
    let entity = target.get_entity();
    [&EntityType::COW, &EntityType::MOOSHROOM, &EntityType::GOAT].contains(&entity.entity_type)
        && entity.is_alive()
        && entity.age.load(Ordering::Relaxed) >= 0
        && std::ptr::eq(entity.world.load().as_ref(), world)
        && target
            .get_living_entity()
            .is_some_and(|living| !living.is_dead_or_dying())
}

pub fn in_hand(
    target: &dyn EntityBase,
    player: &Arc<Player>,
    stack: &mut ItemStack,
    hand: Hand,
) -> Option<bool> {
    if stack.item != &Item::BUCKET {
        // Returning None makes Java retry with the main hand. A second click
        // on a now-filled offhand must not milk a different stack of buckets.
        return (hand == Hand::Left && player.inventory.held_item().item == &Item::BUCKET)
            .then(|| target.interact(player, stack));
    }
    let handled = fill(target, player, stack, Some(hand));
    // The packet handler writes its local stack back. A hook can replace the
    // stack or select a different slot before returning.
    *stack = player.inventory.get_stack_in_hand(hand);
    Some(handled)
}

pub fn fill(
    target: &dyn EntityBase,
    player: &Player,
    stack: &mut ItemStack,
    hand: Option<Hand>,
) -> bool {
    let world = player.world();
    let Some(server) = world.server.upgrade() else {
        return false;
    };
    if stack.is_empty()
        || stack.item != &Item::BUCKET
        || !server.content.item(&Item::BUCKET)
        || !server.content.item(&Item::MILK_BUCKET)
        || !server.content.entity(target.get_entity().entity_type)
        || !adult_in(target, &world)
    {
        return false;
    }
    let mode = player.gamemode.load();
    if !deliver(target, player, stack, hand, mode, &world) {
        // An aborted drop already ran the spawn hooks. Do not retry via the item registry.
        return true;
    }
    if hand.is_some() && mode != GameMode::Creative {
        player.increment_stat(StatisticCategory::Used, i32::from(Item::BUCKET.id), 1);
    }
    super::record_fill(player, &Item::MILK_BUCKET);
    if let Some(goat) = target.cast_any().downcast_ref::<GoatEntity>() {
        let sound = if goat.is_screaming() {
            Sound::EntityGoatScreamingMilk
        } else {
            Sound::EntityGoatMilk
        };
        world.play_sound(
            sound,
            SoundCategory::Neutral,
            &target.get_entity().pos.load(),
        );
    } else {
        world.play_sound_expect(
            player,
            Sound::EntityCowMilk,
            SoundCategory::Players,
            &player.position(),
        );
    }
    true
}

fn deliver(
    target: &dyn EntityBase,
    player: &Player,
    stack: &mut ItemStack,
    hand: Option<Hand>,
    mode: GameMode,
    world: &Arc<World>,
) -> bool {
    let inventory = &player.inventory;
    let milk = ItemStack::new(1, &Item::MILK_BUCKET);
    let mut main = inventory
        .main_inventory
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut equipment = inventory
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let selected = usize::from(inventory.get_selected_slot());
    let left = equipment.get(&EquipmentSlot::OFF_HAND);
    if let Some(hand) = hand {
        let held = if hand == Hand::Right {
            &main[selected]
        } else {
            &left
        };
        if held.uid != stack.uid || !held.are_equal(stack) {
            return false;
        }
    }
    let creative = mode == GameMode::Creative;
    if creative && (left.are_equal(&milk) || main.iter().any(|s| s.are_equal(&milk))) {
        return false;
    }
    let insert = creative || stack.item_count > 1;
    if insert {
        let Some(slot) = main.iter_mut().find(|item| item.is_empty()) else {
            drop(equipment);
            drop(main);
            if creative {
                return false;
            }
            // Both spawn hooks run before the atomic debit, without inventory guards.
            let check = ItemUseSnapshot::new(player, hand.unwrap_or(Hand::Right));
            let mut after = stack.clone();
            after.decrement(1);
            let dropped =
                world.try_drop_stack(&BlockPos::floored_v(player.position()), milk, || {
                    if !check.unchanged(player)
                        || usize::from(inventory.get_selected_slot()) != selected
                        || !Arc::ptr_eq(check.world(), world)
                        || player.gamemode.load() != mode
                        || !adult_in(target, world)
                        || world
                            .get_player_by_uuid(player.gameprofile.id)
                            .is_none_or(|p| !std::ptr::eq(p.as_ref(), player))
                    {
                        return false;
                    }
                    hand.is_none_or(|hand| {
                        let index = if hand == Hand::Right {
                            selected
                        } else {
                            PlayerInventory::OFF_HAND_SLOT
                        };
                        inventory.replace_slot_if_unchanged(index, stack, after.clone())
                    })
                });
            if dropped {
                *stack = after;
            }
            return dropped;
        };
        *slot = milk;
        stack.decrement_unless_creative(mode, 1);
    } else {
        *stack = milk;
    }
    match hand {
        Some(Hand::Right) => main[selected] = stack.clone(),
        Some(Hand::Left) => {
            equipment.put(&EquipmentSlot::OFF_HAND, stack.clone());
        }
        None => {}
    }
    drop(equipment);
    drop(main);
    if insert {
        player.sync_inventory_to_client();
    }
    true
}

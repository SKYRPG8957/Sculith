use super::{CreeperEntity, blast::IDLE};
use crate::entity::{
    EntityBase,
    player::{ItemUseSnapshot, Player},
};
use sculith_data::{
    data_component_impl::EquipmentSlot,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
    tag::{self, Taggable},
};
use sculith_util::{GameMode, Hand};
use std::sync::{Arc, atomic::Ordering};

pub(super) fn is_igniter(stack: &ItemStack) -> bool {
    !stack.is_empty() && stack.item.has_tag(&tag::Item::MINECRAFT_CREEPER_IGNITERS)
}

impl CreeperEntity {
    fn may_ignite(&self, player: &Arc<Player>, snapshot: &ItemUseSnapshot) -> bool {
        let world = snapshot.world();
        self.blast_state.load(Ordering::Acquire) == IDLE
            && self.can_prime(world)
            && player.can_tick_in(world)
            && player.has_stable_world_membership()
            && player.living_entity.is_alive()
            && !player.is_spectator()
            && player.can_interact_with_entity(self, 1.0)
            && world
                .get_player_by_uuid(player.gameprofile.id)
                .is_some_and(|p| Arc::ptr_eq(&p, player))
            && world
                .server
                .upgrade()
                .is_some_and(|server| server.content.item(snapshot.stack.item))
            && snapshot.unchanged(player)
    }

    fn ignite_held(&self, player: &Arc<Player>, hand: Hand, snapshot: &ItemUseSnapshot) -> bool {
        if !self.may_ignite(player, snapshot) {
            return false;
        }
        let mode = player.gamemode.load();
        let held = &snapshot.stack;
        let slot = match hand {
            Hand::Left => EquipmentSlot::OFF_HAND,
            Hand::Right => EquipmentSlot::MAIN_HAND,
        };
        if !held.is_damageable() && mode != GameMode::Creative {
            let Some(index) = player.inventory.equipment_slot_index(&slot) else {
                return false;
            };
            let mut left = held.clone();
            left.decrement_unless_creative(mode, 1);
            if !player
                .inventory
                .replace_slot_if_unchanged(index, held, left)
            {
                return false;
            }
        }

        let sound = if held.item == &Item::FIRE_CHARGE {
            Sound::ItemFirechargeUse
        } else {
            Sound::ItemFlintandsteelUse
        };
        self.set_ignited(true);
        snapshot.world().play_sound_fine(
            sound,
            SoundCategory::Hostile,
            &self.get_entity().pos.load(),
            1.0,
            rand::random::<f32>() * 0.4 + 0.8,
        );
        if mode != GameMode::Creative {
            if held.is_damageable() && snapshot.unchanged(player) {
                player.damage_item_in_slot(&slot, 1);
            }
            player.increment_stat(StatisticCategory::Used, i32::from(held.item.id), 1);
        }
        true
    }

    pub(super) fn use_igniter(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: Hand,
    ) -> bool {
        let snapshot = ItemUseSnapshot::new(player, hand);
        let used = stack.uid == snapshot.stack.uid
            && stack.are_equal(&snapshot.stack)
            && self.ignite_held(player, hand, &snapshot);
        if !used {
            snapshot.correct(player);
        }
        // A durability or break hook can replace the selected tool.
        *stack = player.inventory.get_stack_in_hand(hand);
        used || stack.uid != snapshot.stack.uid || !stack.are_equal(&snapshot.stack)
    }
}

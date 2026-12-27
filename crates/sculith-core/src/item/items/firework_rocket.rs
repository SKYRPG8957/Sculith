use std::sync::Arc;

use crate::block::registry::BlockActionResult;
use crate::entity::player::{ItemUseSnapshot, Player};
use crate::entity::projectile::firework_rocket::FireworkRocketEntity;
use crate::entity::{Entity, EntityBase};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::plugin::api::events::player::player_elytra_boost::PlayerElytraBoostEvent;
use crate::server::Server;
use crate::world::World;
use sculith_data::Block;
use sculith_data::BlockDirection;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::statistic::StatisticCategory;
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::{GameMode, Hand};

pub struct FireworkRocketItem;

impl ItemMetadata for FireworkRocketItem {
    fn ids() -> Box<[u16]> {
        [Item::FIREWORK_ROCKET.id].into()
    }
}

const ROCKET_PLACEMENT_OFFSET: f64 = 0.15;

fn active_player(world: &World, player: &Player) -> Option<Arc<Player>> {
    world
        .get_player_by_uuid(player.gameprofile.id)
        .filter(|active| std::ptr::eq(active.as_ref(), player) && active.living_entity.is_alive())
}

fn launch_boost(player: &Player, hand: Hand, snapshot: &ItemUseSnapshot) -> bool {
    let world = snapshot.world();
    let Some(server) = world.server.upgrade() else {
        return false;
    };
    if !server.content.item(snapshot.stack.item)
        || !world.allows_entity(&EntityType::FIREWORK_ROCKET)
        || player.gamemode.load() == GameMode::Spectator
    {
        return false;
    }
    let shooter = player.get_entity();
    let valid = || {
        snapshot.unchanged(player)
            && shooter.is_fall_flying()
            && player.can_glide()
            && !shooter.is_in_liquid()
    };
    if !valid() {
        return false;
    }
    let slot = match hand {
        Hand::Right => usize::from(player.inventory.get_selected_slot()),
        Hand::Left => PlayerInventory::OFF_HAND_SLOT,
    };
    let entity = Entity::new(
        world.clone(),
        shooter.pos.load(),
        &EntityType::FIREWORK_ROCKET,
    );
    let firework_id = entity.entity_id;
    let rocket = FireworkRocketEntity::new_shot_with_stack(
        entity,
        shooter,
        snapshot.stack.copy_with_count(1),
    );
    // Both event handlers can change worlds, replace the held stack, or end
    // the glide. Publish the attached firework only after paying for it once.
    world.spawn_entity_with_init(
        Arc::new(rocket),
        || {
            let Some(active) = active_player(world, player).filter(|_| valid()) else {
                return false;
            };
            if server
                .plugin_manager
                .fire_blocking_lazy(&server, || PlayerElytraBoostEvent {
                    player: active,
                    firework_id,
                    cancelled: false,
                })
                .is_some_and(|event| event.cancelled)
                || !valid()
                || active_player(world, player).is_none()
            {
                return false;
            }
            if player.gamemode.load() == GameMode::Creative {
                return true;
            }
            let mut remaining = snapshot.stack.clone();
            remaining.decrement_unless_creative(player.gamemode.load(), 1);
            player
                .inventory
                .replace_slot_if_unchanged(slot, &snapshot.stack, remaining)
        },
        EntityBase::init_data_tracker,
    )
}

impl ItemBehaviour for FireworkRocketItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
    ) -> BlockActionResult {
        if player.get_entity().is_fall_flying() {
            return BlockActionResult::Pass;
        }
        let world = player.world();
        let Some(state) = world.get_block_state_id_if_loaded(&location) else {
            return BlockActionResult::Fail;
        };
        if item.is_empty()
            || item.item.id != Item::FIREWORK_ROCKET.id
            || player.gamemode.load() == GameMode::Spectator
            || state.to_block() != block
            || !server.content.item(item.item)
            || !world.allows_entity(&EntityType::FIREWORK_ROCKET)
        {
            return BlockActionResult::Fail;
        }
        let hands = Hand::all().map(|hand| ItemUseSnapshot::new(player, hand));
        let step = face.to_offset();
        let entity = Entity::new(
            world.clone(),
            Vector3::new(
                f64::from(location.0.x)
                    + f64::from(cursor_pos.x)
                    + f64::from(step.x) * ROCKET_PLACEMENT_OFFSET,
                f64::from(location.0.y)
                    + f64::from(cursor_pos.y)
                    + f64::from(step.y) * ROCKET_PLACEMENT_OFFSET,
                f64::from(location.0.z)
                    + f64::from(cursor_pos.z)
                    + f64::from(step.z) * ROCKET_PLACEMENT_OFFSET,
            ),
            &EntityType::FIREWORK_ROCKET,
        );
        let entity = FireworkRocketEntity::new_with_owner(
            entity,
            player.get_entity(),
            item.copy_with_count(1),
        );
        if !world.spawn_entity_with_init(
            Arc::new(entity),
            || {
                active_player(&world, player).is_some()
                    && !player.get_entity().is_fall_flying()
                    && player.can_interact_with_block_at(&location, 1.0)
                    && world.get_block_state_id_if_loaded(&location) == Some(state)
                    && hands.iter().all(|snapshot| snapshot.unchanged(player))
            },
            EntityBase::init_data_tracker,
        ) {
            return BlockActionResult::Fail;
        }
        item.decrement_unless_creative(player.gamemode.load(), 1);
        BlockActionResult::Success
    }

    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        _item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
    ) {
        if !player.get_entity().is_fall_flying() {
            return;
        }
        let snapshot = ItemUseSnapshot::new(player, hand);
        if snapshot.stack.is_empty() || snapshot.stack.item.id != Item::FIREWORK_ROCKET.id {
            return;
        }
        if !launch_boost(player, hand, &snapshot) {
            snapshot.correct(player);
            return;
        }
        if player.get_entity().drop_all_leash_connections() {
            snapshot.world().play_sound_fine(
                Sound::ItemLeadBreak,
                SoundCategory::Neutral,
                &player.position(),
                1.0,
                1.0,
            );
        }
        player.increment_stat(
            StatisticCategory::Used,
            i32::from(Item::FIREWORK_ROCKET.id),
            1,
        );
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests;

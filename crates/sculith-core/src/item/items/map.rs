use crate::{
    entity::{EntityBase, player::Player},
    item::{ItemBehaviour, ItemMetadata},
    server::Server,
    world::World,
};
use sculith_data::{
    data_component_impl::{EquipmentSlot, MapIdImpl},
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_util::{GameMode, Hand, math::position::BlockPos};
use std::{any::Any, sync::Arc};

#[cfg(test)]
mod tests;

pub struct MapItem;

impl ItemMetadata for MapItem {
    fn ids() -> Box<[u16]> {
        [Item::MAP.id].into()
    }
}

struct Drawing<'a> {
    player: &'a Player,
    world: &'a Arc<World>,
    source: ItemStack,
    hand: Hand,
    selected: u8,
    mode: GameMode,
    origin: BlockPos,
}

impl Drawing<'_> {
    fn separate(&self) -> bool {
        self.mode == GameMode::Creative || self.source.item_count > 1
    }

    fn current(&self) -> bool {
        self.mode != GameMode::Spectator
            && self.player.gamemode.load() == self.mode
            && self.player.inventory.get_selected_slot() == self.selected
            && self.player.can_tick_in(self.world)
            && self.player.has_stable_world_membership()
            && self.player.living_entity.is_alive()
            && BlockPos::floored_v(self.player.position()) == self.origin
    }

    // The first available ID belongs to the first completed draw. A denied
    // overflow drop or a changed hand must not take a slot from the map store.
    fn commit(&self, server: &Server, drop_result: bool) -> Option<ItemStack> {
        let inv = &self.player.inventory;
        let index = usize::from(self.selected);
        let mut main = inv.main_inventory.try_write().ok()?;
        let mut equipment = if self.hand == Hand::Left {
            Some(inv.entity_equipment.try_lock().ok()?)
        } else {
            None
        };
        if !self.current() {
            return None;
        }
        let mut held = equipment.as_ref().map_or_else(
            || main[index].clone(),
            |slots| slots.get(&EquipmentSlot::OFF_HAND),
        );
        if held.uid != self.source.uid || !held.are_equal(&self.source) {
            return None;
        }
        let target = if self.separate() && !drop_result {
            Some(main.iter().position(ItemStack::is_empty)?)
        } else {
            None
        };
        let id = server.try_next_map_id()?;
        let mut result = ItemStack::new(1, &Item::FILLED_MAP);
        result.set_map_tracking(held.map_tracks_players());
        result.set_data_component(MapIdImpl { id });
        let _ = server.map_manager.create_world_map(
            id,
            self.world,
            self.origin.0.x,
            self.origin.0.z,
            0,
        );
        if let Some(slot) = target {
            main[slot] = result.clone();
        }
        if self.separate() {
            held.decrement_unless_creative(self.mode, 1);
        } else {
            held = result.clone();
        }
        if let Some(slots) = &mut equipment {
            slots.put(&EquipmentSlot::OFF_HAND, held);
        } else {
            main[index] = held;
        }
        Some(result)
    }

    fn complete(&self, server: &Server) -> bool {
        if !self.separate()
            || self
                .player
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(ItemStack::is_empty)
        {
            return self.commit(server, false).is_some();
        }
        let preview = ItemStack::new(1, &Item::FILLED_MAP);
        let Some(entity) = self.world.prepare_block_drop(&self.origin, preview) else {
            return false;
        };
        self.world.spawn_entity_with_init(
            entity.clone(),
            || {
                let Ok(mut stack) = entity.get_item_stack().try_lock() else {
                    return false;
                };
                let Some(result) = self.commit(server, true) else {
                    return false;
                };
                *stack = result;
                true
            },
            EntityBase::init_data_tracker,
        )
    }
}

impl ItemBehaviour for MapItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        self.normal_use_with_hand(item, player, 0.0, 0.0, Hand::Right);
    }

    fn normal_use_with_hand(
        &self,
        item: &Item,
        player: &Player,
        _yaw: f32,
        _pitch: f32,
        hand: Hand,
    ) {
        let world = player.world();
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let inventory = player.inventory();
        let pos = player.position();
        let drawing = Drawing {
            player,
            world: &world,
            selected: inventory.get_selected_slot(),
            source: inventory.get_stack_in_hand(hand),
            mode: player.gamemode.load(),
            hand,
            origin: BlockPos::floored_v(pos),
        };
        if drawing.source.is_empty()
            || drawing.source.item.id != item.id
            || item.id != Item::MAP.id
            || !server.content.item(item)
            || !server.content.item(&Item::FILLED_MAP)
            || !drawing.current()
        {
            return;
        }
        let slot = match hand {
            Hand::Right => usize::from(drawing.selected),
            Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };
        if !drawing.complete(&server) {
            player.sync_inventory_to_client();
            return;
        }
        player.sync_hand_slot(slot, inventory.get_slot(slot));
        world.play_sound(
            Sound::UiCartographyTableTakeResult,
            SoundCategory::Players,
            &pos,
        );
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

use super::{
    CopperGolemEntity, EQUIPMENT_SLOT_ANTENNA, Entity, EntityBase, EntityType, EquipmentSlot, Item,
    ItemStack, MobEntity, Player, Sound, SoundCategory, Taggable, WeatherState, tag,
};
use crate::{
    entity::item::ItemEntity,
    plugin::api::events::{
        entity::item_spawn::ItemSpawnEvent, player::player_shear_entity::PlayerShearEntityEvent,
    },
    world::game_event::GameEventContext,
};
use sculith_data::{game_event::GameEvent, statistic::StatisticCategory, world::WorldEvent};
use sculith_util::{GameMode, Hand, math::vector3::Vector3};
use std::sync::{Arc, PoisonError, atomic::Ordering};

pub(super) const WAXED: i64 = -2;
pub(super) const RESET: i64 = -1;

pub(super) fn same(current: &ItemStack, before: &ItemStack) -> bool {
    current.uid == before.uid && current.are_equal(before)
}

const fn active_slot(hand: Hand) -> EquipmentSlot {
    match hand {
        Hand::Left => EquipmentSlot::OFF_HAND,
        Hand::Right => EquipmentSlot::MAIN_HAND,
    }
}

impl CopperGolemEntity {
    fn equipped(&self, slot: &EquipmentSlot) -> ItemStack {
        self.mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slot)
    }

    pub(super) fn flower(&self) -> Option<ItemStack> {
        let stack = self.equipped(&EQUIPMENT_SLOT_ANTENNA);
        (!stack.is_empty()
            && stack
                .item
                .has_tag(&tag::Item::MINECRAFT_SHEARABLE_FROM_COPPER_GOLEM))
        .then_some(stack)
    }

    pub(crate) fn accept_flower(&self) {
        let entity = self.get_entity();
        if entity
            .world
            .load()
            .server
            .upgrade()
            .is_some_and(|server| !server.content.item(&Item::POPPY))
        {
            return;
        }
        let living = &self.mob_entity.living_entity;
        let flower = ItemStack::new(1, &Item::POPPY);
        {
            let Ok(mut chances) = living.equipment_drop_chances.try_lock() else {
                return;
            };
            let Ok(mut equipment) = living.entity_equipment.try_lock() else {
                return;
            };
            if !living.is_alive()
                || entity.is_removed()
                || !equipment.get(&EQUIPMENT_SLOT_ANTENNA).is_empty()
            {
                return;
            }
            equipment.put(&EQUIPMENT_SLOT_ANTENNA, flower.clone());
            chances.insert(EQUIPMENT_SLOT_ANTENNA, MobEntity::GUARANTEED_DROP_CHANCE)
        };
        living.send_equipment_changes(&[(EQUIPMENT_SLOT_ANTENNA, flower)]);
    }

    /// The dispenser only wears its tool when the drop was actually accepted.
    pub(crate) fn try_shear(&self, category: SoundCategory) -> bool {
        let Some(flower) = self.flower() else {
            return false;
        };
        if !self.drop_equipped(EQUIPMENT_SLOT_ANTENNA, &flower, None, || true) {
            return false;
        }
        let entity = self.get_entity();
        entity
            .world
            .load()
            .play_sound(Sound::EntityCopperGolemShear, category, &entity.pos.load());
        true
    }

    // Only the commit closure may remove the item. Re-check its identity after
    // both spawn callbacks; a replacement of the very same type still belongs
    // to whoever equipped it during the callback.
    fn drop_equipped(
        &self,
        slot: EquipmentSlot,
        before: &ItemStack,
        throw_to: Option<Vector3<f64>>,
        still_valid: impl Fn() -> bool,
    ) -> bool {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        let living = &self.mob_entity.living_entity;
        if before.is_empty()
            || entity.is_removed()
            || !living.is_alive()
            || !still_valid()
            || !same(&self.equipped(&slot), before)
        {
            return false;
        }
        let pos = entity.pos.load();
        let y = if throw_to.is_some() {
            entity.get_eye_y() - 0.3
        } else {
            pos.y + 1.5
        };
        let origin = Vector3::new(pos.x, y, pos.z);
        let drop = Entity::new(world.clone(), origin, &EntityType::ITEM);
        if let Some(server) = world.server.upgrade() {
            if !server.content.item(before.item) {
                return false;
            }
            let mut event =
                ItemSpawnEvent::new(drop.entity_id, origin, before.item.registry_key.to_owned());
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
        }
        let item = if let Some(target) = throw_to {
            let item = ItemEntity::new_with_velocity(
                drop,
                before.clone(),
                (target - pos).normalize() * 0.3,
                ItemEntity::DEFAULT_PICKUP_DELAY,
            );
            item.set_thrower(entity.entity_uuid);
            item
        } else {
            ItemEntity::new(drop, before.clone())
        };
        if !world.spawn_entity_with_init(
            Arc::new(item),
            || {
                if !still_valid() || !Arc::ptr_eq(&world, &entity.world.load_full()) {
                    return false;
                }
                let Ok(mut equipment) = living.entity_equipment.try_lock() else {
                    return false;
                };
                if entity.is_removed() || !living.is_alive() || !same(&equipment.get(&slot), before)
                {
                    return false;
                }
                equipment.put(&slot, ItemStack::EMPTY.clone());
                true
            },
            EntityBase::init_data_tracker,
        ) {
            return false;
        }
        living.send_equipment_changes(&[(slot, ItemStack::EMPTY.clone())]);
        true
    }

    pub(super) fn use_item(
        &self,
        player: &Arc<Player>,
        stack: &mut ItemStack,
        hand: Option<Hand>,
    ) -> bool {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        let mode = player.gamemode.load();
        let active = || {
            player.gamemode.load() == mode
                && Arc::ptr_eq(&world, &player.world())
                && !player.get_entity().is_removed()
                && hand.is_none_or(|hand| same(&player.inventory.get_stack_in_hand(hand), stack))
        };
        if mode == GameMode::Spectator
            || !active()
            || entity.is_removed()
            || !self.mob_entity.living_entity.is_alive()
            || world
                .server
                .upgrade()
                .is_some_and(|server| !server.content.item(stack.item))
        {
            return false;
        }
        if stack.is_empty() {
            return self.drop_equipped(
                EquipmentSlot::MAIN_HAND,
                &self.equipped(&EquipmentSlot::MAIN_HAND),
                Some(player.get_entity().pos.load()),
                active,
            );
        }

        let item = stack.item;
        let pos = entity.pos.load();
        if item == &Item::SHEARS {
            let Some(flower) = self.flower() else {
                return false;
            };
            if let Some(server) = world.server.upgrade() {
                let mut event = PlayerShearEntityEvent {
                    player: player.clone(),
                    entity_id: entity.entity_id,
                    hand: u8::from(hand == Some(Hand::Left)),
                    cancelled: false,
                };
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return false;
                }
            }
            if !self.drop_equipped(EQUIPMENT_SLOT_ANTENNA, &flower, None, active) {
                return false;
            }
            world.play_sound(Sound::EntityCopperGolemShear, SoundCategory::Players, &pos);
            world.emit_game_event_with_context(
                GameEvent::Shear.name(),
                pos,
                &GameEventContext {
                    source_entity: Some(player.as_ref()),
                },
            );
        } else if item == &Item::HONEYCOMB {
            if !self.wax(player, stack, hand, mode) {
                return false;
            }
            world.sync_world_event(WorldEvent::ParticlesWaxOn, entity.block_pos.load(), 0);
            world.play_sound(Sound::ItemHoneycombWaxOn, SoundCategory::Blocks, &pos);
        } else if item.has_tag(&tag::Item::MINECRAFT_AXES) {
            let event = if self
                .next_weathering_tick
                .compare_exchange(WAXED, RESET, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                WorldEvent::ParticlesWaxOff
            } else {
                let current = self.get_weather_state();
                if current == WeatherState::Unaffected {
                    return false;
                }
                self.next_weathering_tick.store(RESET, Ordering::Release);
                self.set_weather_state(current.previous());
                WorldEvent::ParticlesScrape
            };
            world.sync_world_event(event, entity.block_pos.load(), 0);
            world.play_sound(Sound::ItemAxeScrape, SoundCategory::Neutral, &pos);
        } else {
            return false;
        }

        if mode != GameMode::Creative {
            if item != &Item::HONEYCOMB {
                if let Some(hand) = hand {
                    if same(&player.inventory.get_stack_in_hand(hand), stack) {
                        player.damage_item_in_slot(&active_slot(hand), 1);
                    }
                } else {
                    let _ = player.damage_item_stack(stack, 1);
                }
            }
            player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        }
        true
    }

    // Wax and consume only while the original hand is still held. No hooks or
    // broadcasts run inside either inventory guard.
    fn wax(
        &self,
        player: &Player,
        stack: &mut ItemStack,
        hand: Option<Hand>,
        mode: GameMode,
    ) -> bool {
        let apply = |held: &mut ItemStack| {
            if self
                .next_weathering_tick
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                    (value != WAXED).then_some(WAXED)
                })
                .is_err()
            {
                return false;
            }
            held.decrement_unless_creative(mode, 1);
            true
        };
        match hand {
            None => apply(stack),
            Some(Hand::Right) => {
                let Ok(mut main) = player.inventory.main_inventory.try_write() else {
                    return false;
                };
                let held = &mut main[usize::from(player.inventory.get_selected_slot())];
                same(held, stack) && apply(held)
            }
            Some(Hand::Left) => {
                let Ok(mut equipment) = player.inventory.entity_equipment.try_lock() else {
                    return false;
                };
                let Some(held) = equipment.equipment.get_mut(&EquipmentSlot::OFF_HAND) else {
                    return false;
                };
                same(held, stack) && apply(held)
            }
        }
    }
}

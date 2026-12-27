//! Copper golems age against the same saved game clock as their world.
//! Carrying a stack or a flower is a transfer from the actor, not death loot.
use super::{
    CopperGolemEntity, EntityBase, Item, ItemStack, Sound, SoundCategory, WeatherState,
    antenna::{RESET, WAXED, same},
};
use crate::{block::entities::copper_golem_statue::CopperGolemStatueBlockEntity, world::World};
use rand::RngExt;
use sculith_data::{
    Block, BlockState,
    block_properties::{CopperGolemPose, CopperGolemStatueLikeProperties},
};
use sculith_inventory::entity_equipment::EntityEquipment;
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::{Arc, atomic::Ordering};

const INTERVAL: std::ops::RangeInclusive<i64> = 504_000..=552_000;
const STATUE_CHANCE: f32 = 0.0058;

impl CopperGolemEntity {
    pub(super) fn age_copper(&self) {
        let deadline = self.next_weathering_tick.load(Ordering::Acquire);
        if deadline == WAXED || !self.mob_entity.living_entity.is_alive() {
            return;
        }
        let entity = self.get_entity();
        let world = entity.world.load_full();
        if deadline == RESET {
            let first = world
                .get_world_age()
                .saturating_add(rand::rng().random_range(INTERVAL));
            let _ = self.next_weathering_tick.compare_exchange(
                RESET,
                first,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            return;
        }
        let mut stage = self.get_weather_state();
        if stage != WeatherState::Oxidized {
            if world.get_world_age() < deadline {
                return;
            }
            stage = stage.next();
            // Advance from the saved deadline, including after a long unload.
            // Catch up at most one stage per tick.
            let next = if stage == WeatherState::Oxidized {
                0
            } else {
                deadline.saturating_add(rand::rng().random_range(INTERVAL))
            };
            if self
                .next_weathering_tick
                .compare_exchange(deadline, next, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            self.set_weather_state(stage);
        }
        if stage == WeatherState::Oxidized && rand::random::<f32>() <= STATUE_CHANCE {
            self.try_statue(&world);
        }
    }

    pub(super) fn try_statue(&self, world: &Arc<World>) -> bool {
        let entity = self.get_entity();
        let pos = entity.block_pos.load();
        if entity.is_removed()
            || self.next_weathering_tick.load(Ordering::Acquire) == WAXED
            || self.get_weather_state() != WeatherState::Oxidized
            || !world
                .get_block_state_id_if_loaded(&pos)
                .is_some_and(|state| BlockState::from_id(state).is_air())
        {
            return false;
        }
        let Ok(gear) = self
            .mob_entity
            .living_entity
            .entity_equipment
            .try_lock()
            .map(|gear| gear.clone())
        else {
            return false;
        };
        let mut stacks = gear
            .equipment
            .values()
            .filter(|stack| !stack.is_empty())
            .cloned()
            .collect::<Vec<_>>();
        let leashed = entity.is_leashed();
        let server = world.server.upgrade();
        if leashed {
            if let Some(server) = &server
                && server
                    .plugin_manager
                    .fire_blocking_lazy(server, || {
                        crate::plugin::api::events::entity::entity_unleash::EntityUnleashEvent::new(
                            entity.entity_id,
                            "unleashed".to_owned(),
                        )
                    })
                    .is_some_and(|event| event.cancelled)
            {
                return false;
            }
            if world.level_info.load().game_rules.entity_drops {
                stacks.push(ItemStack::new(1, &Item::LEAD));
            }
        }
        let mut drops = Vec::with_capacity(stacks.len());
        for stack in stacks {
            if server
                .as_ref()
                .is_some_and(|server| !server.content.item(stack.item))
            {
                return false;
            }
            let Some(drop) = world.prepare_block_drop(&pos, stack) else {
                return false;
            };
            drops.push(drop);
        }
        world.spawn_item_batch(drops, || self.commit_statue(world, pos, &gear, leashed))
    }

    fn commit_statue(
        &self,
        world: &Arc<World>,
        pos: BlockPos,
        before: &EntityEquipment,
        leashed: bool,
    ) -> bool {
        let entity = self.get_entity();
        let living = &self.mob_entity.living_entity;
        let block = &Block::OXIDIZED_COPPER_GOLEM_STATUE;
        let mut props = CopperGolemStatueLikeProperties::default(block);
        props.copper_golem_pose = match rand::rng().random_range(0u8..4) {
            0 => CopperGolemPose::Standing,
            1 => CopperGolemPose::Sitting,
            2 => CopperGolemPose::Running,
            _ => CopperGolemPose::Star,
        };
        props.facing = entity.get_horizontal_facing();
        let state = props.to_state_id(block);
        let mut previous = None;
        if !world.remove_entity_into(self, |claim| {
            if !living.is_alive()
                || !Arc::ptr_eq(world, &entity.world.load())
                || entity.block_pos.load() != pos
                || entity.is_leashed() != leashed
                || self.get_weather_state() != WeatherState::Oxidized
                || self.next_weathering_tick.load(Ordering::Acquire) == WAXED
            {
                return;
            }
            let Ok(mut current) = living.entity_equipment.try_lock() else {
                return;
            };
            if current.equipment.len() != before.equipment.len()
                || !before.equipment.iter().all(|(slot, stack)| {
                    current
                        .equipment
                        .get(slot)
                        .is_some_and(|now| same(now, stack))
                })
            {
                return;
            }
            // Both claims complete inside the chunk's conditional write. No
            // callbacks can consume gear or replace the cell between them.
            previous = world.write_block_state_if(&pos, state, |_, old| {
                BlockState::from_id(old).is_air() && claim()
            });
            if previous.is_some() {
                current.equipment.clear();
            }
        }) {
            return false;
        }
        if leashed {
            entity.remove_leash();
        }
        if let Some(previous) = previous {
            if let Some(name) = entity.custom_name.load_full().as_ref().clone() {
                let statue = CopperGolemStatueBlockEntity::new(pos);
                *statue
                    .custom_name
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.get_text());
                world.add_block_entity(Arc::new(statue));
            }
            world.on_block_state_set(&pos, previous, state, BlockFlags::NOTIFY_ALL);
            world.play_sound(
                Sound::EntityCopperGolemBecomeStatue,
                SoundCategory::Neutral,
                &pos.to_centered_f64(),
            );
        }
        true
    }
}

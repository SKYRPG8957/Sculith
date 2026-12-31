//! Forage only in loaded terrain and harvest the exact plant that was reached.
use std::{ops::ControlFlow, sync::Arc};

use rand::RngExt;
use sculith_data::{
    Block, BlockId, BlockState, BlockStateId,
    block_properties::{
        CaveVinesLikeProperties, CaveVinesPlantLikeProperties, NetherWartLikeProperties,
    },
    data_component_impl::EquipmentSlot,
    entity::EntityType,
    game_event::GameEvent,
    item::Item,
    item_stack::ItemStack,
    sound::Sound,
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;

use super::{FoxEntity, as_fox};
use crate::{
    entity::{
        Entity, EntityBase,
        ai::{
            goal::{Controls, Goal, GoalReach, to_goal_ticks},
            pathfinder::NavigatorGoal,
        },
        item::ItemEntity,
        mob::Mob,
    },
    world::{
        World,
        game_event::GameEventContext,
        loot::{LootContextParameters, generate_loot_from_handle},
    },
};

const RADIUS: i32 = 12;
const SPEED: f64 = 1.2;

struct Crop {
    next: BlockStateId,
    sweet_age: Option<u8>,
}

impl Crop {
    fn ripe(state: BlockStateId) -> Option<Self> {
        match state.to_block_id() {
            BlockId::SWEET_BERRY_BUSH => {
                let mut props = NetherWartLikeProperties::from_state_id(state);
                let age = props.age;
                if age < 2 {
                    return None;
                }
                props.age = 1;
                Some(Self {
                    next: props.to_state_id(&Block::SWEET_BERRY_BUSH),
                    sweet_age: Some(age),
                })
            }
            BlockId::CAVE_VINES => {
                let mut props = CaveVinesLikeProperties::from_state_id(state);
                if !props.berries {
                    return None;
                }
                props.berries = false;
                Some(Self {
                    next: props.to_state_id(&Block::CAVE_VINES),
                    sweet_age: None,
                })
            }
            BlockId::CAVE_VINES_PLANT => {
                let mut props = CaveVinesPlantLikeProperties::from_state_id(state);
                if !props.berries {
                    return None;
                }
                props.berries = false;
                Some(Self {
                    next: props.to_state_id(&Block::CAVE_VINES_PLANT),
                    sweet_age: None,
                })
            }
            _ => None,
        }
    }

    fn drops(
        &self,
        world: &Arc<World>,
        fox: &FoxEntity,
        pos: BlockPos,
        state: BlockStateId,
    ) -> Vec<ItemStack> {
        if let Some(age) = self.sweet_age {
            return vec![ItemStack::new(
                rand::rng().random_range(age - 1..=age),
                &Item::SWEET_BERRIES,
            )];
        }
        let Some(table) = world.get_loot_table("minecraft:harvest/cave_vine") else {
            return vec![ItemStack::new(1, &Item::GLOW_BERRIES)];
        };
        let params = LootContextParameters {
            world: Some(world),
            position: Some(pos.to_centered_f64()),
            block_state: Some(BlockState::from_id(state)),
            this_entity: Some(fox),
            ..Default::default()
        };
        generate_loot_from_handle(&table, rand::random(), &params)
    }
}

fn harvest(fox: &FoxEntity, pos: BlockPos) -> bool {
    let entity = fox.get_entity();
    let world = entity.world.load_full();
    if !world.level_info.load().game_rules.mob_griefing {
        return false;
    }
    let Some(state) = world.get_block_state_id_if_loaded(&pos) else {
        return false;
    };
    let Some(crop) = Crop::ripe(state) else {
        return false;
    };
    let mut stacks = crop.drops(&world, fox, pos, state);
    let living = &fox.mob_entity.living_entity;
    let take_one = crop.sweet_age.is_some()
        && living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::MAIN_HAND)
            .is_empty();
    let held = if take_one {
        stacks.first_mut().map(|s| s.split(1))
    } else {
        None
    };
    let drops = stacks
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|stack| {
            Arc::new(ItemEntity::new(
                Entity::new(world.clone(), pos.to_centered_f64(), &EntityType::ITEM),
                stack,
            ))
        })
        .collect();
    if !world.spawn_item_batch(drops, || {
        entity.is_alive()
            && Arc::ptr_eq(&entity.world.load(), &world)
            && world.level_info.load().game_rules.mob_griefing
            && world
                .set_block_state_if(&pos, crop.next, BlockFlags::NOTIFY_LISTENERS, |live| {
                    live == state
                })
                .is_some()
    }) {
        return false;
    }
    if let Some(stack) = held {
        let mut equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if equipment.get(&EquipmentSlot::MAIN_HAND).is_empty() {
            equipment.put(&EquipmentSlot::MAIN_HAND, stack.clone());
            drop(equipment);
            living.send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
        } else {
            drop(equipment);
            world.drop_stack(&pos, stack);
        }
    }
    entity.play_sound(if crop.sweet_age.is_some() {
        Sound::BlockSweetBerryBushPickBerries
    } else {
        Sound::BlockCaveVinesPickBerries
    });
    world.emit_game_event_with_context(
        GameEvent::BlockChange.name(),
        pos.to_centered_f64(),
        &GameEventContext {
            source_entity: Some(fox),
        },
    );
    true
}

#[derive(Default)]
pub(super) struct PickBerries {
    target: Option<BlockPos>,
    delay: i32,
    walking: u16,
    waiting: u8,
}

impl PickBerries {
    fn search(fox: &FoxEntity) -> Option<BlockPos> {
        let entity = fox.get_entity();
        let base = entity.block_pos.load().0;
        let mut best = None;
        let mut nearest = f64::INFINITY;
        let eye = entity.get_eye_pos();
        let _ = entity.world.load().for_each_non_air_block_in_box(
            BlockPos::new(base.x - RADIUS, base.y - 2, base.z - RADIUS),
            BlockPos::new(base.x + RADIUS, base.y + 2, base.z + RADIUS),
            |pos, id| {
                if Crop::ripe(id).is_some() && fox.mob_entity.is_in_position_target_range_pos(&pos)
                {
                    let distance = pos.dist_to_center_sqr(eye.x, eye.y, eye.z);
                    if distance < nearest {
                        best = Some(pos);
                        nearest = distance;
                    }
                }
                ControlFlow::Continue(())
            },
        );
        best
    }

    fn walk(mob: &dyn Mob, pos: BlockPos) {
        mob.get_mob_entity()
            .steered()
            .navigator()
            .set_progress(NavigatorGoal::new(
                mob.get_entity().pos.load(),
                pos.to_centered_f64(),
                SPEED,
            ));
    }
}

impl Goal for PickBerries {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(fox) = as_fox(mob) else {
            return false;
        };
        if self.delay > 0 {
            self.delay -= 1;
            return false;
        }
        if !fox.free_to_roam()
            || !mob
                .get_entity()
                .world
                .load()
                .level_info
                .load()
                .game_rules
                .mob_griefing
        {
            return false;
        }
        self.delay = to_goal_ticks(mob.get_random().random_range(200..400));
        self.target = Self::search(fox);
        self.target.is_some()
    }
    fn start(&mut self, mob: &dyn Mob) {
        self.waiting = 0;
        self.walking = 0;
        if let Some(pos) = self.target {
            Self::walk(mob, pos);
        }
    }
    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        let Some(pos) = self.target else {
            return false;
        };
        let world = mob.get_entity().world.load();
        self.walking < 1200
            && as_fox(mob).is_some_and(FoxEntity::free_to_roam)
            && world.level_info.load().game_rules.mob_griefing
            && world
                .get_block_state_id_if_loaded(&pos)
                .and_then(Crop::ripe)
                .is_some()
    }
    fn tick(&mut self, mob: &dyn Mob) {
        let (Some(pos), Some(fox)) = (self.target, as_fox(mob)) else {
            return;
        };
        let eye = fox.get_entity().get_eye_pos();
        if pos.dist_to_center_sqr(eye.x, eye.y, eye.z) < 4.0 {
            self.waiting += 1;
            if self.waiting >= 40 {
                harvest(fox, pos);
                self.target = None;
            }
        } else {
            self.waiting = 0;
            self.walking += 1;
            if self.walking.is_multiple_of(100) {
                Self::walk(mob, pos);
            }
            if mob.get_random().random_bool(0.05) {
                fox.get_entity().play_sound(Sound::EntityFoxSniff);
            }
        }
    }
    fn stop(&mut self, mob: &dyn Mob) {
        self.target = None;
        mob.get_mob_entity().steered().navigator().stop();
    }
    fn controls(&self) -> Controls {
        Controls::MOVE
    }
    fn should_run_every_tick(&self) -> bool {
        true
    }
    fn tick_reach(&self, _mob: &dyn Mob, running: bool) -> Option<GoalReach> {
        Some(GoalReach {
            speed: SPEED,
            changes_blocks: running && self.waiting >= 39,
            ..GoalReach::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use sculith_util::math::{vector2::Vector2, vector3::Vector3};
    use sculith_world::chunk::ChunkData;

    #[test]
    fn cave_vines_are_harvested_only_once() -> Result<(), &'static str> {
        let mut head = CaveVinesLikeProperties::from_state_id(Block::CAVE_VINES.default_state.id);
        head.berries = true;
        let mut vine =
            CaveVinesPlantLikeProperties::from_state_id(Block::CAVE_VINES_PLANT.default_state.id);
        vine.berries = true;
        for id in [
            head.to_state_id(&Block::CAVE_VINES),
            vine.to_state_id(&Block::CAVE_VINES_PLANT),
        ] {
            let crop = Crop::ripe(id).ok_or("expected ripe vines")?;
            assert_eq!(crop.next.to_block_id(), id.to_block_id());
            assert!(Crop::ripe(crop.next).is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn picking_requires_a_ripe_plant_and_mob_griefing()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let pos = BlockPos::new(5, 64, 4);
        let fox = FoxEntity::new(Entity::new(
            world.clone(),
            Vector3::new(4.5, 64.0, 4.5),
            &EntityType::FOX,
        ));
        let mut props =
            NetherWartLikeProperties::from_state_id(Block::SWEET_BERRY_BUSH.default_state.id);
        props.age = 3;
        let ripe = props.to_state_id(&Block::SWEET_BERRY_BUSH);
        let flags = BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&pos.down(), Block::DIRT.default_state.id, flags);
        world.set_block_state(&pos, ripe, flags);
        let allow = |enabled| {
            world.level_info.rcu(|data| {
                let mut changed = (**data).clone();
                changed.game_rules.mob_griefing = enabled;
                changed
            })
        };
        allow(false);
        assert!(!harvest(&fox, pos));
        assert_eq!(world.get_block_state_id(&pos), ripe);
        assert!(world.entities.load().is_empty());
        allow(true);
        assert_eq!(PickBerries::search(&fox), Some(pos));
        assert!(harvest(&fox, pos));
        assert!(!harvest(&fox, pos));
        assert_eq!(
            NetherWartLikeProperties::from_state_id(world.get_block_state_id(&pos)).age,
            1
        );
        assert_eq!(world.entities.load().len(), 1);
        let hand = fox
            .mob_entity
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::MAIN_HAND);
        assert!(hand.are_equal(&ItemStack::new(1, &Item::SWEET_BERRIES)));
        world.level.shutdown().await;
        Ok(())
    }
}

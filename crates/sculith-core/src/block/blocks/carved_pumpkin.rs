use std::sync::Arc;

use super::construct;
use sculith_data::{
    Block, BlockDirection, BlockId, BlockStateId,
    block_properties::{ChestLikeProperties, WallTorchLikeProperties},
    block_transformer::{get_unwaxed, get_waxed},
    entity::EntityType,
    item::Item,
    sound::{Sound, SoundCategory},
};
use sculith_util::math::position::BlockPos;

use crate::{
    block::{BlockBehaviour, BlockMetadata, OnPlaceArgs, PlacedArgs},
    entity::{
        Entity, EntityBase,
        passive::{
            copper_golem::{CopperGolemEntity, WeatherState},
            iron_golem::IronGolemEntity,
            snow_golem::SnowGolemEntity,
        },
    },
    world::World,
};

pub struct GolemPattern {
    entity_type: &'static EntityType,
    blocks: Vec<BlockPos>,
    base: BlockPos,
}

fn copper_chest(id: BlockId) -> Option<(&'static Block, WeatherState)> {
    let raw = get_unwaxed(id);
    let (chest, stage) = match raw.unwrap_or(id) {
        BlockId::COPPER_BLOCK => (BlockId::COPPER_CHEST, WeatherState::Unaffected),
        BlockId::EXPOSED_COPPER => (BlockId::EXPOSED_COPPER_CHEST, WeatherState::Exposed),
        BlockId::WEATHERED_COPPER => (BlockId::WEATHERED_COPPER_CHEST, WeatherState::Weathered),
        BlockId::OXIDIZED_COPPER => (BlockId::OXIDIZED_COPPER_CHEST, WeatherState::Oxidized),
        _ => return None,
    };
    let id = if raw.is_some() {
        get_waxed(chest)?
    } else {
        chest
    };
    Some((Block::from_id(id), stage))
}

#[must_use]
pub fn find_golem_pattern(world: &Arc<World>, pos: &BlockPos) -> Option<GolemPattern> {
    let down_pos = pos.down();
    let upper = world.get_block(&down_pos);
    if copper_chest(upper.id).is_some() {
        return Some(GolemPattern {
            entity_type: &EntityType::COPPER_GOLEM,
            blocks: vec![*pos, down_pos],
            base: down_pos,
        });
    }
    let lower = world.get_block(&down_pos.down());

    if upper == &Block::SNOW_BLOCK && lower == &Block::SNOW_BLOCK {
        return Some(GolemPattern {
            entity_type: &EntityType::SNOW_GOLEM,
            blocks: vec![*pos, down_pos, down_pos.down()],
            base: down_pos.down(),
        });
    }

    if upper != &Block::IRON_BLOCK || lower != &Block::IRON_BLOCK {
        return None;
    }

    for dir in [BlockDirection::North, BlockDirection::West] {
        let arm1 = down_pos.offset(dir.to_offset());
        let arm2 = down_pos.offset(dir.opposite().to_offset());
        let above_arm1 = arm1.up();
        let above_arm2 = arm2.up();
        let below_arm1 = arm1.down();
        let below_arm2 = arm2.down();

        if world.get_block(&arm1) == &Block::IRON_BLOCK
            && world.get_block(&arm2) == &Block::IRON_BLOCK
            && world.get_block_state(&above_arm1).is_air()
            && world.get_block_state(&above_arm2).is_air()
            && world.get_block_state(&below_arm1).is_air()
            && world.get_block_state(&below_arm2).is_air()
        {
            return Some(GolemPattern {
                entity_type: &EntityType::IRON_GOLEM,
                blocks: vec![*pos, down_pos, down_pos.down(), arm1, arm2],
                base: down_pos.down(),
            });
        }
    }

    None
}

fn spawn_golem(world: &Arc<World>, pattern: &GolemPattern, head: &BlockPos) {
    let block = world.get_block(head);
    if !matches!(block.id, BlockId::CARVED_PUMPKIN | BlockId::JACK_O_LANTERN) {
        return;
    }
    let mut spawn_pos = pattern.base.to_centered_f64();
    let mut replacement = None;
    let copper = if pattern.entity_type == &EntityType::COPPER_GOLEM {
        let Some((chest, stage)) = copper_chest(world.get_block(&pattern.base).id) else {
            return;
        };
        if let Some(server) = world.server.upgrade()
            && !Item::from_id(chest.item_id).is_some_and(|item| server.content.item(item))
        {
            return;
        }
        let mut props = ChestLikeProperties::default(chest);
        props.facing =
            WallTorchLikeProperties::from_state_id(world.get_block_state_id(head)).facing;
        replacement = Some((pattern.base, props.to_state_id(chest)));
        Some(stage)
    } else {
        None
    };
    spawn_pos.y = f64::from(pattern.base.0.y) + if copper.is_some() { 1.0 } else { 0.05 };
    let entity = Entity::new(world.clone(), spawn_pos, pattern.entity_type);
    let (actor, name): (Arc<dyn EntityBase>, &str) = if let Some(stage) = copper {
        let golem = CopperGolemEntity::new(entity);
        golem.set_weather_state(stage);
        (golem, "minecraft:copper_golem")
    } else if pattern.entity_type == &EntityType::SNOW_GOLEM {
        (SnowGolemEntity::new(entity), "minecraft:snow_golem")
    } else {
        let golem = IronGolemEntity::new(entity);
        golem.set_player_created(true);
        (golem, "minecraft:iron_golem")
    };
    if construct::assemble(world, &actor, &pattern.blocks, replacement, || {
        find_golem_pattern(world, head).is_some_and(|fresh| {
            fresh.entity_type == pattern.entity_type && fresh.blocks == pattern.blocks
        })
    }) {
        if copper.is_some() {
            world.play_sound(
                Sound::EntityCopperGolemSpawn,
                SoundCategory::Neutral,
                &spawn_pos,
            );
        }
        construct::award(world, actor.as_ref(), name, 5.0);
    }
}

pub struct CarvedPumpkinBlock;

impl BlockMetadata for CarvedPumpkinBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::JACK_O_LANTERN, BlockId::CARVED_PUMPKIN].into()
    }
}

impl BlockBehaviour for CarvedPumpkinBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut props = WallTorchLikeProperties::default(args.block);
        props.facing = args
            .player
            .living_entity
            .entity
            .get_horizontal_facing()
            .opposite();
        props.to_state_id(args.block)
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        if Block::from_state_id(args.old_state_id) == args.block {
            return;
        }
        if let Some(pattern) = find_golem_pattern(args.world, args.position) {
            spawn_golem(args.world, &pattern, args.position);
        }
    }
}

#[cfg(test)]
mod assembly;

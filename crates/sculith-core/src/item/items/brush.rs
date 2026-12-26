use std::any::Any;
use std::sync::Arc;

use crate::block::entities::brushable_block::BrushableBlockBlockEntity;
use crate::block::registry::BlockActionResult;
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use crate::entity::player::{ItemUseSnapshot, Player};
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::plugin::api::events::block::block_brush::BlockBrushEvent;
use crate::server::Server;
use crate::world::World;
use sculith_data::block_properties::SuspiciousSandLikeProperties;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockDirection, BlockId};
use sculith_util::Hand;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

pub struct BrushItem;

impl ItemMetadata for BrushItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::BRUSH.id])
    }
}
fn get_archaeology_loot(
    is_sand: bool,
    entity: Option<&dyn crate::block::entities::BlockEntity>,
    world: &World,
    player: Option<&Player>,
) -> ItemStack {
    if let Some(block_entity) = entity
        && let Some(brushable) = block_entity
            .as_any()
            .downcast_ref::<BrushableBlockBlockEntity>()
    {
        if let Ok(mut item_guard) = brushable.item.lock()
            && let Some(item) = item_guard.take()
            && !item.is_empty()
        {
            return item;
        }
        if let Ok(mut table_guard) = brushable.loot_table.lock()
            && let Some(loot_key) = table_guard.take()
        {
            if let Some(p) = player {
                p.trigger_advancement(
                    crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerGeneratesContainerLoot {
                        loot_table_id: loot_key.clone(),
                    },
                );
            }
            let seed = brushable.loot_table_seed.lock().map_or(0, |g| *g);
            let actual_seed = if seed == 0 { rand::random() } else { seed };
            let stripped = loot_key.strip_prefix("minecraft:").unwrap_or(&loot_key);
            if let Some(table) = world
                .get_loot_table(&loot_key)
                .or_else(|| world.get_loot_table(stripped))
            {
                let items = table.generate_loot_with_context(
                    actual_seed,
                    &crate::world::loot::LootContextParameters {
                        world: Some(world),
                        ..Default::default()
                    },
                );
                if let Some(first) = items.into_iter().next() {
                    return first;
                }
            }
        }
    }

    let loot_key = if is_sand {
        "minecraft:archaeology/desert_pyramid"
    } else {
        "minecraft:archaeology/trail_ruins_common"
    };

    if let Some(p) = player {
        p.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerGeneratesContainerLoot {
                loot_table_id: loot_key.to_string(),
            },
        );
    }

    if let Some(table) = world.get_loot_table(loot_key) {
        let items = table.generate_loot_with_context(
            rand::random(),
            &crate::world::loot::LootContextParameters {
                world: Some(world),
                ..Default::default()
            },
        );
        if let Some(first) = items.into_iter().next() {
            return first;
        }
    }

    ItemStack::new(1, &Item::SNORT_POTTERY_SHERD)
}

impl ItemBehaviour for BrushItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        let is_sand = block.id == BlockId::SUSPICIOUS_SAND;
        let is_gravel = block.id == BlockId::SUSPICIOUS_GRAVEL;
        let block_center = location.to_centered_f64();

        if !(is_sand || is_gravel) {
            world.play_sound(
                Sound::ItemBrushBrushingGeneric,
                SoundCategory::Blocks,
                &block_center,
            );
            player.living_entity.set_active_hand(
                sculith_util::Hand::Right,
                item.clone(),
                Self::USE_DURATION,
            );
            return BlockActionResult::Consume;
        }

        let Some(current_state_id) = world
            .get_block_state_id_if_loaded(&location)
            .filter(|s| s.to_block() == block)
        else {
            return BlockActionResult::Fail;
        };
        if !Self::can_brush(&world, server, player, location, item) {
            return BlockActionResult::Fail;
        }

        let mut props = SuspiciousSandLikeProperties::from_state_id(current_state_id);

        if props.dusted < 3 {
            props.dusted += 1;
            let next_stage_id = props.to_state_id(block);
            if !world.set_block_from_item(
                player,
                location,
                current_state_id,
                next_stage_id,
                BlockFlags::NOTIFY_ALL,
            ) {
                return BlockActionResult::Fail;
            }

            world.play_sound(
                if is_sand {
                    Sound::ItemBrushBrushingSand
                } else {
                    Sound::ItemBrushBrushingGravel
                },
                SoundCategory::Blocks,
                &block_center,
            );
        } else {
            // Keep a reference through block removal. Loot is consumed only
            // after this player wins the final brush stroke.
            let entity = world.get_block_entity(&location);
            let replacement = if is_sand {
                Block::SAND.default_state.id
            } else {
                Block::GRAVEL.default_state.id
            };
            if !world.set_block_from_item(
                player,
                location,
                current_state_id,
                replacement,
                BlockFlags::NOTIFY_ALL,
            ) {
                return BlockActionResult::Fail;
            }
            let loot_item = get_archaeology_loot(is_sand, entity.as_deref(), &world, Some(player));
            world.sync_world_event(
                WorldEvent::ParticlesAndSoundBrushBlockComplete,
                location,
                i32::from(current_state_id.as_u16()),
            );
            world.play_sound(
                if is_sand {
                    Sound::ItemBrushBrushingSandComplete
                } else {
                    Sound::ItemBrushBrushingGravelComplete
                },
                SoundCategory::Blocks,
                &block_center,
            );

            if !loot_item.is_empty() {
                let spawn_pos = Vector3::new(
                    f64::from(location.0.x) + 0.5,
                    f64::from(location.0.y) + 1.0,
                    f64::from(location.0.z) + 0.5,
                );
                let item_entity = Arc::new(ItemEntity::new(
                    Entity::new(world.clone(), spawn_pos, &EntityType::ITEM),
                    loot_item,
                ));
                world.spawn_entity(item_entity);
            }

            if player.gamemode.load() != sculith_util::GameMode::Creative {
                let _ = item.damage_item(1);
            }
        }

        player.living_entity.set_active_hand(
            sculith_util::Hand::Right,
            item.clone(),
            Self::USE_DURATION,
        );

        BlockActionResult::Consume
    }

    fn get_use_duration(&self) -> i32 {
        Self::USE_DURATION
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl BrushItem {
    pub const USE_DURATION: i32 = 200;

    fn can_brush(
        world: &Arc<World>,
        server: &Server,
        player: &Player,
        pos: BlockPos,
        item: &ItemStack,
    ) -> bool {
        if world.item_build_access(player, pos).is_none() {
            return false;
        }
        if !server.plugin_manager.has_handlers::<BlockBrushEvent>() {
            return true;
        }
        let current_player = || {
            world
                .get_player_by_uuid(player.gameprofile.id)
                .filter(|live| std::ptr::eq(live.as_ref(), player))
        };
        let (Some(actor), Some(server)) = (current_player(), world.server.upgrade()) else {
            return false;
        };
        let hands = [Hand::Right, Hand::Left].map(|hand| ItemUseSnapshot::new(player, hand));
        let mut event = BlockBrushEvent::new(pos, world.clone(), actor, item.clone());
        server.plugin_manager.fire_blocking(&server, &mut event);
        !event.cancelled
            && current_player().is_some()
            && hands.iter().all(|hand| hand.unchanged(player))
    }
}

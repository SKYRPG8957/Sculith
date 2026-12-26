use std::sync::Arc;

use crate::{
    block::{blocks::doors::door_companion, registry::BlockActionResult},
    entity::player::Player,
    world::{World, loot::LootContextParameters},
};
use sculith_data::{
    Block, BlockDirection, BlockStateId,
    block_properties::ChestLikeProperties,
    block_transformer::DropStrategy,
    data_component_impl::BlockTransformerImpl,
    game_event::GameEvent,
    item_stack::ItemStack,
    sound::SoundCategory,
    tag::{self, Taggable},
};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::{
    chunk::{BlockChange, BuildAccess},
    world::BlockFlags,
};

pub(super) struct Applied {
    pub other_chest: Option<BlockPos>,
}

fn other_half(position: BlockPos, state: BlockStateId) -> Option<BlockPos> {
    if state
        .to_block()
        .has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS)
    {
        return crate::block::blocks::chests::ChestLink::for_half(position, state)
            .map(|link| link.position);
    }
    door_companion(position, state)
}

/// The dispenser has no player. Player edits recheck both the expected state
/// and the column under the same locks as the write.
pub(super) fn apply(
    world: &Arc<World>,
    player: Option<&Player>,
    position: BlockPos,
    expected: BlockStateId,
    replacement: BlockStateId,
) -> Option<Applied> {
    let access = |p| {
        player.map_or(Some(BuildAccess::Unrestricted), |player| {
            world.item_build_access(player, p)
        })
    };
    let first = BlockChange {
        position,
        expected,
        replacement,
        access: access(position)?,
    };
    let Some(other) = other_half(position, expected) else {
        world.set_block_with_access_if(
            &position,
            replacement,
            BlockFlags::NOTIFY_ALL,
            first.access,
            |state| state == expected,
        )?;
        return Some(Applied { other_chest: None });
    };
    // A stale link must not change an unrelated block in a neighboring chunk.
    let block = expected.to_block();
    let companion = world.get_block_state_id_if_loaded(&other)?;
    if companion.to_block() != block || other_half(other, companion) != Some(position) {
        return None;
    }
    let chest = block.has_tag(&tag::Block::MINECRAFT_COPPER_CHESTS);
    if chest
        && ChestLikeProperties::from_state_id(expected).facing
            != ChestLikeProperties::from_state_id(companion).facing
    {
        return None;
    }
    let second = BlockChange {
        position: other,
        expected: companion,
        replacement: replacement.to_block().with_properties_of(block, companion),
        access: access(other)?,
    };
    if !world.level.try_change_block_pair([first, second]) {
        return None;
    }
    let flags = if chest {
        BlockFlags::NOTIFY_LISTENERS
    } else {
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE
    };
    world.on_block_state_set(&other, companion, second.replacement, flags);
    world.on_block_state_set(&position, expected, replacement, BlockFlags::NOTIFY_ALL);
    Some(Applied {
        other_chest: chest.then_some(other),
    })
}

pub(super) fn use_tool(
    item: &mut ItemStack,
    player: &Player,
    location: BlockPos,
    face: BlockDirection,
    block: &Block,
) -> BlockActionResult {
    let Some(transformer) = item
        .get_data_component::<BlockTransformerImpl>()
        .and_then(BlockTransformerImpl::get_transformer)
    else {
        return BlockActionResult::Pass;
    };
    let world = player.world();
    let Some(state) = world
        .get_block_state_id_if_loaded(&location)
        .filter(|s| s.to_block() == block)
    else {
        return BlockActionResult::Fail;
    };
    let get_block = |dx: i8, dy: i8, dz: i8| {
        if (dx, dy, dz) == (0, 0, 0) {
            return state.to_block();
        }
        world.get_block(&location.offset(Vector3::new(i32::from(dx), i32::from(dy), i32::from(dz))))
    };
    let Some(result) = transformer.transform(block, state, face, &get_block) else {
        return BlockActionResult::Pass;
    };
    let Some(changed) = apply(&world, Some(player), location, state, result.new_state_id) else {
        return BlockActionResult::Fail;
    };

    if let Some(sound) = result.entry.sound {
        world.play_sound(sound, SoundCategory::Blocks, &location.to_f64());
    }
    if let Some(particle) = result.entry.particle {
        world.sync_world_event(particle, location, 0);
        if let Some(other) = changed.other_chest {
            world.sync_world_event(particle, other, 0);
        }
    }
    world.emit_game_event(GameEvent::BlockChange.name(), location.to_f64());
    if let Some(loot_key) = result.entry.loot
        && let Some(table) = world.get_loot_table(loot_key)
    {
        let drops = table.generate_loot_with_context(
            rand::random::<i64>(),
            &LootContextParameters {
                world: Some(&world),
                ..Default::default()
            },
        );
        for stack in drops {
            if result.entry.drop_strategy == Some(DropStrategy::ClickedFace) {
                world.drop_stack_from_face(&location, face, stack);
            } else {
                world.drop_stack(&location, stack);
            }
        }
    }
    if player.gamemode.load() != GameMode::Creative {
        let _ = item.damage_item(i32::from(result.entry.item_damage_per_use));
    }
    BlockActionResult::Success
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::{ItemBehaviour, items::honeycomb::HoneyCombItem},
        world::BUILD_MARKER_BYPASS,
    };
    use sculith_data::{
        block_properties::{ChestType, HorizontalFacing},
        item::Item,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wax_is_spent_only_when_both_chest_columns_permit_it() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [player, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
        world
            .level
            .loaded_chunks
            .entry(sculith_util::math::vector2::Vector2::new(1, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(1, 0));
        let left = BlockPos::new(15, 99, 8);
        let right = BlockPos::new(16, 99, 8);
        let pair = [(left, ChestType::Left), (right, ChestType::Right)];
        let state = |side, block: &Block| {
            ChestLikeProperties {
                facing: HorizontalFacing::North,
                r#type: side,
                waterlogged: false,
            }
            .to_state_id(block)
        };
        for (pos, side) in pair {
            world.set_block_state(
                &pos,
                state(side, &Block::COPPER_CHEST),
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
            );
        }
        let mut stack = ItemStack::new(2, &Item::HONEYCOMB);
        for (marker, expected, count) in [
            (&Block::DENY, &Block::COPPER_CHEST, 2),
            (&Block::ALLOW, &Block::WAXED_COPPER_CHEST, 1),
        ] {
            world.set_block_state(
                &right.down(),
                marker.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            let result = HoneyCombItem.use_on_block(
                &mut stack,
                &player,
                left,
                BlockDirection::Up,
                Vector3::new(0.5, 1.0, 0.5),
                &Block::COPPER_CHEST,
                &server,
            );
            assert_eq!(result.consumes_action(), count == 1);
            assert_eq!(stack.item_count, count);
            for (pos, side) in pair {
                assert_eq!(world.get_block_state_id(&pos), state(side, expected));
            }
        }
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

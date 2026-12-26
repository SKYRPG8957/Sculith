use std::sync::Arc;

use sculith_data::block_properties::EndPortalFrameLikeProperties;
use sculith_data::{Block, BlockDirection, BlockStateId, world::WorldEvent};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::{chunk::BlockChange, world::BlockFlags};

use crate::{entity::player::Player, world::World};

pub struct EndPortal;

impl EndPortal {
    /// The last eye and all nine portal cells are one player action. Guard the
    /// other frames too, so two simultaneous insertions cannot both miss it.
    pub(crate) fn insert_eye(
        world: &Arc<World>,
        player: &Player,
        pos: BlockPos,
        expected: BlockStateId,
        replacement: BlockStateId,
    ) -> bool {
        if !Arc::ptr_eq(world, &player.world()) {
            return false;
        }
        let Some(access) = world.item_build_access(player, pos) else {
            return false;
        };
        let mut changes = Vec::with_capacity(10);
        changes.push(BlockChange {
            position: pos,
            expected,
            replacement,
            access,
        });
        let mut guards = Vec::with_capacity(11);
        let center = Self::get_mid_pos(world, pos, expected)
            .filter(|&mid| Self::would_complete(world, mid, pos, replacement, &mut guards));
        if let Some(mid) = center {
            for x in -1..=1 {
                for z in -1..=1 {
                    let position = mid.offset(Vector3::new(x, 0, z));
                    let Some(access) = world.item_build_access(player, position) else {
                        return false;
                    };
                    let Some(state) = world.get_block_state_id_if_loaded(&position) else {
                        return false;
                    };
                    changes.push(BlockChange {
                        position,
                        expected: state,
                        replacement: Block::END_PORTAL.default_state.id,
                        access,
                    });
                }
            }
        }
        if !world.level.try_change_block_group(&changes, &guards) {
            return false;
        }
        for change in changes {
            world.on_block_state_set(
                &change.position,
                change.expected,
                change.replacement,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
        world.update_neighbour_for_output_signal(&pos, &Block::END_PORTAL_FRAME);
        world.sync_world_event(WorldEvent::EndPortalFrameFill, pos, 0);
        if let Some(mid) = center {
            world.sync_global_world_event(WorldEvent::SoundEndPortalSpawn, mid, 0);
        }
        true
    }

    fn get_mid_pos(world: &World, pos: BlockPos, state: BlockStateId) -> Option<BlockPos> {
        let facing = EndPortalFrameLikeProperties::from_state_id(state).facing;
        let side = facing.rotate_clockwise().to_offset();
        let left = pos.offset_dir(side, 1);
        let right = pos.offset_dir(side, -1);
        let offset = match (
            world.get_block(&left) == &Block::END_PORTAL_FRAME,
            world.get_block(&right) == &Block::END_PORTAL_FRAME,
        ) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => -1,
            (false, false) => return None,
        };
        Some(
            pos.offset_dir(facing.to_offset(), 2)
                .offset_dir(side, offset),
        )
    }

    fn would_complete(
        world: &World,
        center: BlockPos,
        clicked: BlockPos,
        filled: BlockStateId,
        guards: &mut Vec<(BlockPos, BlockStateId)>,
    ) -> bool {
        for dir in BlockDirection::horizontal() {
            let middle = center.offset_dir(dir.to_offset(), 2);
            for distance in -1..=1 {
                let position = middle.offset_dir(dir.rotate_clockwise().to_offset(), distance);
                let state = if position == clicked {
                    filled
                } else {
                    let Some(other) = world.get_block_state_id_if_loaded(&position) else {
                        return false;
                    };
                    guards.push((position, other));
                    other
                };
                if state.to_block() != &Block::END_PORTAL_FRAME {
                    return false;
                }
                let properties = EndPortalFrameLikeProperties::from_state_id(state);
                if properties.facing != dir.to_facing().opposite() || !properties.eye {
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::{ItemBehaviour, items::ender_eye::EnderEyeItem},
        world::BUILD_MARKER_BYPASS,
    };
    use sculith_data::{item::Item, item_stack::ItemStack};
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn last_eye_respects_every_portal_cell_across_four_chunks() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [player, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
        for (x, z) in [(0, 1), (1, 0), (1, 1)] {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(x, z))
                .or_insert_with(|| ChunkData::empty_sync(x, z));
        }
        let center = BlockPos::new(16, 99, 16);
        let first = center.offset(Vector3::new(0, 0, -2));
        let last = center.offset(Vector3::new(-2, 0, 1));
        let corner = center.offset(Vector3::new(1, 0, 1));
        let frame = &Block::END_PORTAL_FRAME;
        let put = |pos: BlockPos, state: BlockStateId| {
            world.set_block_state(
                &pos,
                state,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
            );
        };
        for direction in BlockDirection::horizontal() {
            let middle = center.offset_dir(direction.to_offset(), 2);
            for offset in -1..=1 {
                let pos = middle.offset_dir(direction.rotate_clockwise().to_offset(), offset);
                let props = EndPortalFrameLikeProperties {
                    facing: direction.to_facing().opposite(),
                    eye: pos != last && pos != first,
                };
                put(pos, props.to_state_id(frame));
            }
        }
        put(center, Block::GOLD_BLOCK.default_state.id);
        put(center.down(), Block::DENY.default_state.id);
        let use_eye = |stack: &mut ItemStack, pos| {
            EnderEyeItem
                .use_on_block(
                    stack,
                    &player,
                    pos,
                    BlockDirection::Up,
                    Vector3::new(0.5, 1.0, 0.5),
                    frame,
                    &server,
                )
                .consumes_action()
        };
        let mut stack = ItemStack::new(3, &Item::ENDER_EYE);
        assert!(use_eye(&mut stack, first));
        assert_eq!(stack.item_count, 2);
        let empty_frame = world.get_block_state_id(&last);
        for protected in [center, corner, last] {
            put(protected.down(), Block::DENY.default_state.id);
            assert!(!use_eye(&mut stack, last));
            assert_eq!(stack.item_count, 2);
            assert_eq!(world.get_block_state_id(&last), empty_frame);
            assert_eq!(world.get_block(&center), &Block::GOLD_BLOCK);
            assert_eq!(world.get_block(&corner), &Block::AIR);
            put(protected.down(), Block::ALLOW.default_state.id);
        }
        assert!(use_eye(&mut stack, last));
        assert_eq!(stack.item_count, 1);
        assert!(EndPortalFrameLikeProperties::from_state_id(world.get_block_state_id(&last)).eye);
        for x in -1..=1 {
            for z in -1..=1 {
                assert_eq!(
                    world.get_block(&center.offset(Vector3::new(x, 0, z))),
                    &Block::END_PORTAL
                );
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

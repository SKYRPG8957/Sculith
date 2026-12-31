use std::sync::Arc;

use crate::block::{
    BlockBehaviour, CanPlaceAtArgs, GetStateForNeighborUpdateArgs, OnLandedUponArgs, OnPlaceArgs,
    OnScheduledTickArgs, PathComputationType, RandomTickArgs,
};
use crate::world::World;
use rand::RngExt;
use sculith_data::block_properties::FarmlandLikeProperties;
use sculith_data::tag;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockDirection, BlockState, BlockStateId};
use sculith_macros::sculith_block;
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::tick::TickPriority;
use sculith_world::world::BlockAccessor;
use sculith_world::world::BlockFlags;

type FarmlandProperties = FarmlandLikeProperties;

#[sculith_block("minecraft:farmland")]
pub struct FarmlandBlock;

impl BlockBehaviour for FarmlandBlock {
    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        if !can_place_at(args.world.as_ref(), args.position) {
            turn_to_dirt(args.world, args.position, args.block);
        }
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if !can_place_at(args.world, args.position) {
            return Block::DIRT.default_state.id;
        }
        args.block.default_state.id
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.direction == BlockDirection::Up && !can_place_at(args.world, args.position) {
            args.world
                .schedule_block_tick(args.block, *args.position, 1, TickPriority::Normal);
        }
        args.state_id
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_place_at(args.block_accessor, args.position)
    }

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        if let Some(living) = args.entity.get_living_entity() {
            let entity = args.entity.get_entity();
            let pos = entity.get_supporting_block_pos().unwrap_or_else(|| {
                let entity_pos = entity.pos.load();
                BlockPos(Vector3::new(
                    entity_pos.x.floor() as i32,
                    (entity_pos.y - 0.2).floor() as i32,
                    entity_pos.z.floor() as i32,
                ))
            });
            if args.world.get_block(&pos) == &Block::FARMLAND
                && rand::rng().random::<f32>() < args.fall_distance - 0.5
            {
                let can_trample = args.entity.get_player().map_or_else(
                    || args.world.level_info.load().game_rules.mob_griefing,
                    |player| !args.world.is_in_spawn_protection(player, &pos),
                );
                let dim = entity.entity_dimension.load();
                if can_trample && dim.width * dim.width * dim.height > 0.512 {
                    turn_to_dirt(args.world, &pos, args.block);
                }
            }
            living.handle_fall_damage(args.entity, args.fall_distance, 1.0);
        }
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let state_id = args.world.get_block_state_id(args.position);
        let mut props = FarmlandProperties::from_state_id(state_id);
        if args.world.is_raining_at(&args.position.up())
            || is_water_nearby(args.world, args.position)
        {
            if props.moisture < 7 {
                let mut new_moisture = 7;
                if let Some(server) = args.world.server.upgrade() {
                    let mut event =
                        crate::plugin::api::events::block::moisture_change::MoistureChangeEvent::new(
                            *args.position,
                            args.world.clone(),
                            new_moisture,
                        );
                    server.plugin_manager.fire_blocking(&server, &mut event);
                    if event.cancelled {
                        return;
                    }
                    new_moisture = event.new_moisture;
                }
                props.moisture = new_moisture.clamp(0, 7) as u8;
                args.world.set_block_state(
                    args.position,
                    props.to_state_id(args.block),
                    BlockFlags::NOTIFY_LISTENERS,
                );
            }
        } else if props.moisture == 0 {
            if !args
                .world
                .get_block(&args.position.up())
                .has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
            {
                turn_to_dirt(args.world, args.position, args.block);
            }
        } else {
            let mut new_moisture = (props.moisture as i32 - 1).clamp(0, 7);
            if let Some(server) = args.world.server.upgrade() {
                let mut event =
                    crate::plugin::api::events::block::moisture_change::MoistureChangeEvent::new(
                        *args.position,
                        args.world.clone(),
                        new_moisture,
                    );
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return;
                }
                new_moisture = event.new_moisture;
            }
            props.moisture = new_moisture.clamp(0, 7) as u8;
            args.world.set_block_state(
                args.position,
                props.to_state_id(args.block),
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}

/// Both paths and farmland gain one sixteenth of a block on conversion.
/// Only displace actors standing on the newly filled part of the voxel.
pub(super) fn turn_to_dirt(world: &Arc<World>, pos: &BlockPos, expected: &Block) {
    const RISE: f64 = 1.0 / 16.0;
    let dirt = Block::DIRT.default_state.id;
    if world
        .set_block_state_if(pos, dirt, BlockFlags::NOTIFY_ALL, |prior| {
            prior.to_block() == expected
        })
        .is_none()
        || world.get_block_state_id_if_loaded(pos) != Some(dirt)
    {
        return;
    }
    let mut strip = BoundingBox::from_block(pos);
    strip.min.y = strip.max.y - RISE;
    for actor in world.get_all_at_box(&strip) {
        let entity = actor.get_entity();
        let _access = entity.hold_actor_motion();
        if actor.is_spectator()
            || entity.is_removed()
            || entity.has_vehicle()
            || entity.no_physics.load(std::sync::atomic::Ordering::Relaxed)
            || !Arc::ptr_eq(&entity.world.load(), world)
        {
            continue;
        }
        let bounds = entity.bounding_box.load();
        if bounds.min.y < strip.min.y - 1.0e-7 || !bounds.intersects(&strip) {
            continue;
        }
        let mut target = entity.pos.load();
        target.y += strip.max.y - bounds.min.y;
        if let Some(player) = actor.get_player() {
            player.commit_teleport_position(target, entity.yaw.load(), entity.pitch.load());
        } else {
            entity.set_pos(target);
        }
    }
}

fn can_place_at(world: &dyn BlockAccessor, block_pos: &BlockPos) -> bool {
    let above_pos = block_pos.up();
    let state = world.get_block_state(&above_pos);
    !state.is_solid()
        || world
            .get_block(&above_pos)
            .has_tag(&tag::Block::MINECRAFT_MAINTAINS_FARMLAND)
}

fn is_water_nearby(world: &Arc<World>, block_pos: &BlockPos) -> bool {
    for dx in -4..=4 {
        for dy in 0..=1 {
            for dz in -4..=4 {
                let check_pos = block_pos.offset(Vector3 {
                    x: dx,
                    y: dy,
                    z: dz,
                });
                if world
                    .get_fluid(&check_pos)
                    .has_tag(&tag::Fluid::MINECRAFT_WATER)
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{Entity, ai::test_support::world, living::LivingEntity};
    use sculith_data::entity::EntityType;
    use sculith_world::chunk::ChunkData;

    #[tokio::test]
    async fn raising_paths_and_farmland_only_lifts_actors_on_the_old_surface() -> std::io::Result<()>
    {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = BlockPos::new(7, 64, 8);
        world
            .level
            .loaded_chunks
            .insert(pos.chunk_position(), ChunkData::empty_sync(0, 0));
        let at = |x, y| {
            let actor = Arc::new(LivingEntity::new(Entity::new(
                world.clone(),
                Vector3::new(x, y, 8.5),
                &EntityType::ZOMBIE,
            )));
            world.spawn_entity_non_save(actor.clone());
            actor
        };
        let actor = at(7.5, 64.9375);
        let air = at(7.5, 65.25);
        let side = at(8.75, 64.9375);
        for block in [&Block::FARMLAND, &Block::DIRT_PATH] {
            actor.entity.set_pos(Vector3::new(7.5, 64.9375, 8.5));
            world.set_block_state(&pos, block.default_state.id, BlockFlags::empty());
            turn_to_dirt(&world, &pos, block);
            assert_eq!(world.get_block(&pos), &Block::DIRT);
            assert_eq!(actor.entity.pos.load(), Vector3::new(7.5, 65.0, 8.5));
            assert_eq!(side.entity.pos.load(), Vector3::new(8.75, 64.9375, 8.5));
            assert_eq!(air.entity.pos.load(), Vector3::new(7.5, 65.25, 8.5));
        }
        world.set_block_state(&pos, Block::STONE.default_state.id, BlockFlags::empty());
        actor.entity.set_pos(Vector3::new(7.5, 64.9375, 8.5));
        turn_to_dirt(&world, &pos, &Block::FARMLAND);
        assert_eq!(world.get_block(&pos), &Block::STONE);
        assert_eq!(actor.entity.pos.load(), Vector3::new(7.5, 64.9375, 8.5));
        Ok(())
    }
}

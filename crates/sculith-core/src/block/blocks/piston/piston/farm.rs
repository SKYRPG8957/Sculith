use std::sync::{Arc, atomic::Ordering};

use sculith_data::{
    Block, BlockDirection, BlockState, BlockStateId,
    block_properties::{Axis, PaleOakWoodLikeProperties},
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::{block::BlockStateCodec, world::BlockFlags};

use super::{PistonBlock, PistonHandler, PistonProps, move_piston};
use crate::{
    block::entities::{BlockEntity, block_entity_from_nbt, piston::PistonBlockEntity},
    entity::{Entity, item::ItemEntity},
    net::bedrock::mixed_block_session,
    world::World,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn machine(run: impl FnOnce(&Arc<World>) -> TestResult) -> TestResult {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (_server, world, [_bedrock, java], client) = mixed_block_session(&directory).await;
    let result = run(&world);
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn place(world: &Arc<World>, pos: BlockPos, state: BlockStateId) {
    world.set_block_state(
        &pos,
        state,
        BlockFlags::FORCE_STATE
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
    assert_eq!(world.get_block_state_id(&pos), state);
}

fn across_grain() -> BlockStateId {
    let mut props = PaleOakWoodLikeProperties::default(&Block::OAK_LOG);
    props.axis = Axis::X;
    props.to_state_id(&Block::OAK_LOG)
}

fn moving(
    pos: BlockPos,
    state: BlockStateId,
    facing: BlockDirection,
    extending: bool,
) -> PistonBlockEntity {
    PistonBlockEntity {
        position: pos,
        pushed_block_state: BlockState::from_id(state),
        facing,
        current_progress: 0.0.into(),
        last_progress: 0.0.into(),
        extending,
        source: false,
    }
}

#[test]
fn piston_farm_keeps_payload_in_both_save_and_chunk_update() -> TestResult {
    let pos = BlockPos::new(2, 96, 1);
    let actor = moving(pos, across_grain(), BlockDirection::West, false);
    actor.current_progress.store(0.5);
    let mut disk = NbtCompound::new();
    actor.write_internal(&mut disk);
    let client = actor.chunk_data_nbt().ok_or("missing chunk actor")?;
    for nbt in [&disk, &client] {
        let state = nbt.get_compound("blockState").ok_or("lost cargo")?;
        assert_eq!(state.get_string("Name"), Some("minecraft:oak_log"));
        assert_eq!(
            state
                .get_compound("Properties")
                .and_then(|props| props.get_string("axis")),
            Some("x")
        );
        assert_eq!(nbt.get_byte("facing"), Some(4));
    }
    let restored = block_entity_from_nbt(&disk).ok_or("missing saved actor")?;
    let piston = restored
        .as_any()
        .downcast_ref::<PistonBlockEntity>()
        .ok_or("wrong actor")?;
    assert_eq!(piston.position, pos);
    assert_eq!(piston.pushed_block_state.id, across_grain());
    assert_eq!(piston.facing, BlockDirection::West);
    assert!(!piston.extending && !piston.source);
    assert!((piston.current_progress.load() - 0.5).abs() < f32::EPSILON);
    assert!((piston.last_progress.load() - 0.5).abs() < f32::EPSILON);
    Ok(())
}

#[test]
fn piston_farm_handles_external_states_and_invalid_progress() {
    let pos = BlockPos::new(1, 2, 3);
    let mut nbt = NbtCompound::new();
    nbt.put_compound("blockState", BlockStateCodec::state_to_nbt(across_grain()));
    nbt.put_int("facing", 5);
    nbt.put_bool("extending", true);
    for progress in [f32::NAN, f32::INFINITY, -1.0, 3.0] {
        nbt.put_float("progress", progress);
        let piston = PistonBlockEntity::from_nbt(&nbt, pos);
        assert_eq!(piston.pushed_block_state.id, across_grain());
        assert_eq!(piston.facing, BlockDirection::East);
        assert!(piston.extending);
        assert!((0.0..=1.0).contains(&piston.current_progress.load()));
    }
    for block in [&Block::MOVING_PISTON, &Block::CHEST] {
        nbt.put_compound(
            "blockState",
            BlockStateCodec::state_to_nbt(block.default_state.id),
        );
        assert!(
            PistonBlockEntity::from_nbt(&nbt, pos)
                .pushed_block_state
                .is_air()
        );
    }
}

fn resume_mid_stroke(world: &Arc<World>, pos: BlockPos) -> TestResult {
    world
        .get_block_entity(&pos)
        .ok_or("missing moving block")?
        .tick(world);
    let snapshot = world
        .get_block_entity_nbt(&pos)
        .ok_or("missing motion snapshot")?;
    world.remove_block_entity(&pos);
    world.add_block_entity_nbt(pos, &snapshot);
    let restored = world
        .get_block_entity(&pos)
        .ok_or("missing restored motion")?;
    restored.tick(world);
    assert_eq!(world.get_block(&pos), &Block::MOVING_PISTON);
    restored.tick(world);
    assert!(world.get_block_entity(&pos).is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piston_farm_extends_and_pulls_a_branched_machine_across_reload() -> TestResult {
    machine(|world| {
        let base = BlockPos::new(3, 96, 3);
        let facing = BlockDirection::East;
        let piston = &Block::STICKY_PISTON;
        let mut props = PistonProps::default(piston);
        props.facing = facing.to_facing();
        place(world, base, props.to_state_id(piston));
        let root = base.east();
        let side = root.south();
        let payload = side.up();
        let excluded = side.south();
        place(world, root, Block::SLIME_BLOCK.default_state.id);
        place(world, side, Block::SLIME_BLOCK.default_state.id);
        place(world, payload, across_grain());
        place(world, excluded, Block::HONEY_BLOCK.default_state.id);
        place(world, base.west(), Block::REDSTONE_BLOCK.default_state.id);
        assert!(PistonBlock::handle_synced_block_event(
            piston,
            world,
            &base,
            0,
            facing.to_index()
        ));
        assert_eq!(world.get_block(&payload), &Block::AIR);
        for pos in [payload.east(), side.east(), root.east(), root] {
            resume_mid_stroke(world, pos)?;
        }
        assert_eq!(world.get_block(&root), &Block::PISTON_HEAD);
        assert_eq!(world.get_block(&excluded), &Block::HONEY_BLOCK);
        assert_eq!(world.get_block_state_id(&payload.east()), across_grain());

        place(world, base.west(), Block::AIR.default_state.id);
        assert!(PistonBlock::handle_synced_block_event(
            piston,
            world,
            &base,
            1,
            facing.to_index()
        ));
        for pos in [payload, side, root, base] {
            resume_mid_stroke(world, pos)?;
        }
        assert_eq!(world.get_block(&base), piston);
        assert_eq!(world.get_block(&root), &Block::SLIME_BLOCK);
        assert_eq!(world.get_block(&side), &Block::SLIME_BLOCK);
        assert_eq!(world.get_block(&excluded), &Block::HONEY_BLOCK);
        assert_eq!(world.get_block_state_id(&payload), across_grain());
        assert_eq!(world.get_block(&payload.east()), &Block::AIR);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piston_farm_checks_every_honey_branch_before_moving_any_block() -> TestResult {
    machine(|world| {
        let base = BlockPos::new(5, 99, 1);
        let sticky = Block::HONEY_BLOCK.default_state.id;
        for z in 1..=12 {
            place(world, BlockPos::new(6, 99, z), sticky);
        }
        let mut plan = PistonHandler::new(world, base, BlockDirection::East, true);
        assert!(plan.calculate_push());
        assert_eq!(plan.moved_blocks.len(), 12);
        for z in 1..=12 {
            assert!(plan.moved_blocks.contains(&BlockPos::new(6, 99, z)));
        }
        let last = BlockPos::new(6, 99, 12);
        place(world, last.up(), Block::GOLD_BLOCK.default_state.id);
        assert!(!plan.calculate_push());
        place(world, last.up(), Block::AIR.default_state.id);
        place(world, last.east(), Block::OBSIDIAN.default_state.id);
        assert!(!move_piston(
            world,
            BlockDirection::East,
            &base,
            true,
            false
        ));
        for z in 1..=12 {
            assert_eq!(world.get_block_state_id(&BlockPos::new(6, 99, z)), sticky);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piston_farm_rejects_a_stroke_past_the_world_or_loaded_chunk() -> TestResult {
    machine(|world| {
        let edge = BlockPos::new(15, 110, 5);
        let top = BlockPos::new(5, world.get_top_y(), 5);
        let bottom = BlockPos::new(5, world.get_bottom_y(), 5);
        for (pos, direction) in [
            (edge, BlockDirection::East),
            (top, BlockDirection::Up),
            (bottom, BlockDirection::Down),
        ] {
            place(world, pos, Block::GOLD_BLOCK.default_state.id);
            let base = pos.offset(direction.opposite().to_offset());
            assert!(!PistonHandler::new(world, base, direction, true).calculate_push());
            assert_eq!(world.get_block(&pos), &Block::GOLD_BLOCK);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piston_farm_slime_launches_drops_only_on_the_motion_axis() -> TestResult {
    machine(|world| {
        let velocity = Vector3::new(0.125, 0.25, -0.125);
        for (z, block, no_physics) in [
            (3, &Block::SLIME_BLOCK, false),
            (7, &Block::STONE, false),
            (11, &Block::SLIME_BLOCK, true),
        ] {
            let pos = BlockPos::new(6, 110, z);
            let start = Vector3::new(6.5, 110.0, f64::from(z) + 0.5);
            let item = Arc::new(ItemEntity::new_with_velocity(
                Entity::new(world.clone(), start, &EntityType::ITEM),
                ItemStack::new(1, &Item::STICK),
                velocity,
                0,
            ));
            let entity = item.get_entity();
            entity.no_physics.store(no_physics, Ordering::Relaxed);
            assert!(world.spawn_entity(item.clone()));
            moving(pos, block.default_state.id, BlockDirection::Up, true).tick(world);
            let expected = if !no_physics && block == &Block::SLIME_BLOCK {
                Vector3::new(velocity.x, 1.0, velocity.z)
            } else {
                velocity
            };
            assert_eq!(entity.velocity.load(), expected);
            assert_eq!(entity.pos.load().y > start.y, !no_physics);
        }
        Ok(())
    })
    .await
}

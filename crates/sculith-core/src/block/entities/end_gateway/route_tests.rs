use super::{BlockEntity, EndGatewayBlockEntity};
use crate::entity::ai::test_support::world_in_dimension;
use crate::world::World;
use sculith_data::{Block, dimension::Dimension};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{Arc, PoisonError};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn column(world: &World, x: i32, z: i32) {
    world
        .level
        .loaded_chunks
        .entry(Vector2::new(x, z))
        .or_insert_with(|| ChunkData::empty_sync(x, z));
}

fn fit(world: &World, x: i32, z: i32) {
    for cx in x - 2..=x + 2 {
        for cz in z - 2..=z + 2 {
            column(world, cx, cz);
        }
    }
}

const ENTRY: BlockPos = BlockPos::new(96, 75, 0);

#[tokio::test]
async fn end_route_waits_for_real_terrain_then_builds_one_return_portal() -> TestResult {
    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    let source = Arc::new(EndGatewayBlockEntity::new(ENTRY));
    fit(&world, 6, 0);
    world.set_block_state(
        &ENTRY,
        Block::END_GATEWAY.default_state.id,
        BlockFlags::NOTIFY_LISTENERS,
    );
    world.add_block_entity(source.clone());
    assert!(source.get_portal_position(&world, ENTRY).is_none());
    assert!(
        source
            .exit_portal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    );
    // The tentative point is (1024,0). One step inwards is empty. The first
    // non-empty column outwards contains an actual island, above fallback y=75.
    fit(&world, 64, 0);
    for x in 1028..=1031 {
        for z in 3..=6 {
            world.set_block_state(
                &BlockPos::new(x, 83, z),
                Block::END_STONE.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
        }
    }
    let landing = source
        .get_portal_position(&world, ENTRY)
        .ok_or("no destination")?;
    assert_eq!(landing.y, 84.0);
    assert!((1028.0..1032.0).contains(&landing.x) && (3.0..7.0).contains(&landing.z));
    let dest = source
        .exit_portal
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ok_or("missing return portal")?;
    assert_eq!(dest.0.y, 93);
    assert_eq!(world.get_block(&dest), &Block::END_GATEWAY);
    let be = world
        .get_block_entity(&dest)
        .ok_or("return portal has no block entity")?;
    let back = be
        .as_any()
        .downcast_ref::<EndGatewayBlockEntity>()
        .ok_or("wrong return block entity")?;
    assert_eq!(
        *back
            .exit_portal
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        Some(ENTRY)
    );
    world.set_block_state(
        &BlockPos::new(95, 60, 0),
        Block::END_STONE.default_state.id,
        BlockFlags::NOTIFY_LISTENERS,
    );
    let home = back
        .get_portal_position(&world, dest)
        .ok_or("no way home")?;
    assert_eq!(home, Vector3::new(95.5, 61.0, 0.5));
    let mut nbt = NbtCompound::new();
    source.write_nbt(&mut nbt);
    let reloaded = EndGatewayBlockEntity::from_nbt(&nbt, ENTRY);
    assert_eq!(reloaded.get_portal_position(&world, ENTRY), Some(landing));
    drop(reloaded);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn end_route_never_teleports_into_an_unloaded_exact_destination() -> TestResult {
    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    let gate = EndGatewayBlockEntity::new(ENTRY);
    let destination = BlockPos::new(-1025, 58, 36);
    gate.set_exit_position(destination, true);
    assert_eq!(gate.get_portal_position(&world, ENTRY), None);
    column(&world, -65, 2);
    assert_eq!(
        gate.get_portal_position(&world, ENTRY),
        Some(Vector3::new(-1024.5, 58.0, 36.5))
    );
    gate.set_exit_position(BlockPos::new(i32::MIN, 58, 36), true);
    assert_eq!(gate.get_portal_position(&world, ENTRY), None);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn end_route_does_not_consume_an_unbuilt_gateway() -> TestResult {
    let root = tempfile::tempdir()?;
    let world = world_in_dimension(&root, Dimension::THE_END.clone());
    {
        let mut fight = world
            .dragon_fight
            .as_ref()
            .ok_or("no End fight")?
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        fight.gateways = vec![0];
        fight.spawn_new_gateway(&world);
        assert_eq!(fight.gateways, [0]);
        fit(&world, 6, 0);
        fight.spawn_new_gateway(&world);
        assert!(fight.gateways.is_empty());
        assert_eq!(world.get_block(&ENTRY), &Block::END_GATEWAY);
        assert!(
            world
                .get_block_entity(&ENTRY)
                .is_some_and(|be| be.as_any().is::<EndGatewayBlockEntity>())
        );
    };
    world.level.shutdown().await;
    Ok(())
}

use super::{NetherPortal, PortalType, SourcePortalInfo, TeleportTransition, World, poi};
use crate::entity::Entity;
use crate::entity::ai::test_support::{world, world_in_dimension};
use sculith_data::Block;
use sculith_data::block_properties::HorizontalAxis;
use sculith_data::dimension::Dimension;
use sculith_data::entity::EntityType;
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::chunk::{ChunkData, ChunkSections};
use sculith_world::world::BlockFlags;
use std::sync::Arc;

fn preload(world: &World, center: BlockPos) {
    for column in NetherPortal::creation_chunks(center) {
        world.level.loaded_chunks.entry(column).or_insert_with(|| {
            let mut chunk = ChunkData::empty(column.x, column.y);
            let sections = (world.dimension.height / 16) as usize;
            chunk.section = ChunkSections::new(sections, world.min_y);
            Arc::new(chunk)
        });
    }
}

const fn corner(axis: HorizontalAxis, along: i32, across: i32) -> BlockPos {
    match axis {
        HorizontalAxis::X => BlockPos::new(along, 80, across),
        HorizontalAxis::Z => BlockPos::new(across, 80, along),
    }
}

fn strip(world: &Arc<World>, axis: HorizontalAxis, along: i32, across: i32) {
    for column in along - 1..=along + 2 {
        let floor = corner(axis, column, across).down();
        world.set_block_state(&floor, Block::STONE.default_state.id, BlockFlags::empty());
    }
}

fn platform(world: &Arc<World>, axis: HorizontalAxis, along: i32, across: i32) {
    preload(world, corner(axis, along, across));
    for row in across - 1..=across + 1 {
        strip(world, axis, along, row);
    }
}

fn entry(world: &World, position: Vector3<f64>) -> Result<SourcePortalInfo, &'static str> {
    let pos = BlockPos::floored_v(position);
    let portal = [HorizontalAxis::X, HorizontalAxis::Z]
        .into_iter()
        .find_map(|axis| NetherPortal::get_on_axis(world, &pos, axis))
        .filter(NetherPortal::was_already_valid)
        .ok_or("traveler is outside a complete portal")?;
    Ok(SourcePortalInfo {
        lower_corner: portal.lower_corner(),
        axis: portal.axis(),
        width: portal.width(),
        height: portal.height(),
    })
}

async fn cross(
    from: &Arc<World>,
    to: &Arc<World>,
    pos: Vector3<f64>,
    yaw: f32,
    source: &SourcePortalInfo,
) -> Result<TeleportTransition, &'static str> {
    let traveler = Entity::new(from.clone(), pos, &EntityType::PLAYER);
    traveler.yaw.store(yaw);
    let transition = PortalType::Nether
        .get_portal_destination(from, to.clone(), &traveler, Some(source))
        .await
        .ok_or("no portal destination")?;
    assert!(Arc::ptr_eq(&transition.new_world, to));
    Ok(transition)
}

async fn round_trip(
    home: &Arc<World>,
    away: &Arc<World>,
    axis: HorizontalAxis,
    start: BlockPos,
    (along, across): (f64, f64),
    expected: (BlockPos, HorizontalAxis),
) -> Result<(), &'static str> {
    preload(home, start);
    NetherPortal::build_portal_frame(home, start, axis, false);
    let (x, z) = match axis {
        HorizontalAxis::X => (along, across),
        HorizontalAxis::Z => (across, along),
    };
    let pos = start.0.to_f64().add_raw(x, 0.125, z);
    let source = entry(home, pos)?;
    let out = cross(home, away, pos, 35.0, &source).await?;
    let landing = entry(away, out.position)?;
    assert_eq!((landing.lower_corner, landing.axis), expected);

    // Query with the exact returned position, including both fractional offsets.
    // A missing source would otherwise attempt to create a second portal on return.
    let scale = away.dimension.coordinate_scale / home.dimension.coordinate_scale;
    let exit = out.position;
    let target = BlockPos::floored(exit.x * scale, exit.y, exit.z * scale);
    let radius = if home.dimension.has_ceiling { 16 } else { 128 };
    let pois = home
        .portal_poi
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_in_square(target, radius, Some(poi::POI_TYPE_NETHER_PORTAL));
    assert!(!pois.is_empty(), "source {start:?} outside {target:?}");
    let yaw = out.yaw.ok_or("missing outbound yaw")?;
    let back = cross(away, home, out.position, yaw, &landing).await?;
    assert_eq!(entry(home, back.position)?.lower_corner, start);
    assert!(back.position.squared_distance_to_vec(&pos) < 1.0e-12);
    assert_eq!(back.yaw, Some(35.0));
    Ok(())
}

#[tokio::test]
async fn sixteen_nether_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let overworld = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    for axis in [HorizontalAxis::X, HorizontalAxis::Z] {
        // Each case has a separate pair of sites. At +16 only the second
        // source column is reachable. At -16 only the first is reachable.
        for (base, remainder, offset, site, expected) in [
            (-256, 2, 0.375, 16, (16, 0)),
            (-192, 3, 0.375, -16, (-16, 0)),
            (-128, 7, 0.375, -16, (-1, 0)),
            (-64, 0, 1.625, 16, (12, 12)),
            (0, 0, 1.625, 15, (-1, 0)),
        ] {
            let start = corner(axis, base * 8 + remainder, -4094);
            preload(&nether, corner(axis, base, -512));
            platform(&nether, axis, base + site, -512);
            if expected.1 != 0 {
                // A farther safe platform beats the nearer one beyond return range.
                platform(&nether, axis, base + 12, -500);
            }
            if site == 15 {
                // Another possible site is just in range at +16 across the
                // portal. The obstacle would push the actual exit 0.5 farther.
                strip(&nether, axis, base, -496);
                let wall = corner(axis, base + 1, -497);
                nether.set_block_state(&wall, Block::STONE.default_state.id, BlockFlags::empty());
            }
            let exit = (corner(axis, base + expected.0, -512 + expected.1), axis);
            round_trip(&overworld, &nether, axis, start, (offset, 0.25), exit).await?;
        }

        // The middle of the landing strip misses by six blocks. Its inside
        // shoulder remains in range, so it takes precedence over a fallback.
        let start = corner(axis, 512, -4096);
        preload(&nether, corner(axis, 64, -512));
        platform(&nether, axis, 64, -496);
        let exit = (corner(axis, 64, -497), axis);
        round_trip(&overworld, &nether, axis, start, (0.625, 0.75), exit).await?;

        // An existing, rotated portal wins over a closer empty building site.
        let rotated = match axis {
            HorizontalAxis::X => HorizontalAxis::Z,
            HorizontalAxis::Z => HorizontalAxis::X,
        };
        let start = corner(axis, 1024, -4096);
        platform(&nether, axis, 128, -512);
        let exit = corner(axis, 133, -512);
        NetherPortal::build_portal_frame(&nether, exit, rotated, false);
        let expected = (exit, rotated);
        round_trip(&overworld, &nether, axis, start, (1.625, 0.375), expected).await?;

        // Also exercise creation in the Overworld and the 16-block lookup back.
        let start = corner(axis, 192, -512);
        preload(&overworld, corner(axis, 1541, -4093));
        platform(&overworld, axis, 1557, -4093);
        let exit = (corner(axis, 1557, -4093), axis);
        round_trip(&nether, &overworld, axis, start, (0.625, 0.375), exit).await?;
    }
    nether.level.shutdown().await;
    overworld.level.shutdown().await;
    Ok(())
}

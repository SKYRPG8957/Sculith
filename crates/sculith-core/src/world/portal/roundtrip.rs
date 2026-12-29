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
use std::time::Duration;
use tokio::time::timeout;

pub(super) fn preload(world: &World, center: BlockPos) {
    // Use the same empty terrain for creation and for checking both portal
    // columns on the return trip. A far frame post can lie outside the former.
    let search = NetherPortal::search_columns(&[center, center.east(), center.south()]);
    for column in NetherPortal::creation_chunks(center).chain(search) {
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
    // A player touching either face can have their center outside the portal.
    let player = &EntityType::PLAYER;
    let bounds = Entity::make_bounding_box(player, position, &Entity::type_dimensions(player));
    let portal = BlockPos::iterate(bounds.min_block_pos(), bounds.max_block_pos())
        .filter(|pos| world.get_block(pos) == &Block::NETHER_PORTAL)
        .find_map(|pos| {
            [HorizontalAxis::X, HorizontalAxis::Z]
                .into_iter()
                .find_map(|axis| NetherPortal::get_on_axis(world, &pos, axis))
                .filter(NetherPortal::was_already_valid)
        })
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
    let (transition, rotation) = timeout(
        Duration::from_secs(10),
        PortalType::Nether.resolve_portal(from, to.clone(), &traveler, Some(source), pos),
    )
    .await
    .map_err(|_| "timed out resolving a preloaded portal")?
    .ok_or("no portal destination")?;
    let landing = entry(to, transition.position)?;
    let expected = match (source.axis, landing.axis) {
        (HorizontalAxis::X, HorizontalAxis::Z) => 90.0,
        (HorizontalAxis::Z, HorizontalAxis::X) => -90.0,
        _ => 0.0,
    };
    assert_eq!(rotation, expected);
    assert_eq!(transition.yaw, Some(yaw + expected));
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
    let reenter = |along, across| {
        let (x, z) = match landing.axis {
            HorizontalAxis::X => (along, across),
            HorizontalAxis::Z => (across, along),
        };
        landing.lower_corner.0.to_f64().add_raw(x, 0.0, z)
    };
    let scale = away.dimension.coordinate_scale / home.dimension.coordinate_scale;
    let radius = if home.dimension.has_ceiling { 16 } else { 128 };
    let yaw = out.yaw.ok_or("missing outbound yaw")?;
    for exit in [
        out.position,
        reenter(0.5, 0.25),
        reenter(1.625, 0.5),
        reenter(0.3125, -0.25),
        reenter(1.6875, 1.25),
    ] {
        let contact = entry(away, exit)?;
        assert_eq!(contact.lower_corner, landing.lower_corner);
        // A miss would create a second portal instead of finding the source.
        let target = BlockPos::floored(exit.x * scale, exit.y, exit.z * scale);
        let pois = home
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_in_square(target, radius, Some(poi::POI_TYPE_NETHER_PORTAL));
        assert!(!pois.is_empty(), "source {start:?} outside {target:?}");
        let back = cross(away, home, exit, yaw, &contact).await?;
        assert_eq!(entry(home, back.position)?.lower_corner, start);
        if exit == out.position {
            assert!(back.position.squared_distance_to_vec(&pos) < 1.0e-12);
        }
        assert_eq!(back.yaw, Some(35.0));
    }
    assert_eq!((landing.lower_corner, landing.axis), expected);
    Ok(())
}

#[tokio::test]
async fn first_end_arrival_builds_both_halves_of_the_platform()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let home = world(&folder);
    let end = world_in_dimension(&folder, Dimension::THE_END);
    let traveler = Entity::new(home.clone(), Vector3::new(0.5, 65.0, 0.5), &EntityType::PIG);
    // The bare AI test world has no generator callbacks. This arrival must
    // exercise cold generation, including the chunk north of z=0.
    let portal: Arc<dyn sculith_world::world::WorldPortalExt> =
        Arc::new(crate::world::WorldPortal(end.clone()));
    end.level.world_portal.store(Arc::new(Some(portal)));
    let arrival = timeout(
        Duration::from_secs(60),
        PortalType::End.get_portal_destination(&home, end.clone(), &traveler, None),
    )
    .await;
    end.level.world_portal.store(Arc::new(None));
    let transition = arrival?.ok_or("missing end arrival")?;
    assert!(Arc::ptr_eq(&transition.new_world, &end));
    for x in 98..=102 {
        for z in -2..=2 {
            let floor = BlockPos::new(x, 48, z);
            assert_eq!(end.get_block(&floor), &Block::OBSIDIAN, "{floor:?}");
            for y in 49..52 {
                assert_eq!(end.get_block(&BlockPos::new(x, y, z)), &Block::AIR);
            }
        }
    }
    end.level.shutdown().await;
    home.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn partial_charge_follows_the_current_frame_and_destination()
-> Result<(), Box<dyn std::error::Error>> {
    use super::PortalProcessor;

    let folder = tempfile::tempdir()?;
    let home = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    let end = world_in_dimension(&folder, Dimension::THE_END);
    let first = BlockPos::new(-2, 80, 2);
    let second = BlockPos::new(3, 80, 5);
    preload(&home, first);
    NetherPortal::build_portal_frame(&home, first, HorizontalAxis::X, false);
    NetherPortal::build_portal_frame(&home, second, HorizontalAxis::Z, false);
    let mut active = None;
    PortalProcessor::record_contact(&mut active, &home, first, first.0.to_f64(), nether.clone());
    let charge = active.as_mut().ok_or("missing first charge")?;
    let source = charge.source_portal.as_ref().ok_or("missing first frame")?;
    assert_eq!(source.lower_corner, first);
    assert!(source.contains(first.up()));
    assert!(!source.contains(second));
    charge.portal_time = 67;
    charge.decay_tick();
    PortalProcessor::record_contact(
        &mut active,
        &home,
        second.up(),
        second.up().0.to_f64(),
        nether.clone(),
    );
    let charge = active.as_ref().ok_or("missing second charge")?;
    assert_eq!(charge.portal_time, 63);
    let source = charge
        .source_portal
        .as_ref()
        .ok_or("missing second frame")?;
    assert_eq!(source.lower_corner, second);
    assert_eq!(source.axis, HorizontalAxis::Z);
    PortalProcessor::record_contact(&mut active, &home, first, first.0.to_f64(), end.clone());
    let charge = active.as_ref().ok_or("missing end contact")?;
    assert!(charge.portal_type == PortalType::End);
    assert!(Arc::ptr_eq(&charge.destination_world, &end));
    assert_eq!(charge.portal_time, 0);
    assert!(charge.source_portal.is_none());
    end.level.shutdown().await;
    nether.level.shutdown().await;
    home.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sixteen_nether_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let overworld = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    for axis in [HorizontalAxis::X, HorizontalAxis::Z] {
        // In the first case, -239.625 scales to -1917, just in reach of
        // -2045. Re-entering at -239.5 would miss by one block.
        for (base, remainder, offset, site, expected) in [
            (-256, 2, 0.375, 16, (-1, 0)),
            (-192, 3, 0.375, -16, (-1, 0)),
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

        // The inside shoulder is in range on arrival. Touching its outer
        // face with the player's center 0.25 blocks beyond it would miss.
        let start = corner(axis, 512, -4096);
        preload(&nether, corner(axis, 64, -512));
        platform(&nether, axis, 64, -496);
        let exit = (corner(axis, 63, -512), axis);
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

#[tokio::test]
async fn reachable_strip_beats_a_platform_with_an_unreachable_outer_face()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let overworld = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    let dimensions = Entity::type_dimensions(&EntityType::PLAYER);
    for axis in [HorizontalAxis::X, HorizontalAxis::Z] {
        let (along, across) = (32, -64);
        let start = corner(axis, along * 8, across * 8);
        let target = corner(axis, along, across);
        preload(&nether, target);
        platform(&nether, axis, along, across + 15);
        strip(&nether, axis, along - 3, across - 4);

        // Both access strips are clear at the wider site. Its center scales
        // back 124 blocks from home, but touching the far face reaches 130.
        assert_eq!(
            NetherPortal::find_safe_location(&nether, target, axis),
            Some((corner(axis, along, across + 15), axis, false))
        );
        let source = super::PortalSearchResult::new_frame(start, axis);
        let strip_exit = corner(axis, along - 3, across - 4);
        assert_eq!(
            NetherPortal::find_exit_location(
                &nether,
                target,
                &overworld,
                Some(&source),
                Vector3::new(0.5, 0.0, 0.0),
                &dimensions,
            ),
            Some((strip_exit, axis, false))
        );
        round_trip(
            &overworld,
            &nether,
            axis,
            start,
            (1.0, 0.5),
            (strip_exit, axis),
        )
        .await?;
    }
    nether.level.shutdown().await;
    overworld.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reachable_edge_sites_still_beat_a_fallback() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let overworld = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    for axis in [HorizontalAxis::X, HorizontalAxis::Z] {
        // Shifting the source by one block keeps the first column reachable
        // even at the leftmost re-entry position.
        let start = corner(axis, -1534, -4094);
        preload(&nether, corner(axis, -192, -512));
        platform(&nether, axis, -208, -512);
        let exit = (corner(axis, -208, -512), axis);
        round_trip(&overworld, &nether, axis, start, (0.375, 0.25), exit).await?;

        // The middle still misses, but the inside shoulder is just in range
        // even when the player touches the portal from the far side.
        let start = corner(axis, 512, -4094);
        preload(&nether, corner(axis, 64, -512));
        platform(&nether, axis, 64, -496);
        let exit = (corner(axis, 64, -497), axis);
        round_trip(&overworld, &nether, axis, start, (0.625, 0.75), exit).await?;
    }
    nether.level.shutdown().await;
    overworld.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn existing_portals_still_use_distance() -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let overworld = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    let axis = HorizontalAxis::X;
    let start = corner(axis, -2046, -4094);
    let closer = corner(axis, -1920, -4094);
    let exit = corner(axis, -240, -512);
    for (level, pos) in [(&overworld, start), (&overworld, closer), (&nether, exit)] {
        preload(level, pos);
        NetherPortal::build_portal_frame(level, pos, axis, false);
    }

    // An existing portal at +16 wins even though we would not build one
    // there. The reverse target (-1917, -4094) can see both home portals.
    let pos = start.0.to_f64().add_raw(0.375, 0.0, 0.25);
    let source = entry(&overworld, pos)?;
    let out = cross(&overworld, &nether, pos, 35.0, &source).await?;
    let landing = entry(&nether, out.position)?;
    assert_eq!(landing.lower_corner, exit);
    let back = cross(&nether, &overworld, out.position, 35.0, &landing).await?;
    assert_eq!(entry(&overworld, back.position)?.lower_corner, closer);
    nether.level.shutdown().await;
    overworld.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn simultaneous_arrivals_reuse_the_first_completed_frame()
-> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let home = world(&folder);
    let nether = world_in_dimension(&folder, Dimension::THE_NETHER);
    for x in [6, 12] {
        platform(&nether, HorizontalAxis::X, x, 8);
    }
    preload(&nether, BlockPos::new(24, 80, 8));
    let traveler = |x| {
        Entity::new(
            home.clone(),
            Vector3::new(x, 80.0, 64.5),
            &EntityType::PLAYER,
        )
    };
    let first = traveler(48.5);
    let second = traveler(96.5);
    let builder = nether.portal_creation.lock().await;
    let portal = PortalType::Nether;
    let left = portal.get_portal_destination(&home, nether.clone(), &first, None);
    let right = portal.get_portal_destination(&home, nether.clone(), &second, None);
    tokio::pin!(left, right);
    // Both tasks see an empty POI list and finish preparing their own sites.
    assert!(futures::poll!(&mut left).is_pending());
    assert!(futures::poll!(&mut right).is_pending());
    drop(builder);
    let arrivals = async { tokio::join!(left, right) };
    let (a, b) = timeout(Duration::from_secs(10), arrivals).await?;
    let a = entry(&nether, a.ok_or("missing first portal")?.position)?;
    let b = entry(&nether, b.ok_or("missing second portal")?.position)?;
    assert_eq!(a.lower_corner, b.lower_corner);
    let blocks = nether
        .portal_poi
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_in_square(
            BlockPos::new(8, 80, 8),
            16,
            Some(poi::POI_TYPE_NETHER_PORTAL),
        );
    assert_eq!(blocks.len(), 6);
    nether.level.shutdown().await;
    home.level.shutdown().await;
    Ok(())
}

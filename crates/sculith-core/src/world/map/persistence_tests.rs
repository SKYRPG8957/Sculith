use super::{MapDecoration, MapManager, resolve_map_post_processing};
use crate::{data::VanillaData, server::Server};
use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use sculith_data::{
    data_component_impl::{MapIdImpl, MapPostProcessingImpl},
    dimension::Dimension,
    item::Item,
    item_stack::ItemStack,
    map_decoration::MapDecorationType,
};
use std::{fs, path::Path, sync::Arc};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const FILE: &str = ".sculith-maps.dat";

fn with_map(
    map: &std::sync::Mutex<super::MapData>,
    visit: impl FnOnce(&mut super::MapData) -> Result,
) -> Result {
    let mut guard = map.try_lock().map_err(|_| "busy map")?;
    visit(&mut guard)
}

async fn start(path: &Path) -> Result<Arc<Server>> {
    let basic = BasicConfiguration {
        default_level_name: path.to_string_lossy().into_owned(),
        allow_nether: false,
        allow_end: false,
        ..Default::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.networking.bedrock.enabled = false;
    Ok(Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        Vec::new(),
    )
    .await?)
}

fn marker() -> MapDecoration {
    MapDecoration {
        icon_type: MapDecorationType::TARGET_X.id as i32,
        x: 40,
        z: 20,
        direction: 8,
        display_name: Some("보물".into()),
    }
}

fn process(server: &Server, id: i32, operation: MapPostProcessingImpl) -> Result<i32> {
    let mut stack = ItemStack::new(1, &Item::FILLED_MAP);
    stack.set_data_component(MapIdImpl { id });
    stack.set_data_component(operation);
    assert!(resolve_map_post_processing(&mut stack, server));
    assert!(
        stack
            .get_data_component::<MapPostProcessingImpl>()
            .is_none()
    );
    Ok(stack
        .get_data_component::<MapIdImpl>()
        .ok_or("missing output map id")?
        .id)
}

#[test]
fn creating_an_existing_map_id_never_replaces_its_world_or_pixels() -> Result {
    let manager = MapManager::new();
    let first = manager.create_map(37, Dimension::OVERWORLD, 80, 96, 0);
    first
        .try_lock()
        .map_err(|_| "busy map")?
        .set_color(3, 0, 94);
    let _ = manager.create_map(37, Dimension::THE_END, 0, 0, 4);
    let actual = manager.get_map(37).ok_or("lost map")?;
    assert!(Arc::ptr_eq(&first, &actual));
    let data = actual.try_lock().map_err(|_| "busy map")?;
    assert_eq!(data.colors[3], 94);
    assert_eq!(data.dimension, Dimension::OVERWORLD);
    Ok(())
}

#[tokio::test]
async fn map_restart_preserves_lock_pixels_markers_and_next_id() -> Result {
    let dir = tempfile::tempdir()?;
    let server = start(dir.path()).await?;
    let map = server
        .map_manager
        .create_map(42, Dimension::THE_END, -128, 256, 0);
    with_map(&map, |data| {
        data.set_color(127, 127, 201);
        data.decorations.push(marker());
        data.locked = true;
        data.dirty = false;
        Ok(())
    })?;
    server.shutdown().await;
    drop(server);
    let server = start(dir.path()).await?;
    let restored = server.map_manager.get_map(42).ok_or("missing saved map")?;
    with_map(&restored, |data| {
        assert_eq!(data.dimension, Dimension::THE_END);
        assert_eq!((data.center_x, data.center_z, data.scale), (-128, 256, 0));
        assert!(data.locked && data.dirty);
        assert_eq!(data.colors[128 * 128 - 1], 201);
        assert_eq!(data.decorations.len(), 1);
        let icon = &data.decorations[0];
        assert_eq!(icon.icon_type, marker().icon_type);
        assert_eq!((icon.x, icon.z, icon.direction), (40, 20, 8));
        assert_eq!(icon.display_name.as_deref(), Some("보물"));
        assert_eq!(server.next_map_id(), 43);
        Ok(())
    })?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn locking_and_scaling_publish_complete_independent_maps() -> Result {
    let dir = tempfile::tempdir()?;
    let server = start(dir.path()).await?;
    let id = server.next_map_id();
    let original = server
        .map_manager
        .create_map(id, Dimension::OVERWORLD, -128, 256, 0);
    with_map(&original, |data| {
        data.set_color(2, 0, 6);
        data.decorations.push(marker());
        Ok(())
    })?;
    let frozen_id = process(&server, id, MapPostProcessingImpl::LOCK)?;
    let scaled_id = process(&server, id, MapPostProcessingImpl::SCALE)?;
    let frozen = server
        .map_manager
        .get_map(frozen_id)
        .ok_or("missing lock")?;
    let scaled = server
        .map_manager
        .get_map(scaled_id)
        .ok_or("missing zoom")?;
    original
        .try_lock()
        .map_err(|_| "busy map")?
        .set_color(2, 0, 11);
    with_map(&frozen, |copy| {
        assert!(copy.locked);
        assert_eq!((copy.center_x, copy.center_z, copy.scale), (-128, 256, 0));
        assert_eq!(copy.colors[2], 6);
        assert_eq!(copy.decorations[0].x, 40);
        Ok(())
    })?;
    with_map(&scaled, |zoom| {
        assert!(!zoom.locked);
        assert_eq!((zoom.center_x, zoom.center_z, zoom.scale), (-192, 320, 1));
        let icon = zoom.decorations.first().ok_or("lost marker")?;
        assert_eq!((icon.x, icon.z), (84, -54));
        assert_eq!(icon.display_name.as_deref(), Some("보물"));
        Ok(())
    })?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn invalid_map_save_preserves_last_complete_snapshot() -> Result {
    let dir = tempfile::tempdir()?;
    let server = start(dir.path()).await?;
    let id = server.next_map_id();
    let map = server
        .map_manager
        .create_map(id, Dimension::OVERWORLD, 0, 0, 1);
    server.save_world_info()?;
    let path = dir.path().join(FILE);
    let before = fs::read(&path)?;
    map.try_lock().map_err(|_| "busy map")?.scale = 5;
    assert!(server.save_world_info().is_err());
    assert_eq!(fs::read(&path)?, before);
    map.try_lock().map_err(|_| "busy map")?.scale = 1;
    server.shutdown().await;
    let mut truncated = fs::read(&path)?;
    truncated.pop();
    fs::write(&path, &truncated)?;
    assert!(start(dir.path()).await.is_err());
    assert_eq!(fs::read(&path)?, truncated);
    Ok(())
}

#[tokio::test]
async fn named_world_maps_survive_autosave_and_relocation_without_crossing_worlds() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("world");
    let server = start(&root).await?;
    let primary = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
    let id = server.try_next_map_id().ok_or("no map ID")?;
    assert_eq!(id, 0);
    let map = server.map_manager.create_world_map(id, &arena, -65, 64, 0);
    with_map(&map, |data| {
        assert_eq!((data.center_x, data.center_z), (-128, 128));
        assert!(data.belongs_to(&arena));
        assert!(!data.belongs_to(&primary));
        data.decorations.push(marker());
        data.set_color(119, 1, 92);
        Ok(())
    })?;
    let lock = process(&server, id, MapPostProcessingImpl::LOCK)?;
    let zoom = process(&server, id, MapPostProcessingImpl::SCALE)?;
    let explorer = server.try_next_map_id().ok_or("no explorer ID")?;
    server.map_manager.create_explorer_map(
        explorer,
        &arena,
        -304,
        200,
        MapDecorationType::MANSION.id as i32,
    );
    server.autosave_world_info(&primary).await?;
    let (autosaved, next) = MapManager::read(&root)?;
    assert_eq!(next, explorer + 1);
    assert!(autosaved.get_map(explorer).is_some());

    server.shutdown().await;
    drop((arena, primary, server));
    let moved = dir.path().join("copy");
    fs::rename(root, &moved)?;
    let server = start(&moved).await?;
    let primary = server.get_world_from_dimension(&Dimension::OVERWORLD);
    let arena = server.try_create_world("arena".into(), Dimension::OVERWORLD)?;
    for current in [id, lock, zoom, explorer] {
        let map = server.map_manager.get_map(current).ok_or("lost map")?;
        let data = map.try_lock().map_err(|_| "busy map")?;
        assert!(data.belongs_to(&arena));
        assert!(!data.belongs_to(&primary));
        assert_eq!(data.locked, current == lock);
        assert_eq!(data.image_revision, 0);
        if current == id || current == lock {
            assert_eq!(data.colors[128 + 119], 92);
        }
        let icon = data.decorations.first().ok_or("no marker")?;
        if current == explorer {
            assert_eq!((data.center_x, data.center_z), (-320, 192));
            assert_eq!((icon.x, icon.z), (8, 4));
        } else {
            assert_eq!(icon.display_name.as_deref(), Some("보물"));
        }
    }
    assert_eq!(server.try_next_map_id(), Some(explorer + 1));
    server.shutdown().await;
    Ok(())
}

#[test]
fn map_reservations_protect_the_last_id_and_limit_outstanding_work() -> Result {
    use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
    let manager = MapManager::new();
    let _ = manager.create_map(0, Dimension::OVERWORLD, 0, 0, 0);
    let next = AtomicI32::new(0);
    assert_eq!(manager.reserve_id(&next), Some(1));
    next.store(i32::MAX - 1, Relaxed);
    assert_eq!(manager.reserve_id(&next), Some(i32::MAX - 1));
    assert_eq!(manager.reserve_id(&next), None);
    assert_eq!(next.load(Relaxed), i32::MAX);
    let mut ids = manager.reserved.try_lock().map_err(|_| "busy allocator")?;
    ids.extend((2..(super::MAX_MAPS as i32 - 1)).map(|id| (id, super::Reservation::Issued)));
    drop(ids);
    next.store(2, Relaxed);
    assert_eq!(manager.reserve_id(&next), None);
    assert_eq!(next.load(Relaxed), 2);
    Ok(())
}

#[test]
fn a_busy_or_externally_replaced_map_file_keeps_its_previous_bytes() -> Result {
    let dir = tempfile::tempdir()?;
    let manager = MapManager::new();
    let map = manager.create_map(5, Dimension::OVERWORLD, 0, 0, 1);
    manager.snapshot(dir.path(), 6).write(false)?;
    let path = dir.path().join(FILE);
    let before = fs::read(&path)?;
    let guard = map.try_lock().map_err(|_| "busy map")?;
    assert!(manager.snapshot(dir.path(), 6).write(false).is_err());
    drop(guard);
    assert_eq!(fs::read(&path)?, before);
    fs::write(&path, b"foreign data")?;
    assert!(manager.snapshot(dir.path(), 6).write(false).is_err());
    assert_eq!(fs::read(path)?, b"foreign data");
    Ok(())
}

#[test]
fn late_map_payment_and_delayed_autosave_cannot_lose_a_checkpoint() -> Result {
    use std::sync::atomic::AtomicI32;

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let manager = MapManager::new();
    let next = AtomicI32::new(0);
    let lower = manager.provisional_id(&next).ok_or("missing low ID")?;
    let higher = manager.reserve_id(&next).ok_or("missing high ID")?;
    assert_eq!((lower, higher), (0, 1));
    assert!(manager.pending_snapshot(root, 2).is_none());
    let _ = manager.create_map(higher, Dimension::OVERWORLD, 1024, 0, 1);
    let stale = manager.snapshot(root, 2);
    manager
        .pending_snapshot(root, 2)
        .ok_or("map missing from checkpoint")?
        .write_pending()?;
    assert!(manager.pending_snapshot(root, 2).is_none());

    // The already saved ID watermark does not change on the second payment.
    let mut original = super::MapData::new(Dimension::OVERWORLD, 64, 0, 1);
    original.set_color(7, 0, 122);
    original.decorations.push(marker());
    assert!(manager.publish_explorer(lower, original));
    let retry = manager
        .pending_snapshot(root, 2)
        .ok_or("late payment not tracked")?;
    manager
        .pending_snapshot(root, 2)
        .ok_or("missing payment")?
        .write_pending()?;
    let bytes = fs::read(root.join(FILE))?;
    stale.write(true)?;
    retry.write_pending()?;
    assert_eq!(bytes, fs::read(root.join(FILE))?);

    let (restored, next) = MapManager::read(root)?;
    assert!(restored.pending_snapshot(root, next).is_none());
    assert_eq!(next, 2);
    assert!(restored.get_map(higher).is_some());
    let map = restored.get_map(lower).ok_or("lost explorer map")?;
    with_map(&map, |data| {
        assert_eq!(data.colors[7], 122);
        assert_eq!(data.decorations.len(), 1);
        assert_eq!(data.decorations[0].display_name.as_deref(), Some("보물"));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn failed_map_checkpoint_is_retried_before_the_next_inventory_write() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let manager = MapManager::new();
    let _ = manager.create_map(0, Dimension::OVERWORLD, 0, 0, 1);
    manager.snapshot(root, 1).write(false)?;
    let before = fs::read(root.join(FILE))?;
    let map = manager.create_map(1, Dimension::OVERWORLD, 0, 0, 0);
    map.try_lock().map_err(|_| "busy map")?.scale = 5;
    let pending = || {
        manager
            .pending_snapshot(root, 2)
            .ok_or("catalog acknowledged too soon")
    };
    assert!(pending()?.write_pending().is_err());
    assert_eq!(fs::read(root.join(FILE))?, before);
    map.try_lock().map_err(|_| "busy map")?.scale = 1;
    pending()?.write_pending()?;
    let (recovered, next) = MapManager::read(root)?;
    assert_eq!(next, 2);
    assert!(recovered.get_map(1).is_some());
    assert!(manager.pending_snapshot(root, 2).is_none());

    // Updating an existing image still uses the normal periodic metadata save.
    map.try_lock().map_err(|_| "busy map")?.set_color(0, 0, 40);
    assert!(manager.pending_snapshot(root, 2).is_none());
    manager.snapshot(root, 2).write(false)?;
    let (updated, _) = MapManager::read(root)?;
    let saved = updated.get_map(1).ok_or("lost map")?;
    assert_eq!(saved.try_lock().map_err(|_| "busy map")?.colors[0], 40);
    Ok(())
}

#[tokio::test]
async fn a_logout_cannot_commit_a_reference_to_an_unwritable_new_map() -> Result {
    use sculith_nbt::compound::NbtCompound;
    let dir = tempfile::tempdir()?;
    let server = start(dir.path()).await?;
    let player = uuid::Uuid::new_v4();
    let storage = &server.player_data_storage;
    let capture = |id| {
        let mut data = NbtCompound::new();
        data.put_int("map_id", id);
        (player, data)
    };
    storage
        .save_player_snapshot(&server, || capture(-1))
        .await?;
    let map = server
        .map_manager
        .create_map(0, Dimension::OVERWORLD, 0, 0, 1);
    map.try_lock().map_err(|_| "busy map")?.scale = 5;
    assert!(
        storage
            .save_player_snapshot(&server, || capture(0))
            .await
            .is_err()
    );
    let saved = || -> Result<i32> {
        Ok(storage
            .load_data(&player)?
            .ok_or("missing player")?
            .get_int("map_id")
            .ok_or("missing ID")?)
    };
    assert_eq!(saved()?, -1);
    map.try_lock().map_err(|_| "busy map")?.scale = 1;
    storage.save_player_snapshot(&server, || capture(0)).await?;
    let (maps, next) = MapManager::read(dir.path())?;
    assert_eq!(next, 1);
    assert!(maps.get_map(saved()?).is_some());
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_failed_map_does_not_block_unrelated_logout_saves() -> Result {
    use sculith_nbt::{NbtCompound, tag::NbtTag};
    let dir = tempfile::tempdir()?;
    let server = start(dir.path()).await?;
    let storage = &server.player_data_storage;
    let visitor = uuid::Uuid::new_v4();
    let buyer = uuid::Uuid::new_v4();
    let capture = |id| {
        let mut stack = ItemStack::new(1, &Item::BURIED_TREASURE_MAP);
        stack.set_data_component(MapIdImpl { id });
        let mut item = NbtCompound::new();
        stack.write_item_stack(&mut item);
        let mut data = NbtCompound::new();
        data.put_list("EnderItems", vec![NbtTag::Compound(item)]);
        data
    };
    // A higher, already saved ID does not cover gaps in the map catalogue.
    let _ = server
        .map_manager
        .create_map(47, Dimension::OVERWORLD, 0, 0, 1);
    storage
        .save_player_snapshot(&server, || (buyer, capture(47)))
        .await?;
    let pending = server
        .map_manager
        .create_map(3, Dimension::OVERWORLD, 0, 0, 1);
    pending.try_lock().map_err(|_| "busy map")?.scale = 5;
    assert!(
        storage
            .save_player_snapshot(&server, || (buyer, capture(3)))
            .await
            .is_err()
    );
    let mut data = NbtCompound::new();
    data.put_int("XpLevel", 31);
    storage
        .save_player_snapshot(&server, || (visitor, data.clone()))
        .await?;
    assert_eq!(storage.load_data(&visitor)?, Some(data));
    assert_eq!(storage.load_data(&buyer)?, Some(capture(47)));
    storage
        .save_player_snapshot(&server, || (visitor, capture(47)))
        .await?;
    assert_eq!(storage.load_data(&visitor)?, Some(capture(47)));
    let (saved, _) = MapManager::read(dir.path())?;
    assert!(saved.get_map(47).is_some());
    assert!(saved.get_map(3).is_none());
    pending.try_lock().map_err(|_| "busy map")?.scale = 1;
    storage
        .save_player_snapshot(&server, || (buyer, capture(3)))
        .await?;
    assert_eq!(storage.load_data(&buyer)?, Some(capture(3)));
    let (saved, _) = MapManager::read(dir.path())?;
    assert!(saved.get_map(3).is_some());
    server.shutdown().await;
    Ok(())
}

use super::*;
use crate::{data::VanillaData, world::loot::LootContextParameters};
use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use sculith_data::item::Item;
use sculith_util::world_seed::Seed;
use sha2::{Digest, Sha256};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn start(root: &tempfile::TempDir) -> Result<Arc<Server>> {
    let basic = BasicConfiguration {
        seed: Seed(0),
        default_level_name: root.path().join("world").to_string_lossy().into_owned(),
        vanilla_modules: "all".into(),
        packs_directory: root.path().join("packs"),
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

fn roll(
    server: &Server,
    key: &str,
    seed: i64,
    origin: BlockPos,
    slots: usize,
) -> Result<Vec<(usize, ItemStack)>> {
    let worlds = server.worlds.load();
    let world = worlds.first().ok_or("no overworld")?;
    let params = LootContextParameters {
        world: Some(world),
        position: Some(origin.to_f64()),
        ..Default::default()
    };
    let table = world.get_loot_table(key).ok_or("missing loot table")?;
    let mut loot = table
        .generate_container_loot(seed, &params)
        .ok_or("deferred loot")?;
    let mut result = Vec::new();
    loot.distribute((0..slots).collect(), |i, stack| result.push((i, stack)));
    Ok(result)
}

fn destination(item: &ItemStack) -> Result<(i32, i32, i32)> {
    let id = item.get_data_component::<MapIdImpl>().ok_or("no ID")?.id;
    let icons = item
        .get_data_component::<MapDecorationsImpl>()
        .ok_or("no markers")?;
    let marker = icons.decorations().get("+").ok_or("no destination")?;
    assert_eq!(marker.rotation.to_bits(), 180f32.to_bits());
    Ok((id, marker.x as i32, marker.z as i32))
}

#[tokio::test]
async fn shipwreck_loot_pays_only_for_placed_maps_and_reuses_treasure() -> Result {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let server = start(&root).await?;
    let ship = |slots| {
        roll(
            &server,
            "minecraft:chests/shipwreck_map",
            -1_727_584_034_355_291_285,
            BlockPos::new(224, 62, 145),
            slots,
        )
    };
    assert!(ship(0)?.is_empty());
    assert!(server.map_manager.maps.is_empty());
    assert!(
        server
            .map_manager
            .reserved
            .try_lock()
            .map_err(|_| "busy map IDs")?
            .is_empty()
    );
    let mut previous = None;
    for expected_id in 0..2 {
        let items = ship(27)?;
        let (slot, item) = items
            .iter()
            .find(|(_, item)| item.item == &Item::BURIED_TREASURE_MAP)
            .ok_or("no treasure map")?;
        assert_eq!(*slot, 0);
        let (id, x, z) = destination(item)?;
        assert_eq!((id, x, z), (expected_id, 9, -343));
        assert_ne!(previous.replace(id), Some(id));
        let data = server.map_manager.get_map(id).ok_or("missing map")?;
        let map = data.try_lock().map_err(|_| "busy map")?;
        assert_eq!((map.center_x, map.center_z, map.scale), (64, -448, 1));
        let marker = map.decorations.first().ok_or("missing map icon")?;
        assert_eq!(marker.icon_type, MapDecorationType::RED_X.id as i32);
        assert_eq!((marker.x, marker.z, marker.direction), (-54, 105, 8));
        assert!(map.colors.iter().any(|&v| v != 0));
    }
    assert_eq!(server.map_manager.maps.len(), 2);
    server.shutdown().await;
    Ok(())
}

// Replace the generator's first candidate with a Java column from an older world.
fn saved_candidate(world: &World, pos: BlockPos, key: StructureKeys, id: Option<&str>) -> Result {
    use sculith_nbt::Nbt;
    use sculith_world::chunk::ChunkData;

    let chunk = pos.chunk_position();
    let mut starts = NbtCompound::new();
    if let Some(id) = id {
        let mut start = NbtCompound::new();
        start.put_string("id", id.to_owned());
        start.put_int("ChunkX", chunk.x);
        start.put_int("ChunkZ", chunk.y);
        start.put_int("references", 1);
        starts.put_compound(&format!("minecraft:{}", key.to_name()), start);
    }
    let mut structures = NbtCompound::new();
    structures.put_compound("starts", starts);
    let mut column = NbtCompound::new();
    column.put_int("xPos", chunk.x);
    column.put_int("zPos", chunk.y);
    column.put_int("yPos", -4);
    column.put_string("status", "minecraft:full".to_owned());
    column.put_compound("structures", structures);
    let decoded = ChunkData::internal_from_bytes(&Nbt::from(column).write(), chunk)?;
    world.level.loaded_chunks.insert(chunk, Arc::new(decoded));
    Ok(())
}

#[tokio::test]
async fn explorer_loot_skips_missing_saved_starts_even_for_reusable_treasure() -> Result {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let server = start(&root).await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("no overworld")?;
    let chamber = BlockPos::new(224, 0, 80);
    let treasure = BlockPos::new(9, 0, -343);
    let issue = |key, seed, pos| {
        let items = roll(&server, key, seed, pos, 27)?;
        let (_, item) = items
            .iter()
            .find(|(_, item)| item.get_data_component::<MapIdImpl>().is_some())
            .ok_or("missing map")?;
        destination(item)
    };

    saved_candidate(&world, chamber, StructureKeys::TrialChambers, None)?;
    assert_eq!(
        issue(
            "minecraft:chests/abandoned_camp_secret_chest",
            4,
            BlockPos::new(224, 90, 145)
        )?,
        (0, -352, -320),
    );
    assert!(!Target::new(&world, StructureKeys::TrialChambers, chamber).visited());

    let ship = || {
        issue(
            "minecraft:chests/shipwreck_map",
            -1_727_584_034_355_291_285,
            BlockPos::new(224, 62, 145),
        )
    };
    saved_candidate(
        &world,
        treasure,
        StructureKeys::BuriedTreasure,
        Some("INVALID"),
    )?;
    let (id, x, z) = ship()?;
    assert_eq!(id, 1);
    assert_ne!((x, z), (9, -343));
    saved_candidate(
        &world,
        treasure,
        StructureKeys::BuriedTreasure,
        Some("minecraft:buried_treasure"),
    )?;
    assert_eq!(ship()?, (2, 9, -343));
    assert_eq!(server.map_manager.maps.len(), 3);
    world.level.loaded_chunks.remove(&chamber.chunk_position());
    world.level.loaded_chunks.remove(&treasure.chunk_position());
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn discarded_maps_do_not_consume_a_trial_chamber_and_claims_survive_restart() -> Result {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let chamber = |s: &Server, x, slots| {
        roll(
            s,
            "minecraft:chests/abandoned_camp_secret_chest",
            4,
            BlockPos::new(x, 90, 145),
            slots,
        )
    };
    // Paper 26.4.1-93, fresh chests two blocks apart, with a restart in between.
    // Each map leads to a different structure. The unfilled map stays in slot 4.
    for (id, chest, target, center, pixels) in [
        (
            0,
            224,
            (224, 80),
            192,
            "1d46dc36d4966ac25d7e166fbb9959658ed3805bdc098f6ce65a2a599adc399b",
        ),
        (
            1,
            226,
            (-352, -320),
            -320,
            "cd30d401554a902076397a1946b27cfafc09318686cdc2eca0358ecea00ab1c1",
        ),
    ] {
        let server = start(&root).await?;
        assert!(chamber(&server, chest, 0)?.is_empty());
        let items = chamber(&server, chest, 27)?;
        let plain = items
            .iter()
            .find(|(_, i)| i.item == &Item::MAP)
            .ok_or("no plain map")?;
        assert_eq!(plain.0, 4);
        assert!(plain.1.get_data_component::<MapIdImpl>().is_none());
        let (slot, item) = items
            .iter()
            .find(|(_, i)| i.item == &Item::BURIED_TRIAL_CHAMBERS_MAP)
            .ok_or("no trial map")?;
        assert_eq!(*slot, 19);
        assert_eq!(destination(item)?, (id, target.0, target.1));
        let data = server.map_manager.get_map(id).ok_or("missing trial map")?;
        let digest = {
            let map = data.try_lock().map_err(|_| "busy trial map")?;
            assert_eq!((map.center_x, map.center_z, map.scale), (center, center, 2));
            Sha256::digest(map.colors.as_slice())
        };
        assert_eq!(hex::encode(digest), pixels);
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn unreadable_history_defers_unique_maps_but_allows_reusable_treasure() -> Result {
    const CAMP: &str = "minecraft:chests/abandoned_camp_secret_chest";
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let origin = BlockPos::new(224, 90, 145);
    let deferred = |world: &World| -> Result {
        let table = world.get_loot_table(CAMP).ok_or("camp loot")?;
        let params = LootContextParameters {
            world: Some(world),
            position: Some(origin.to_f64()),
            ..Default::default()
        };
        assert!(table.generate_container_loot(4, &params).is_none());
        Ok(())
    };

    let server = start(&root).await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("no overworld")?;
    let path = world
        .level
        .level_folder
        .dim_folder
        .join("sculith_custom_data.nbt");
    world
        .custom_data
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .put_int(EXPLORED, 1);
    deferred(&world)?;
    assert!(server.map_manager.maps.is_empty());
    world
        .custom_data
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .child_tags
        .remove(EXPLORED);
    let items = roll(&server, CAMP, 4, origin, 27)?;
    let (_, first) = items
        .iter()
        .find(|(_, item)| item.item == &Item::BURIED_TRIAL_CHAMBERS_MAP)
        .ok_or("trial map")?;
    assert_eq!(destination(first)?, (0, 224, 80));
    server.shutdown().await;
    drop(world);
    drop(server);

    // A truncated compound must neither issue the same chamber again nor
    // cause the next save to overwrite the damaged file with an empty history.
    assert!(path.is_file());
    std::fs::write(&path, [10u8])?;
    let server = start(&root).await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("no overworld")?;
    deferred(&world)?;
    assert_eq!(server.map_manager.maps.len(), 1);
    let ship = roll(
        &server,
        "minecraft:chests/shipwreck_map",
        -1_727_584_034_355_291_285,
        BlockPos::new(224, 62, 145),
        27,
    )?;
    let (_, treasure) = ship
        .iter()
        .find(|(_, item)| item.item == &Item::BURIED_TREASURE_MAP)
        .ok_or("treasure map")?;
    assert_eq!(destination(treasure)?, (1, 9, -343));
    server.shutdown().await;
    assert_eq!(std::fs::read(path)?, [10u8]);
    Ok(())
}

#[test]
fn failed_searches_are_cached_and_count_toward_the_roll_limit() {
    let mut searches = ExplorerSearches::default();
    let mut calls = 0;
    let mut missing = |_: &[StructureKeys]| {
        calls += 1;
        Ok(None::<()>)
    };
    for _ in 0..40 {
        assert!(
            searches
                .try_search(vec![StructureKeys::BuriedTreasure], 50, false, &mut missing)
                .is_none()
        );
    }
    assert_eq!(searches.started, 1);
    assert_eq!(
        searches.try_search(vec![StructureKeys::BuriedTreasure], 50, true, |_| Ok(Some(
            7
        ))),
        Some(7)
    );
    for radius in 0..50 {
        let _ = searches.try_search(
            vec![StructureKeys::BuriedTreasure],
            radius,
            false,
            &mut missing,
        );
    }
    assert_eq!(calls, SEARCHES_PER_ROLL - 1);
    assert_eq!(searches.started, SEARCHES_PER_ROLL);
    assert_eq!(
        searches.try_search(vec![StructureKeys::BuriedTreasure], 80, true, |_| Ok(Some(
            7
        ))),
        None
    );
}

#[test]
fn paper_marker_clips_each_axis_and_truncates_negative_half_steps() {
    use crate::world::map::decoration_coordinate;
    for (pixels, expected) in [
        (-100.0, -128),
        (-63.0, -128),
        (-62.5, -124),
        (-27.5, -54),
        (-0.5, 0),
        (0.0, 0),
        (0.5, 1),
        (52.5, 105),
        (62.5, 125),
        (63.0, 127),
        (100.0, 127),
    ] {
        assert_eq!(decoration_coordinate(pixels), expected, "{pixels}");
    }
}

#[tokio::test]
async fn a_regular_map_between_roll_and_payout_keeps_its_id_after_restart() -> Result {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let server = start(&root).await?;
    let worlds = server.worlds.load();
    let world = worlds.first().ok_or("no overworld")?;
    let params = LootContextParameters {
        world: Some(world),
        position: Some(BlockPos::new(224, 62, 145).to_f64()),
        ..Default::default()
    };
    let table = world
        .get_loot_table("minecraft:chests/shipwreck_map")
        .ok_or("no shipwreck table")?;
    let mut loot = table
        .generate_container_loot(-1_727_584_034_355_291_285, &params)
        .ok_or("deferred shipwreck loot")?;
    assert!(server.map_manager.get_map(0).is_none());
    let _rejected = server.map_manager.create_world_map(0, world, 800, -384, 0);
    assert!(server.map_manager.get_map(0).is_none());
    let issued = server.try_next_map_id().ok_or("no regular ID")?;
    assert_eq!(issued, 1);
    let regular = server
        .map_manager
        .create_world_map(issued, world, 800, -384, 0);
    let mut treasure = None;
    loot.distribute((0..27).collect(), |_, item| {
        if item.item == &Item::BURIED_TREASURE_MAP {
            treasure = Some(item);
        }
    });
    assert_eq!(
        destination(&treasure.ok_or("no treasure map")?)?,
        (0, 9, -343)
    );
    assert!(Arc::ptr_eq(
        &regular,
        &server
            .map_manager
            .get_map(issued)
            .ok_or("lost regular map")?
    ));
    drop(worlds);
    server.shutdown().await;
    drop(server);

    let reopened = start(&root).await?;
    let maps = &reopened.map_manager;
    for (id, scale) in [(0, 1), (1, 0)] {
        let data = maps.get_map(id).ok_or("map not saved")?;
        assert_eq!(data.try_lock().map_err(|_| "map locked")?.scale, scale);
    }
    assert_eq!(reopened.try_next_map_id(), Some(2));
    reopened.shutdown().await;
    Ok(())
}

#[test]
fn storage_failure_is_not_a_cached_miss() {
    for kind in [
        std::io::ErrorKind::WouldBlock,
        std::io::ErrorKind::InvalidData,
    ] {
        let mut searches = ExplorerSearches::default();
        let target = vec![StructureKeys::TrialChambers];
        assert_eq!(
            searches.try_search(target.clone(), 50, true, |_| Err(kind.into())),
            None::<()>
        );
        assert!(searches.needs_retry());
        assert!(searches.misses.is_empty());
        assert_eq!(searches.try_search(target, 50, true, |_| Ok(Some(7))), None);
        assert_eq!(searches.started, 1);
    }
}

#[tokio::test]
async fn a_busy_destination_keeps_vehicle_and_pot_loot_deferred() -> Result {
    use crate::{
        block::entities::{BlockEntity, decorated_pot::DecoratedPotBlockEntity},
        entity::vehicle::minecart::container::MinecartInventory,
    };
    use sculith_inventory::Inventory;
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let server = start(&root).await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("no overworld")?;
    let origin = BlockPos::new(224, 90, 145);
    let target = BlockPos::new(224, 0, 80).chunk_position();
    let key = "minecraft:chests/abandoned_camp_secret_chest";
    let mut nbt = NbtCompound::new();
    nbt.put_string("LootTable", key.to_owned());
    nbt.put_long("LootTableSeed", 4);
    let pot = Arc::new(DecoratedPotBlockEntity::from_nbt(&nbt, origin));
    let cart = Arc::new(MinecartInventory::new(27));
    cart.read_nbt(&nbt);
    let params = LootContextParameters {
        world: Some(&world),
        position: Some(origin.to_f64()),
        ..Default::default()
    };
    let busy = world
        .level
        .loaded_chunks
        .try_entry(target)
        .ok_or("busy chunk")?;
    assert!(!pot.ensure_loot_ready(&world));
    cart.unpack_loot(&params);
    assert!(cart.has_loot_table());
    drop(busy);
    let mut pots = NbtCompound::new();
    let mut minecarts = NbtCompound::new();
    pot.write_nbt(&mut pots);
    cart.write_nbt(&mut minecarts);
    for pending in [pots, minecarts] {
        assert_eq!(pending.get_string("LootTable"), Some(key));
        assert_eq!(pending.get_long("LootTableSeed"), Some(4));
        assert!(pending.get("Items").is_none() && pending.get("item").is_none());
    }
    assert!(server.map_manager.maps.is_empty());
    cart.unpack_loot(&params);
    assert!(!cart.has_loot_table());
    assert_eq!(destination(&cart.get_stack(19))?, (0, 224, 80));
    assert!(pot.ensure_loot_ready(&world));
    assert!(!pot.has_loot_table());
    assert!(!pot.is_empty());
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_map_rolled_inside_a_trial_chamber_claims_the_source_only_on_payout() -> Result {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let server = start(&root).await?;
    let world = server
        .worlds
        .load()
        .first()
        .cloned()
        .ok_or("no overworld")?;
    let start = Target::new(
        &world,
        StructureKeys::TrialChambers,
        BlockPos::new(224, 0, 80),
    );
    // Inside the structure, one chunk west of its placement chunk.
    let camp = |slots| {
        roll(
            &server,
            "minecraft:chests/abandoned_camp_secret_chest",
            4,
            BlockPos::new(215, -25, 71),
            slots,
        )
    };
    assert!(camp(0)?.is_empty());
    assert!(server.map_manager.available(&start));
    let table = world
        .get_loot_table("minecraft:chests/abandoned_camp_secret_chest")
        .ok_or("missing loot table")?;
    let params = LootContextParameters {
        world: Some(&world),
        position: Some(BlockPos::new(215, -25, 71).to_f64()),
        ..Default::default()
    };
    let prepare = || {
        table
            .generate_container_loot(4, &params)
            .ok_or("missing loot")
    };
    let mut first = prepare()?;
    let mut second = prepare()?;
    let mut items = Vec::new();
    first.distribute(Vec::new(), |i, item| items.push((i, item)));
    drop(first);
    assert!(items.is_empty());
    assert!(!start.visited());
    assert!(!server.map_manager.available(&start));
    second.distribute((0..27).collect(), |i, item| items.push((i, item)));
    drop(second);
    assert!(
        server
            .map_manager
            .explorer_targets
            .try_lock()
            .map_err(|_| "busy targets")?
            .is_empty()
    );
    let (_, trial) = items
        .iter()
        .find(|(_, item)| item.item == &Item::BURIED_TRIAL_CHAMBERS_MAP)
        .ok_or("missing map")?;
    let (_, x, z) = destination(trial)?;
    assert_ne!((x, z), (224, 80));
    assert!(start.visited());
    assert!(Target::new(&world, StructureKeys::TrialChambers, BlockPos::new(x, 0, z)).visited());
    server.shutdown().await;
    Ok(())
}

use super::*;
use crate::{
    block::entities::BlockEntity,
    command::CommandSender,
    data::VanillaData,
    plugin::{
        EventHandler,
        api::events::{EventPriority, entity::entity_spawn::EntitySpawnEvent},
    },
    server::Server,
};
use sculith_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use sculith_data::{Block, item::Item};
use sculith_inventory::SimpleInventory;
use sculith_util::world_seed::Seed;
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

type Check = Result<(), Box<dyn std::error::Error>>;

fn filled_map(id: i32) -> ItemStack {
    let mut item = ItemStack::new(1, &Item::BURIED_TREASURE_MAP);
    item.set_data_component(MapIdImpl { id });
    item
}

#[test]
fn insert_only_combines_maps_with_identical_components() {
    let inventory = SimpleInventory::new(2);
    let first = filled_map(64);
    let second = filled_map(65);
    inventory.set_stack(0, first.clone());
    assert!(distribute_to_container(&inventory, second.clone(), &mut []));
    assert!(inventory.get_stack(0).are_equal(&first));
    assert!(inventory.get_stack(1).are_equal(&second));
    let mut renamed = second.clone();
    renamed.set_custom_name("Private".into());
    assert!(!distribute_to_container(&inventory, renamed, &mut []));
    assert!(distribute_to_container(&inventory, second.clone(), &mut []));
    assert!(inventory.get_stack(0).are_equal(&first));
    assert!(inventory.get_stack(1).are_equal(&second.copy_with_count(2)));
}

#[test]
fn replacement_is_limited_to_real_slots_and_rejects_invalid_inputs() {
    let inventory = SimpleInventory::new(3);
    inventory.set_stack(0, filled_map(1));
    inventory.set_stack(2, filled_map(2));
    let used = replace_block_slots(&inventory, 1, usize::MAX, &[filled_map(3)], &mut []);
    assert_eq!(used.len(), 2);
    assert!(inventory.get_stack(0).are_equal(&filled_map(1)));
    assert!(inventory.get_stack(1).are_equal(&filled_map(3)));
    assert!(inventory.get_stack(2).is_empty());

    let jukebox = crate::block::entities::jukebox::JukeboxBlockEntity::new(BlockPos::new(0, 0, 0));
    assert!(!distribute_to_container(&jukebox, filled_map(4), &mut []));
    assert!(replace_block_slots(&jukebox, 0, 1, &[filled_map(5)], &mut []).is_empty());
    assert!(jukebox.is_empty());
}

#[derive(Default)]
struct VetoSpawns(AtomicUsize);

impl EventHandler<EntitySpawnEvent> for VetoSpawns {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            event.cancelled = true;
        })
    }
}

fn veto_spawns(server: &Server) -> Arc<VetoSpawns> {
    let veto = Arc::new(VetoSpawns::default());
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    veto
}

async fn map_command_server(
    root: &tempfile::TempDir,
) -> Result<Arc<Server>, Box<dyn std::error::Error>> {
    crate::content::install_for_test(root)?;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vetoed_unopened_chest_drops_leave_the_first_explorer_id_available() -> Check {
    use crate::block::entities::chest::ChestBlockEntity;
    use sculith_nbt::compound::NbtCompound;

    let root = tempfile::tempdir()?;
    let server = map_command_server(&root).await?;
    let pos = BlockPos::new(224, 62, 145);
    let source = CommandSender::Console
        .into_source(&server)
        .with_position(pos.to_f64())
        .with_silent();
    let world = source.world();
    let chunk = pos.chunk_position();
    world
        .level
        .loaded_chunks
        .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    world.set_block_state(&pos, Block::CHEST.default_state.id, BlockFlags::NOTIFY_ALL);
    let mut data = NbtCompound::new();
    data.put_string("LootTable", "minecraft:chests/shipwreck_map".to_owned());
    data.put_long("LootTableSeed", -1_727_584_034_355_291_285);
    let unopened = Arc::new(ChestBlockEntity::from_nbt(&data, pos));
    world.add_block_entity(unopened.clone());
    assert!(unopened.has_loot_table());

    let veto = veto_spawns(&server);
    let run = |command| {
        server
            .command_dispatcher
            .load()
            .execute_input(command, &source)
            .map_err(|error| error.message.get_text())
    };
    let destroy = "setblock 224 62 145 air destroy";
    assert_eq!(run(destroy)?, 1);
    assert!(world.get_block_state(&pos).is_air());
    assert!(!unopened.has_loot_table());
    assert!(veto.0.load(Ordering::Relaxed) > 1);
    assert!(server.map_manager.maps.is_empty());

    world.set_block_state(&pos, Block::CHEST.default_state.id, BlockFlags::NOTIFY_ALL);
    assert!(run("loot insert 224 62 145 loot minecraft:chests/shipwreck_map")? > 0);
    let inventory = world
        .get_block_entity(&pos)
        .and_then(BlockEntity::get_inventory)
        .ok_or("missing replacement chest")?;
    let map = (0..inventory.size())
        .map(|slot| inventory.get_stack(slot))
        .find(|item| item.item == &Item::BURIED_TREASURE_MAP)
        .ok_or("missing treasure map")?;
    assert_eq!(map.get_data_component::<MapIdImpl>().map(|m| m.id), Some(0));
    let issued = server.map_manager.get_map(0).ok_or("missing map data")?;

    // A veto cannot retract a previously published inventory map.
    assert_eq!(run(destroy)?, 1);
    assert_eq!(server.map_manager.maps.len(), 1);
    assert!(
        server
            .map_manager
            .get_map(0)
            .is_some_and(|data| Arc::ptr_eq(&issued, &data))
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_maps_are_published_only_for_accepted_drops() -> Check {
    let root = tempfile::tempdir()?;
    let server = map_command_server(&root).await?;
    let source = CommandSender::Console
        .into_source(&server)
        .with_position(Vector3::new(224.0, 62.0, 145.0))
        .with_silent();
    let world = source.world();
    let pos = BlockPos::new(8, 100, 8);
    world
        .level
        .loaded_chunks
        .insert(pos.chunk_position(), ChunkData::empty_sync(0, 0));
    world.set_block_state(&pos, Block::CHEST.default_state.id, BlockFlags::NOTIFY_ALL);
    let chest = world
        .get_block_entity(&pos)
        .and_then(BlockEntity::get_inventory)
        .ok_or("no chest")?;
    for slot in 0..chest.size() {
        chest.set_stack(slot, ItemStack::new(64, &Item::BRICK));
    }
    let run = |target: &str| {
        let command = format!("loot {target} loot minecraft:chests/shipwreck_map");
        server
            .command_dispatcher
            .load()
            .execute_input(&command, &source)
            .map_err(|error| error.message.get_text())
    };
    assert_eq!(run("insert 8 100 8")?, 0);
    assert!(run("replace block 8 100 8 container.30 1").is_err());
    assert_eq!(run("replace block 8 100 8 container.0 0")?, 0);
    let veto = veto_spawns(&server);
    assert_eq!(run("spawn 8 100 8")?, 0);
    assert_ne!(veto.0.load(Ordering::Relaxed), 0);
    assert!(server.map_manager.maps.is_empty());

    // The first pool guarantees one map. Neither rejection nor an unused
    // later pool may advance the ID or merge it into an earlier map.
    assert_eq!(run("replace block 8 100 8 container.0 1")?, 1);
    let first = chest.get_stack(0);
    assert_eq!(
        first.get_data_component::<MapIdImpl>().map(|m| m.id),
        Some(0)
    );
    assert!(server.map_manager.get_map(0).is_some());
    chest.remove_stack(1);
    assert_eq!(run("insert 8 100 8")?, 1);
    assert!(chest.get_stack(0).are_equal(&first));
    let second = chest.get_stack(1);
    assert_eq!(
        second.get_data_component::<MapIdImpl>().map(|m| m.id),
        Some(1)
    );
    assert!(server.map_manager.get_map(1).is_some());
    assert_eq!(server.map_manager.maps.len(), 2);
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_player_inventory_does_not_count_a_vetoed_overflow_drop() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) =
        crate::net::bedrock::mixed_content_session(&root, "all").await;
    let inventory = players[0].inventory();
    for slot in 0..36 {
        inventory.set_stack(slot, ItemStack::new(64, &Item::BRICK));
    }
    let veto = veto_spawns(&server);
    let item = filled_map(17);
    let mut committed = false;
    assert!(!replace_player_item(&players[0], 199, &item, || {
        committed = true;
    }));
    assert!(!committed);
    assert!(!give_stack(&players[0], &item, &mut []));
    assert_eq!(veto.0.load(Ordering::Relaxed), 1);
    assert!(
        inventory
            .get_stack(0)
            .are_equal(&ItemStack::new(64, &Item::BRICK))
    );
    inventory.remove_stack(0);
    assert!(give_stack(&players[0], &item, &mut []));
    assert!(inventory.get_stack(0).are_equal(&item));
    assert_eq!(veto.0.load(Ordering::Relaxed), 1);
    let mut accepted = Vec::new();
    replace_entity_slots(
        players[1].as_ref(),
        226,
        usize::MAX,
        std::slice::from_ref(&item),
        &mut accepted,
        &mut [],
    );
    assert_eq!(accepted.len(), 1);
    assert!(
        players[1]
            .ender_chest_inventory
            .get_stack(26)
            .are_equal(&item)
    );
    world.players.store(Arc::default());
    players[1]
        .client
        .java()
        .ok_or("missing Java client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

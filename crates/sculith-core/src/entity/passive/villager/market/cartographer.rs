use super::*;
use crate::{
    net::{
        ClientPlatform, GameProfile, PlayerConfig,
        java::{JavaClient, pending::PendingConnection},
        packet_limiter::PacketRateLimiter,
    },
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, inventory::inventory_open::InventoryOpenEvent},
    },
    server::Server,
};
use sculith_config::{
    AdvancedConfiguration, BasicConfiguration, TelemetryConfig,
    chunk::{AnvilChunkConfig, ChunkConfig},
};
use sculith_data::{data_component_impl::MapIdImpl, structures::StructureKeys};
use sculith_util::{GameMode, world_seed::Seed};
use std::sync::atomic::AtomicBool;

const SHOP: Vector3<f64> = Vector3::new(224.5, 120.0, 147.5);

// Anvil and the normal generator are needed for a real, cold structure lookup.
async fn shop(root: &tempfile::TempDir) -> Result<(Arc<Server>, Arc<World>, Arc<Player>)> {
    crate::content::install_for_test(root)?;
    let basic = BasicConfiguration {
        seed: Seed(0),
        default_level_name: root.path().join("world").to_string_lossy().into_owned(),
        vanilla_modules: "all".into(),
        packs_directory: root.path().join("packs"),
        allow_nether: false,
        allow_end: false,
        ..BasicConfiguration::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.networking.bedrock.enabled = false;
    advanced.world.chunk = ChunkConfig::Anvil(AnvilChunkConfig::default());
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        crate::data::VanillaData::default(),
        Vec::new(),
    )
    .await?;
    let world = server.worlds.load().first().ok_or("overworld")?.clone();
    let chunk = BlockPos::new(224, 120, 147).chunk_position();
    world.level.loaded_chunks.insert(
        chunk,
        sculith_world::chunk::ChunkData::empty_sync(chunk.x, chunk.y),
    );
    let (read, write) = tokio::io::split(tokio::io::duplex(4096).0);
    let pending = PendingConnection::from_transport(
        Box::new(read),
        Box::new(write),
        std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        2,
        PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(&server),
    );
    let profile = GameProfile {
        id: uuid::Uuid::new_v4(),
        name: "Shopper".into(),
        properties: sculith_util::arc_cell::ArcCell::default(),
        profile_actions: None,
    };
    let client = JavaClient::from_pending(pending, profile.clone(), PlayerConfig::default());
    let player = Arc::new(Player::new(
        Arc::new(ClientPlatform::Java(client)),
        profile,
        PlayerConfig::default(),
        &world,
        GameMode::Survival,
    ));
    player.initial_spawn_complete.store(true, Relaxed);
    player.set_client_loaded(true);
    player.get_entity().set_pos(SHOP);
    world.players.store(Arc::new(vec![player.clone()]));
    Ok((server, world, player))
}

struct DenyOnce(AtomicBool);

impl EventHandler<InventoryOpenEvent> for DenyOnce {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut InventoryOpenEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.0.swap(false, Relaxed) {
                event.cancelled = true;
            }
        })
    }
}

fn check_previous_sale(merchant: &VillagerEntity, player: &Player) {
    let offers = merchant
        .offers
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(offers.len(), 1);
    assert_eq!(offers[0].uses, 1);
    assert_eq!(offers[0].output.0.item, &Item::ARROW);
    assert_eq!(merchant.xp.load(Relaxed), 79);
    assert_eq!(merchant.pending_trade_level.load(Relaxed), 3);
    assert_eq!(player.inventory.count_item(&Item::ARROW), 1);
}

fn check_map_ids(server: &Server, issued: &[MerchantOffer]) -> usize {
    let mut ids: Vec<_> = issued[1..]
        .iter()
        .filter_map(|offer| {
            offer
                .output
                .0
                .get_data_component::<MapIdImpl>()
                .map(|id| id.id)
        })
        .collect();
    ids.sort_unstable();
    assert!(!ids.is_empty());
    assert_eq!(ids, (0..ids.len() as i32).collect::<Vec<_>>());
    assert_eq!(server.map_manager.maps.len(), ids.len());
    ids.len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartographer_busy_promotion_survives_restart_and_veto_then_issues_maps_once() -> Result {
    let root = tempfile::tempdir()?;
    let (server, world, player) = shop(&root).await?;
    let merchant = VillagerEntity::new(Entity::new(world.clone(), SHOP, &EntityType::VILLAGER));
    merchant.set_villager_data(VillagerData::new(
        VillagerType::Plains,
        VillagerProfession::Cartographer,
        2,
    ));
    merchant.set_villager_data_finalized(true);
    merchant.xp.store(69, Relaxed);
    merchant
        .offers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(arrow_offer(3));
    assert!(merchant.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    screen(&player, |h| buy(h, &player, 12))?;

    // Level 3 selects two of compass, monument and trial chambers. Even if
    // compass rolled first it must not become the entire permanent promotion.
    let fence = &server.player_data_storage.checkpoint;
    let guard = fence.materialize_terrain().await;
    let probe = world.level.explorer_structure_referenced(
        BlockPos::new(224, 0, 80).chunk_position(),
        StructureKeys::TrialChambers,
    );
    merchant.villager_mob_tick();
    fence.terrain_materialized();
    drop(guard);
    assert!(probe.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock));
    player.close_handled_screen();
    check_previous_sale(&merchant, &player);
    assert!(server.map_manager.maps.is_empty());

    let mut saved = NbtCompound::new();
    merchant.write_nbt(&mut saved);
    drop(merchant);
    let loaded = load_entity(&EntityType::VILLAGER, SHOP, &saved, &world);
    let restored = loaded
        .cast_any()
        .downcast_ref::<VillagerEntity>()
        .ok_or("cartographer")?;
    check_previous_sale(restored, &player);
    let deny = Arc::new(DenyOnce(AtomicBool::new(true)));
    server.plugin_manager.register::<InventoryOpenEvent, _>(
        deny.clone(),
        EventPriority::Normal,
        true,
    );
    assert!(restored.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    assert!(!deny.0.load(Relaxed));
    assert!(!restored.is_trading.load(Relaxed));
    assert!(server.map_manager.maps.is_empty());
    assert!(
        world
            .custom_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_compound("sculith:explorer_map_starts")
            .is_none()
    );
    check_previous_sale(restored, &player);

    assert!(restored.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    let issued = screen(&player, |h| h.offers.clone())?;
    assert_eq!(issued.len(), 3);
    assert_eq!(issued[0].uses, 1);
    let map_count = check_map_ids(&server, &issued);
    assert_eq!(restored.pending_trade_level.load(Relaxed), 0);
    player.close_handled_screen();

    let mut saved = NbtCompound::new();
    restored.write_nbt(&mut saved);
    assert!(saved.get_int(super::super::PENDING_TRADE_LEVEL).is_none());
    let reloaded = load_entity(&EntityType::VILLAGER, SHOP, &saved, &world);
    let again = reloaded
        .cast_any()
        .downcast_ref::<VillagerEntity>()
        .ok_or("saved stock")?;
    assert!(again.mob_interact(&player, &mut ItemStack::EMPTY.clone()));
    screen(&player, |h| {
        assert_eq!(h.offers.len(), issued.len());
        for (actual, expected) in h.offers.iter().zip(&issued) {
            assert_eq!(actual.uses, expected.uses);
            assert!(actual.output.0.are_equal(expected.output.0.as_ref()));
        }
    })?;
    assert_eq!(again.xp.load(Relaxed), 79);
    assert_eq!(player.inventory.count_item(&Item::ARROW), 1);
    assert_eq!(server.map_manager.maps.len(), map_count);
    player.close_handled_screen();
    world.players.store(Arc::default());
    player.client.java().ok_or("Java client")?.close();
    server.shutdown().await;
    Ok(())
}

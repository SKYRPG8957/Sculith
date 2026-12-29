use super::*;
use crate::{
    entity::{
        EntityBase,
        item::ItemEntity,
        vehicle::{
            boat::BoatEntity,
            minecart::{MinecartEntity, hopper::HopperMinecart},
        },
    },
    plugin::{
        EventHandler,
        api::events::{EventPriority, vehicle::VehicleDestroyEvent},
    },
    server::Server,
};
use futures::future::BoxFuture;
use sculith_config::{
    AdvancedConfiguration, BasicConfiguration, TelemetryConfig,
    chunk::{AnvilChunkConfig, ChunkConfig},
};
use sculith_data::{
    damage::DamageType, data_component_impl::MapIdImpl, entity::EntityType, item::Item,
};
use sculith_util::{math::position::BlockPos, world_seed::Seed};
use sculith_world::chunk::ChunkData;
use std::sync::atomic::AtomicUsize;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CAMP: &str = "minecraft:chests/abandoned_camp_secret_chest";

fn pending() -> NbtCompound {
    let mut nbt = NbtCompound::new();
    nbt.put_string("LootTable", CAMP.to_owned());
    nbt.put_long("LootTableSeed", 4);
    nbt
}

#[test]
fn retained_vehicle_slots_survive_a_deferred_loot_save() {
    let cart = MinecartInventory::new(27);
    cart.read_nbt(&pending());
    cart.set_stack(26, ItemStack::new(3, &Item::DIAMOND));
    let mut saved = NbtCompound::new();
    cart.write_nbt(&mut saved);
    let restored = MinecartInventory::new(27);
    restored.read_nbt(&saved);
    assert!(restored.has_loot_table());
    assert!(
        restored
            .get_stack(26)
            .are_equal(&ItemStack::new(3, &Item::DIAMOND))
    );
    restored.read_nbt(&pending());
    assert!(restored.is_empty());
}

async fn start(root: &tempfile::TempDir) -> Result<Arc<Server>> {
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
    Ok(Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        crate::data::VanillaData::default(),
        Vec::new(),
    )
    .await?)
}

fn destroy(actor: &dyn EntityBase) -> bool {
    actor.damage_with_context(actor, 5.0, DamageType::GENERIC, None, None, None)
}

struct VetoOnce {
    cart: std::sync::Weak<MinecartEntity>,
    calls: Arc<AtomicUsize>,
}

impl EventHandler<VehicleDestroyEvent> for VetoOnce {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut VehicleDestroyEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(cart) = self.cart.upgrade() else {
                return;
            };
            if event.vehicle_id == cart.get_entity().entity_id
                && self.calls.fetch_add(1, Ordering::Relaxed) == 0
            {
                event.cancelled = true;
                assert!(cart.get_container_inventory().is_none());
                assert!(!destroy(cart.as_ref()));
            }
        })
    }
}

fn pending_vehicle(actor: &dyn EntityBase) {
    assert!(actor.get_entity().is_alive());
    let mut nbt = NbtCompound::new();
    actor.write_custom_nbt(&mut nbt);
    assert_eq!(nbt.get_string("LootTable"), Some(CAMP));
    assert_eq!(nbt.get_long("LootTableSeed"), Some(4));
    assert!(nbt.get("Items").is_none());
}

fn dropped(world: &World, item: &Item) -> Vec<ItemStack> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|entity| {
            let stack = entity
                .get_item_entity()?
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (stack.item == item).then(|| stack.clone())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vehicle_hoppers_and_destruction_retry_without_losing_or_duplicating_loot() -> Result {
    let root = tempfile::tempdir()?;
    let server = start(&root).await?;
    let world = server.worlds.load().first().cloned().ok_or("overworld")?;
    let chunk = BlockPos::new(224, 90, 145).chunk_position();
    world
        .level
        .loaded_chunks
        .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
    let entity = |x, kind: &'static EntityType| {
        Entity::new(world.clone(), Vector3::new(x, 90.0, 145.5), kind)
    };
    let cart = Arc::new(MinecartEntity::new(entity(
        224.5,
        &EntityType::CHEST_MINECART,
    )));
    let boat = Arc::new(BoatEntity::new(entity(226.5, &EntityType::OAK_CHEST_BOAT)));
    cart.read_custom_nbt(&pending());
    boat.read_custom_nbt(&pending());
    world.spawn_entity_non_save(cart.clone());
    world.spawn_entity_non_save(boat.clone());

    let hopper = HopperMinecart::new();
    hopper.read_nbt(&pending());
    let base = entity(230.5, &EntityType::HOPPER_MINECART);
    let loose = Arc::new(ItemEntity::new(
        entity(230.5, &EntityType::ITEM),
        ItemStack::new(1, &Item::DIAMOND),
    ));
    world.spawn_entity_non_save(loose.clone());
    let fence = &server.player_data_storage.checkpoint;
    let guard = fence.materialize_terrain().await;
    for actor in [cart.as_ref() as &dyn EntityBase, boat.as_ref()] {
        assert!(actor.get_container_inventory().is_none());
        assert!(!destroy(actor));
        pending_vehicle(actor);
    }
    hopper.tick(&base);
    fence.terrain_materialized();
    drop(guard);
    assert!(loose.get_entity().is_alive());
    assert!(hopper.inventory().has_loot_table() && hopper.inventory().is_empty());
    hopper.read_nbt(&NbtCompound::new());
    hopper.tick(&base);
    assert!(loose.get_entity().is_removed());
    assert_eq!(hopper.inventory().get_stack(0).item, &Item::DIAMOND);
    assert!(server.map_manager.maps.is_empty());
    assert!(dropped(&world, &Item::CHEST_MINECART).is_empty());
    assert!(dropped(&world, &Item::OAK_CHEST_BOAT).is_empty());

    let calls = Arc::new(AtomicUsize::new(0));
    server.plugin_manager.register::<VehicleDestroyEvent, _>(
        Arc::new(VetoOnce {
            cart: Arc::downgrade(&cart),
            calls: calls.clone(),
        }),
        EventPriority::Normal,
        true,
    );
    assert!(!destroy(cart.as_ref()));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    pending_vehicle(cart.as_ref());
    assert!(server.map_manager.maps.is_empty());

    // Lose the slot claim after the trial map was prepared. Neither
    // removal nor publication should succeed until the reader exits.
    let reader = cart
        .container()
        .ok_or("cart storage")?
        .items
        .try_read()
        .map_err(|_| "slots busy")?;
    assert!(!destroy(cart.as_ref()));
    drop(reader);
    pending_vehicle(cart.as_ref());
    assert!(server.map_manager.maps.is_empty());
    assert!(destroy(cart.as_ref()));
    assert!(cart.get_entity().is_removed());
    let _ = destroy(cart.as_ref());
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(dropped(&world, &Item::CHEST_MINECART).len(), 1);
    let maps = dropped(&world, &Item::BURIED_TRIAL_CHAMBERS_MAP);
    assert_eq!(maps.len(), 1);
    assert_eq!(
        maps[0]
            .get_data_component::<MapIdImpl>()
            .ok_or("cart map")?
            .id,
        0
    );

    let inventory = boat.get_container_inventory().ok_or("boat retry")?;
    let map = inventory.get_stack(19);
    assert_eq!(
        map.get_data_component::<MapIdImpl>().ok_or("boat map")?.id,
        1
    );
    assert!(destroy(boat.as_ref()));
    assert!(boat.get_entity().is_removed());
    assert!(inventory.is_empty());
    assert_eq!(dropped(&world, &Item::OAK_CHEST_BOAT).len(), 1);
    assert_eq!(dropped(&world, &Item::BURIED_TRIAL_CHAMBERS_MAP).len(), 2);
    assert_eq!(server.map_manager.maps.len(), 2);
    server.shutdown().await;
    Ok(())
}

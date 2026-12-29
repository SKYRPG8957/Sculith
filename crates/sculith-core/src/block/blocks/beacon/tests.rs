use super::BeaconBlock;
use crate::{
    block::{BlockBehaviour, BlockHitResult, NormalUseArgs},
    entity::player::Player,
    net::bedrock::mixed_content_session,
    server::Server,
    world::World,
};
use sculith_data::{
    Block, BlockDirection, effect::StatusEffect, item::Item, item_stack::ItemStack,
    screen::WindowType,
};
use sculith_inventory::{Inventory, screen_handler::SharedScreenHandler};
use sculith_protocol::{
    ServerPacket,
    bedrock::{
        network_item::{ContainerName, FullContainerName},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo,
            SItemStackRequest,
        },
    },
    codec::var_int::VarInt,
    java::server::play::{SSetBeacon, SlotActionType},
};
use sculith_util::{
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::Arc;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(10, 100, 11);

fn build(world: &Arc<World>, layers: i32) {
    for layer in 1..=layers {
        for dx in -layer..=layer {
            for dz in -layer..=layer {
                world
                    .level
                    .set_block_state(&POS.add(dx, -layer, dz), Block::IRON_BLOCK.default_state.id);
            }
        }
    }
    world.set_block_state(
        &POS,
        Block::BEACON.default_state.id,
        BlockFlags::FORCE_STATE,
    );
}

fn open(player: &Arc<Player>, server: &Server) -> Result<SharedScreenHandler> {
    let result = BeaconBlock.normal_use(NormalUseArgs {
        server,
        world: &player.world(),
        block: &Block::BEACON,
        position: &POS,
        player,
        hit: &BlockHitResult {
            face: &BlockDirection::Up,
            cursor_pos: &Vector3::new(0.5, 1.0, 0.5),
        },
    });
    assert!(result.consumes_action());
    let menu = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    Ok(menu)
}

fn state(menu: &SharedScreenHandler) -> Result<([i32; 3], u8)> {
    let mut guard = menu.try_lock().map_err(|_| "busy menu")?;
    assert_eq!(guard.window_type(), Some(WindowType::Beacon));
    guard.send_content_updates();
    let data = guard.get_behaviour();
    assert_eq!(data.slots.len(), 37);
    let properties = data.tracked_property_values.as_slice().try_into()?;
    Ok((properties, data.slots[0].get_stack().item_count))
}

fn pay(player: &Player, menu: &SharedScreenHandler) -> Result<()> {
    player
        .inventory
        .set_slot(0, ItemStack::new(3, &Item::EMERALD));
    let mut guard = menu.try_lock().map_err(|_| "busy menu")?;
    let payment = &guard.get_behaviour().slots[0];
    assert!(!payment.can_insert(&ItemStack::new(1, &Item::STONE)));
    // Shift-click moves a stack intact. Pick up the stack, pay one and
    // return the remaining emeralds to the original hotbar slot.
    guard.on_slot_click(28, 0, SlotActionType::Pickup, player);
    guard.on_slot_click(0, 1, SlotActionType::Pickup, player);
    guard.on_slot_click(28, 0, SlotActionType::Pickup, player);
    let paid = guard.get_behaviour().slots[0].get_stack();
    assert_eq!((paid.item.id, paid.item_count), (Item::EMERALD.id, 1));
    assert_eq!(player.inventory.get_slot(0).item_count, 2);
    Ok(())
}

fn select_java(player: &Arc<Player>, mut bytes: &[u8]) -> Result<()> {
    let packet = SSetBeacon::read(&mut bytes, &JavaMinecraftVersion::V_26_3)?;
    assert!(bytes.is_empty());
    player
        .client
        .java()
        .ok_or("missing Java client")?
        .handle_set_beacon(player, &packet);
    Ok(())
}

fn tick(world: &Arc<World>, age: i64) -> Result<()> {
    let mut time = world.level_time.try_lock().map_err(|_| "busy clock")?;
    time.world_age = age;
    time.time_of_day = 1;
    drop(time);
    world.get_block_entity(&POS).ok_or("no beacon")?.tick(world);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewers_share_effects_but_pay_from_separate_beacon_slots() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    build(&world, 4);
    let java_menu = open(&java, &server)?;
    let bedrock_menu = open(&bedrock, &server)?;
    assert_eq!(state(&java_menu)?, ([4, 0, 0], 0));
    pay(&java, &java_menu)?;
    assert_eq!(state(&bedrock_menu)?, ([4, 0, 0], 0));

    // Both optional IDs are present and both encode Speed (registry ID zero).
    select_java(&java, &[1, 0, 1, 0])?;
    assert_eq!(state(&java_menu)?, ([4, 1, 1], 0));
    assert_eq!(state(&bedrock_menu)?, ([4, 1, 1], 0));
    tick(&world, 79)?;
    assert!(!java.has_effect(&StatusEffect::SPEED));
    world
        .level
        .set_block_state(&POS.up(), Block::STONE.default_state.id);
    tick(&world, 80)?;
    assert!(!java.has_effect(&StatusEffect::SPEED));
    world
        .level
        .set_block_state(&POS.up(), Block::GLASS.default_state.id);
    tick(&world, 160)?;
    for player in [&bedrock, &java] {
        let speed = player.get_effect(&StatusEffect::SPEED).ok_or("no speed")?;
        assert_eq!((speed.amplifier, speed.duration), (1, 340));
    }

    pay(&bedrock, &bedrock_menu)?;
    let payment = bedrock_menu
        .try_lock()
        .map_err(|_| "busy menu")?
        .get_behaviour()
        .slots[0]
        .get_stack();
    client.handle_item_stack_request(
        &bedrock,
        SItemStackRequest {
            requests: vec![ItemStackRequest {
                request_id: VarInt(-3),
                actions: vec![
                    Action::BeaconPayment {
                        primary_effect_id: VarInt(3),
                        secondary_effect_id: VarInt(10),
                    },
                    Action::Destroy {
                        count: 1,
                        source: ItemStackRequestSlotInfo {
                            container_name: FullContainerName {
                                container_name: ContainerName::BeaconPayment,
                                dynamic_id: None,
                            },
                            slot_id: 27,
                            stack_id: payment.uid.get(),
                        },
                    },
                ],
                filter_strings: Vec::new(),
                filter_cause: 0,
            }],
        },
    );
    assert_eq!(state(&bedrock_menu)?, ([4, 3, 10], 0));
    assert_eq!(state(&java_menu)?, ([4, 3, 10], 0));
    let nbt = world.get_block_entity_nbt(&POS).ok_or("missing state")?;
    assert_eq!(nbt.get_string("primary_effect"), Some("minecraft:haste"));
    assert_eq!(
        nbt.get_string("secondary_effect"),
        Some("minecraft:regeneration")
    );
    tick(&world, 240)?;
    for player in [&java, &bedrock] {
        assert!(player.has_effect(&StatusEffect::HASTE));
        assert!(player.has_effect(&StatusEffect::REGENERATION));
        assert!(!player.has_effect(&StatusEffect::MINING_FATIGUE));
    }
    bedrock.close_handled_screen();
    java.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_and_cancelled_beacons_only_count_successful_opens() -> Result<()> {
    use crate::{
        block::entities::beacon::BeaconBlockEntity,
        plugin::{
            BoxFuture, EventHandler,
            api::events::{EventPriority, inventory::inventory_open::InventoryOpenEvent},
        },
    };
    use sculith_data::{data_component_impl::LockImpl, statistic::CustomStatistic};
    use sculith_nbt::tag::NbtTag;

    struct DenyOpen;

    impl EventHandler<InventoryOpenEvent> for DenyOpen {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut InventoryOpenEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                event.cancelled = true;
            })
        }
    }

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    build(&world, 1);
    let block = world.get_block_entity(&POS).ok_or("missing beacon")?;
    let beacon = block
        .as_any()
        .downcast_ref::<BeaconBlockEntity>()
        .ok_or("wrong block")?;
    let count = |p: &Player| p.get_custom_stat(CustomStatistic::InteractWithBeacon);
    let lock = LockImpl::read_data(&NbtTag::String("Key".into())).ok_or("invalid lock")?;
    *beacon.metadata.lock.try_lock().map_err(|_| "busy lock")? = Some(lock);
    for player in [&bedrock, &java] {
        open(player, &server)?;
        assert!(player.open_container_pos.load().is_none());
        assert_eq!(count(player), 0);
    }
    *beacon.metadata.lock.try_lock().map_err(|_| "busy lock")? = None;
    for player in [&bedrock, &java] {
        open(player, &server)?;
        assert_eq!(player.open_container_pos.load(), Some(POS));
        assert_eq!(count(player), 1);
        player.close_handled_screen();
    }
    server.plugin_manager.register::<InventoryOpenEvent, _>(
        Arc::new(DenyOpen),
        EventPriority::Normal,
        true,
    );
    for player in [&bedrock, &java] {
        open(player, &server)?;
        assert!(player.open_container_pos.load().is_none());
        assert_eq!(count(player), 1);
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_or_stale_selection_keeps_the_payment_until_close() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_, java], client) = mixed_content_session(&root, "all").await;
    build(&world, 1);
    let menu = open(&java, &server)?;
    pay(&java, &menu)?;
    // Strength requires three layers, and a second Speed requires four.
    for bytes in [&[1, 4, 0][..], &[1, 0, 1, 0][..]] {
        select_java(&java, bytes)?;
        assert_eq!(state(&menu)?, ([1, 0, 0], 1));
    }
    world.set_block_state(&POS, Block::AIR.default_state.id, BlockFlags::FORCE_STATE);
    build(&world, 1);
    select_java(&java, &[1, 2, 0])?;
    assert_eq!(state(&menu)?, ([1, 0, 0], 1));
    java.close_handled_screen();
    assert_eq!(java.inventory.count(&Item::EMERALD), 3);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_beam_keeps_the_last_tier_and_downgrades_preserve_paid_powers() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_, java], client) = mixed_content_session(&root, "all").await;
    build(&world, 4);
    let roof = |block: &Block| {
        world
            .level
            .set_block_state(&POS.up(), block.default_state.id)
    };
    roof(&Block::STONE);
    let menu = open(&java, &server)?;
    pay(&java, &menu)?;
    select_java(&java, &[1, 4, 1, 4])?; // Strength II
    assert_eq!(state(&menu)?, ([0, 0, 0], 1));

    roof(&Block::GLASS);
    tick(&world, 80)?;
    assert_eq!(state(&menu)?, ([4, 0, 0], 1));
    roof(&Block::STONE);
    world
        .level
        .set_block_state(&POS.add(2, -2, 2), Block::AIR.default_state.id);
    tick(&world, 160)?;
    // The menu still offers tier four. Payment changes the selection, but
    // the beam must be unobstructed before a player receives any effect.
    select_java(&java, &[1, 4, 1, 4])?;
    assert_eq!(state(&menu)?, ([4, 5, 5], 0));
    tick(&world, 240)?;
    assert!(!java.has_effect(&StatusEffect::STRENGTH));

    roof(&Block::AIR);
    tick(&world, 320)?;
    assert_eq!(state(&menu)?, ([1, 5, 5], 0));
    let effect = java
        .get_effect(&StatusEffect::STRENGTH)
        .ok_or("no strength")?;
    assert_eq!((effect.amplifier, effect.duration), (0, 220));
    pay(&java, &menu)?;
    select_java(&java, &[1, 4, 0])?;
    assert_eq!(state(&menu)?, ([1, 5, 5], 1));
    java.close_handled_screen();
    assert_eq!(java.inventory.count(&Item::EMERALD), 3);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

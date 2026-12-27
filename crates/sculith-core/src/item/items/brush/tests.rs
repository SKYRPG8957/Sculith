use crate::plugin::api::events::world::LootGenerateEvent;
use crate::{
    block::{
        OnScheduledTickArgs,
        blocks::brushable_block::BrushableBlock,
        entities::{BlockEntity, brushable_block::BrushableBlockBlockEntity},
    },
    entity::{EntityBase, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            block::block_brush::BlockBrushEvent,
            entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
        },
    },
    server::Server,
    world::{World, loot::LootContextParameters},
};
use sculith_data::{
    Block, block_properties::SuspiciousSandLikeProperties, item::Item, item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    ConnectionState,
    bedrock::{
        network_item::NetworkItemDescriptor,
        server::inventory_transaction::{
            HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::server::play::SUseItemOn,
};
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicBool, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const TARGET: BlockPos = BlockPos::new(10, 99, 10);

fn begin(server: &Arc<Server>, player: &Arc<Player>, hand: Hand) {
    player.living_entity.clear_active_hand();
    player.gamemode.store(GameMode::Survival);
    player.get_entity().set_pos(Vector3::new(10.5, 100.0, 10.5));
    player.get_entity().set_rotation(0.0, 90.0);
    player
        .inventory
        .set_stack_in_hand(hand, ItemStack::new(1, &Item::BRUSH));
    let point = Vector3::new(0.5, 1.0, 0.5);
    if let Some(client) = player.client.bedrock() {
        let in_hand = NetworkItemDescriptor::for_protocol(
            &player.inventory.get_stack_in_hand(hand),
            client.protocol_version.load(Relaxed) == 2225,
        );
        client.handle_inventory_action(
            player,
            SInventoryTransaction {
                legacy_request_id: VarInt(0),
                legacy_set_item_slots: vec![],
                has_value: false,
                actions: vec![],
                transaction_type: VarUInt(2),
                transaction_data: TransactionData::UseItem(UseItemTransactionData {
                    action_type: VarInt(0),
                    trigger_type: 1,
                    block_position: TARGET,
                    block_face: 1,
                    hot_bar_slot: VarInt(i32::from(player.inventory.get_selected_slot())),
                    hand: if hand == Hand::Right {
                        HandSlot::Mainhand
                    } else {
                        HandSlot::Offhand
                    },
                    item_in_hand: in_hand,
                    player_position: player.position().to_f32_lossy(),
                    click_position: point,
                    block_runtime_id: VarUInt(0),
                    client_prediction: 1,
                    client_cooldown_state: 0,
                }),
            },
        );
    } else if let Some(client) = player.client.java() {
        let packet = SUseItemOn {
            hand: VarInt(i32::from(hand == Hand::Left)),
            position: TARGET,
            face: VarInt(1),
            cursor_pos: point,
            inside_block: false,
            is_against_world_border: false,
            sequence: VarInt(1),
        };
        assert!(client.handle_use_item_on(player, &packet, server).is_ok());
    }
}

fn install(world: &Arc<World>, block: &Block, tag: &NbtCompound) {
    world.set_block_state(
        &TARGET.down(),
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    world.set_block_state(&TARGET, block.default_state.id, BlockFlags::NOTIFY_ALL);
    world.add_block_entity(Arc::new(BrushableBlockBlockEntity::from_nbt(tag, TARGET)));
}

fn time(world: &World, tick: i64) {
    world
        .level_time
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .world_age = tick;
}

fn use_tick(server: &Server, player: &Player, elapsed: i32) {
    let item = player
        .living_entity
        .item_in_use
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(stack) = item {
        server
            .item_registry
            .on_use_tick(&stack, player, 201 - elapsed);
    }
}

fn saved(world: &World) -> std::result::Result<NbtCompound, &'static str> {
    world
        .level
        .read_chunk_sync(&TARGET.chunk_position(), |chunk| {
            chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&TARGET)
                .cloned()
        })
        .flatten()
        .ok_or("missing saved brush actor")
}

fn emerald() -> NbtCompound {
    let mut tag = NbtCompound::new();
    let mut stack = NbtCompound::new();
    ItemStack::new(1, &Item::EMERALD).write_item_stack(&mut stack);
    tag.put_compound("item", stack);
    tag
}

fn drops(world: &World) -> Vec<ItemStack> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|actor| actor.get_item_entity())
        .map(|item| {
            item.get_item_stack()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_brush_shares_ten_strokes_and_charges_only_the_finishing_hand() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    for (round, (protocol, version, block, replacement, java_first)) in [
        (
            2225,
            JavaMinecraftVersion::V_26_3,
            &Block::SUSPICIOUS_SAND,
            &Block::SAND,
            true,
        ),
        (
            2259,
            JavaMinecraftVersion::V_26_4,
            &Block::SUSPICIOUS_GRAVEL,
            &Block::GRAVEL,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        client.protocol_version.store(protocol, Relaxed);
        connection.version.store(version);
        install(&world, block, &emerald());
        begin(&server, &java, Hand::Left);
        begin(&server, &bedrock, Hand::Right);
        assert_eq!(world.get_block_state_id(&TARGET), block.default_state.id);
        let first = if java_first { &java } else { &bedrock };
        let second = if java_first { &bedrock } else { &java };
        let start = world.get_world_age();
        for elapsed in 1..=95 {
            time(&world, start + i64::from(elapsed));
            use_tick(&server, first, elapsed);
            use_tick(&server, second, elapsed);
            if elapsed < 95 {
                let hits = (elapsed + 5) / 10;
                let expected = match hits {
                    0 => 0,
                    1 | 2 => 1,
                    3..=5 => 2,
                    _ => 3,
                };
                let stage =
                    SuspiciousSandLikeProperties::from_state_id(world.get_block_state_id(&TARGET))
                        .dusted;
                assert_eq!(stage, expected, "tick {elapsed}");
                assert_eq!(
                    saved(&world)?.get_int("hits").unwrap_or(0),
                    hits,
                    "tick {elapsed}"
                );
            }
        }
        assert_eq!(
            world.get_block_state_id(&TARGET),
            replacement.default_state.id
        );
        assert!(world.get_block_entity(&TARGET).is_none());
        let after = drops(&world);
        assert_eq!(after.len(), round + 1);
        assert!(
            after
                .iter()
                .all(|stack| stack.item == &Item::EMERALD && stack.item_count == 1)
        );
        assert_eq!(
            java.inventory.get_stack_in_hand(Hand::Left).get_damage(),
            i32::from(java_first)
        );
        assert_eq!(
            bedrock.inventory.held_item().get_damage(),
            i32::from(!java_first)
        );
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}
fn actor_state(world: &World, count: i32) -> Result {
    let actor = world
        .get_block_entity(&TARGET)
        .ok_or("missing brush actor")?;
    let java = actor.chunk_data_nbt().ok_or("missing Java update")?;
    let bedrock = actor
        .bedrock_block_actor_data(world.get_block_state_id(&TARGET))
        .ok_or("missing Bedrock update")?;
    for public in [&java, &bedrock] {
        for field in [
            "LootTable",
            "LootTableSeed",
            "SculithBrushCooldown",
            "SculithBrushReset",
            "hits",
        ] {
            assert!(!public.child_tags.contains_key(field));
        }
    }
    assert_eq!(bedrock.get_string("id"), Some("BrushableBlock"));
    assert_eq!(bedrock.get_int("brush_count"), Some(count));
    assert_eq!(
        bedrock.get_byte("brush_direction"),
        Some(if count == 0 { 6 } else { 1 })
    );
    assert_eq!(java.get_compound("item").is_some(), count != 0);
    assert_eq!(java.get_byte("hit_direction"), (count > 0).then_some(1));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn six_real_tables_unpack_once_and_keep_hidden_loot_across_reset_and_reload() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    client.set_player(player.clone());
    for (name, block) in [
        ("desert_well", &Block::SUSPICIOUS_SAND),
        ("desert_pyramid", &Block::SUSPICIOUS_SAND),
        ("ocean_ruin_warm", &Block::SUSPICIOUS_SAND),
        ("ocean_ruin_cold", &Block::SUSPICIOUS_GRAVEL),
        ("trail_ruins_common", &Block::SUSPICIOUS_GRAVEL),
        ("trail_ruins_rare", &Block::SUSPICIOUS_GRAVEL),
    ] {
        let key = format!("minecraft:archaeology/{name}");
        let table = world
            .get_loot_table(&key)
            .ok_or("missing archaeology table")?;
        let seed = 4321;
        let expected = table
            .generate_loot_with_context(
                seed,
                &LootContextParameters {
                    world: Some(&world),
                    ..Default::default()
                },
            )
            .into_iter()
            .next()
            .ok_or("archaeology table produced no item")?;
        let mut tag = NbtCompound::new();
        tag.put_string("LootTable", key.clone());
        tag.put_long("LootTableSeed", seed);
        install(&world, block, &tag);
        let initial = saved(&world)?;
        assert_eq!(initial.get_string("LootTable"), Some(key.as_str()));
        assert_eq!(initial.get_long("LootTableSeed"), Some(seed));
        actor_state(&world, 0)?;
        begin(&server, &player, Hand::Right);
        let start = world.get_world_age();
        for elapsed in [5, 15, 25] {
            time(&world, start + i64::from(elapsed));
            use_tick(&server, &player, elapsed);
        }
        actor_state(&world, 3)?;
        let open = saved(&world)?;
        assert!(open.get_string("LootTable").is_none());
        let revealed = open
            .get_compound("item")
            .and_then(ItemStack::read_item_stack)
            .ok_or("missing cached loot")?;
        assert!(revealed.are_equal(&expected), "{name}");
        player.living_entity.clear_active_hand();
        world.add_block_entity(Arc::new(BrushableBlockBlockEntity::from_nbt(&open, TARGET)));
        let behaviour = server
            .block_registry
            .block_behaviour(block.id)
            .ok_or("missing brush block behaviour")?;
        for (elapsed, count) in [(64, 3), (65, 1), (68, 1), (69, 0)] {
            time(&world, start + elapsed);
            behaviour.on_scheduled_tick(OnScheduledTickArgs {
                world: &world,
                block,
                position: &TARGET,
            });
            actor_state(&world, count)?;
        }
        let closed = saved(&world)?;
        assert!(
            closed
                .get_compound("item")
                .and_then(ItemStack::read_item_stack)
                .is_some_and(|stack| stack.are_equal(&expected))
        );
        assert_eq!(world.get_block_state_id(&TARGET), block.default_state.id);
        assert!(drops(&world).is_empty());
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[derive(Default)]
struct Veto {
    stroke: AtomicBool,
    reward: AtomicBool,
    entity: AtomicBool,
}
impl EventHandler<BlockBrushEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockBrushEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.stroke.load(Relaxed);
        })
    }
}
impl EventHandler<EntitySpawnEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // A callback may attempt the very same final stroke.
            BrushableBlock::brush(&event.world, &TARGET, &Block::SUSPICIOUS_SAND);
            event.cancelled = self.entity.load(Relaxed);
        })
    }
}
impl EventHandler<ItemSpawnEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.reward.load(Relaxed);
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn veto_stale_brush_and_unseeded_blocks_cannot_create_or_destroy_rewards() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    client.set_player(player.clone());
    let veto = Arc::new(Veto::default());
    server
        .plugin_manager
        .register::<BlockBrushEvent, _>(veto.clone(), EventPriority::Normal, true);
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    server
        .plugin_manager
        .register::<ItemSpawnEvent, _>(veto.clone(), EventPriority::Normal, true);
    install(&world, &Block::SUSPICIOUS_SAND, &NbtCompound::new());
    begin(&server, &player, Hand::Right);
    for elapsed in (5..=95).step_by(10) {
        time(&world, i64::from(elapsed));
        use_tick(&server, &player, elapsed);
    }
    assert_eq!(world.get_block(&TARGET), &Block::SAND);
    assert!(drops(&world).is_empty());
    install(&world, &Block::SUSPICIOUS_SAND, &emerald());
    begin(&server, &player, Hand::Right);
    veto.stroke.store(true, Relaxed);
    time(&world, 105);
    use_tick(&server, &player, 5);
    assert_eq!(saved(&world)?.get_int("hits").unwrap_or(0), 0);
    veto.stroke.store(false, Relaxed);
    for elapsed in (15..=95).step_by(10) {
        time(&world, 100 + i64::from(elapsed));
        use_tick(&server, &player, elapsed);
    }
    veto.reward.store(true, Relaxed);
    time(&world, 205);
    use_tick(&server, &player, 105);
    assert_eq!(saved(&world)?.get_int("hits"), Some(9));
    assert_eq!(player.inventory.held_item().get_damage(), 0);
    assert!(drops(&world).is_empty());
    veto.reward.store(false, Relaxed);
    veto.entity.store(true, Relaxed);
    time(&world, 215);
    use_tick(&server, &player, 115);
    assert_eq!(saved(&world)?.get_int("hits"), Some(9));
    assert_eq!(player.inventory.held_item().get_damage(), 0);
    assert!(drops(&world).is_empty());
    veto.entity.store(false, Relaxed);
    player
        .inventory
        .set_held_item(ItemStack::new(1, &Item::BRUSH));
    time(&world, 225);
    use_tick(&server, &player, 125);
    assert_eq!(saved(&world)?.get_int("hits"), Some(9));
    assert!(drops(&world).is_empty());
    begin(&server, &player, Hand::Right);
    time(&world, 235);
    use_tick(&server, &player, 5);
    assert_eq!(world.get_block(&TARGET), &Block::SAND);
    assert_eq!(drops(&world).len(), 1);
    assert_eq!(player.inventory.held_item().get_damage(), 1);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_content_cannot_consume_saved_loot_even_through_a_direct_stroke() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "none").await;
    client.set_player(player.clone());
    assert!(!server.content.item(&Item::BRUSH));
    let block = &Block::SUSPICIOUS_GRAVEL;
    install(&world, block, &emerald());
    let original = saved(&world)?;
    begin(&server, &player, Hand::Right);
    for elapsed in (5..=95).step_by(10) {
        time(&world, i64::from(elapsed));
        use_tick(&server, &player, elapsed);
        BrushableBlock::brush(&world, &TARGET, block);
    }
    assert_eq!(world.get_block(&TARGET), block);
    assert_eq!(saved(&world)?, original);
    assert!(drops(&world).is_empty());
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

struct Redirect {
    world: Arc<World>,
    calls: std::sync::atomic::AtomicUsize,
}
impl EventHandler<LootGenerateEvent> for Redirect {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut LootGenerateEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Relaxed);
            if call == 0 {
                event.cancelled = true;
                return;
            }
            if call == 1
                && let Some(actor) = self.world.get_block_entity(&TARGET)
                && let Some(brush) = actor.as_any().downcast_ref::<BrushableBlockBlockEntity>()
            {
                *brush
                    .loot_table_seed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = 9;
                self.world.update_block_entity(&actor);
            }
            // Re-entry cannot advance the reserved site or consume its deferred seed.
            BrushableBlock::brush(&self.world, &TARGET, &Block::SUSPICIOUS_GRAVEL);
            event.loot_table = "test:excavate".to_owned();
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn brush_loot_hooks_preserve_vetoes_and_edits_and_redirect_only_once() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    client.set_player(player.clone());
    let plugin = Arc::new(Redirect {
        world: world.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    server.plugin_manager.register::<LootGenerateEvent, _>(
        plugin.clone(),
        EventPriority::Normal,
        true,
    );
    let table = crate::data::datapack::loot_table_loader::parse_loot_table(
        r#"{"pools":[{"entries":[{"type":"minecraft:item","name":"minecraft:diamond"}]}]}"#,
    )
    .ok_or("invalid redirect table")?;
    server
        .datapack_manager
        .insert_loot_table("test:excavate".to_owned(), Arc::new(table));
    let name = "minecraft:archaeology/ocean_ruin_cold";
    let mut tag = NbtCompound::new();
    tag.put_string("LootTable", name.to_owned());
    tag.put_long("LootTableSeed", 5);
    install(&world, &Block::SUSPICIOUS_GRAVEL, &tag);
    begin(&server, &player, Hand::Right);
    for (elapsed, seed) in [(5, 5), (15, 9)] {
        time(&world, i64::from(elapsed));
        use_tick(&server, &player, elapsed);
        let current = saved(&world)?;
        assert_eq!(current.get_string("LootTable"), Some(name));
        assert_eq!(current.get_long("LootTableSeed"), Some(seed));
        assert!(current.get_int("hits").is_none());
    }
    for elapsed in (25..=115).step_by(10) {
        time(&world, i64::from(elapsed));
        use_tick(&server, &player, elapsed);
    }
    assert_eq!(world.get_block(&TARGET), &Block::GRAVEL);
    assert_eq!(plugin.calls.load(Relaxed), 3);
    let items = drops(&world);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].item, &Item::DIAMOND);
    assert_eq!(player.inventory.held_item().get_damage(), 1);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

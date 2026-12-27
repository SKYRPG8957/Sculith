use super::FishingBobberEntity;
use crate::{
    entity::{EntityBase, experience_orb::ExperienceOrbEntity, item::ItemEntity, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        entity::entity_spawn::EntitySpawnEvent,
        player::fish::{PlayerFishEvent, PlayerFishState},
    },
    server::Server,
    world::{
        World,
        loot::{LootContextParameters, generate_loot_with_context},
    },
};
use sculith_data::{
    Block, Enchantment, block_properties::WaterLikeProperties, entity::EntityType, item::Item,
    item_stack::ItemStack, statistic::StatisticCategory,
};
use sculith_protocol::{
    bedrock::{
        client::set_actor_data::{MetadataValue, entity_data_key},
        network_item::NetworkItemDescriptor,
        server::inventory_transaction::{
            HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::server::play::SUseItem,
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use uuid::Uuid;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const SURFACE: BlockPos = BlockPos::new(10, 99, 10);
const SET: BlockFlags = BlockFlags::NOTIFY_LISTENERS.union(BlockFlags::UPDATE_KNOWN_SHAPE);

fn pool(world: &Arc<World>) {
    for x in 8..=12 {
        for z in 8..=12 {
            for y in 98..=99 {
                world.set_block_state(&BlockPos::new(x, y, z), Block::WATER.default_state.id, SET);
            }
        }
    }
}

fn rod() -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::FISHING_ROD);
    stack.add_enchantment(&Enchantment::LURE, 3);
    stack.add_enchantment(&Enchantment::LUCK_OF_THE_SEA, 3);
    stack
}

fn use_rod(server: &Arc<Server>, player: &Arc<Player>, trigger: u8) {
    if let Some(client) = player.client.bedrock() {
        let in_hand = NetworkItemDescriptor::for_protocol(
            &player.inventory.held_item(),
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
                    action_type: VarInt(1),
                    trigger_type: trigger,
                    block_position: SURFACE,
                    block_face: 1,
                    hot_bar_slot: VarInt(i32::from(player.inventory.get_selected_slot())),
                    hand: HandSlot::Mainhand,
                    item_in_hand: in_hand,
                    player_position: player.position().to_f32_lossy(),
                    click_position: Vector3::new(0.5, 1.0, 0.5),
                    block_runtime_id: VarUInt(0),
                    client_prediction: 1,
                    client_cooldown_state: 0,
                }),
            },
        );
    } else if let Some(client) = player.client.java() {
        client.handle_use_item(
            player,
            &SUseItem {
                hand: VarInt(0),
                sequence: VarInt(1),
                yaw: 0.0,
                pitch: 0.0,
            },
            server,
        );
    }
}

fn hook(world: &World, player: &Player) -> Option<Arc<dyn EntityBase>> {
    world.get_entity_by_id(player.fishing_bobber.load(Relaxed))
}

fn uses(player: &Player) -> i32 {
    player.get_stat(StatisticCategory::Used, i32::from(Item::FISHING_ROD.id))
}

fn rewards(world: &World) -> (Vec<Uuid>, i32) {
    let mut items = Vec::new();
    let mut xp = 0;
    for actor in world
        .entities
        .load()
        .iter()
        .filter(|a| !a.get_entity().is_removed())
    {
        if let Some(item) = actor.cast_any().downcast_ref::<ItemEntity>() {
            assert!(
                item.try_spawn_stack()
                    .is_some_and(|stack| !stack.is_empty())
            );
            items.push(actor.get_entity().entity_uuid);
        }
        if let Some(orb) = actor.cast_any().downcast_ref::<ExperienceOrbEntity>() {
            xp += orb.regional_pickup_amount().unwrap_or_default();
        }
    }
    (items, xp)
}

fn land(bobber: &FishingBobberEntity, server: &Server) {
    // Skip the launch arc, but enter the water through the real projectile tick.
    // Deliberately leave touching_water at its default false.
    bobber.entity.set_pos(SURFACE.to_centered_f64());
    bobber.entity.set_velocity(Vector3::default());
    bobber.tick(bobber, server);
    assert!(bobber.entity.is_in_water());
    bobber.wait_countdown.store(1, Relaxed);
}

fn await_bite(bobber: &FishingBobberEntity, server: &Server) {
    for _ in 0..400 {
        bobber.tick(bobber, server);
        if bobber.bite_countdown.load(Relaxed) > 0 {
            break;
        }
    }
    assert!((20..=40).contains(&bobber.bite_countdown.load(Relaxed)));
    assert!(bobber.entity.pos.load().y > 99.0);
    assert!(!bobber.in_ground.load(Relaxed));
}

type Notice = (PlayerFishState, Uuid, Option<Uuid>);

#[derive(Default)]
struct Events {
    log: Mutex<Vec<Notice>>,
    deny_cast: AtomicBool,
    deny_catch: AtomicBool,
    deny_spawn: AtomicBool,
    replace: AtomicBool,
}

impl Events {
    fn register(server: &Server) -> Arc<Self> {
        let events = Arc::new(Self::default());
        server.plugin_manager.register::<PlayerFishEvent, _>(
            events.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            events.clone(),
            EventPriority::Normal,
            true,
        );
        events
    }
}

impl EventHandler<PlayerFishEvent> for Events {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerFishEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((event.state, event.hook_uuid, event.caught_uuid));
            match event.state {
                PlayerFishState::Fishing => event.cancelled = self.deny_cast.load(Relaxed),
                PlayerFishState::CaughtFish => {
                    event.exp_to_drop = 7;
                    event.cancelled = self.deny_catch.load(Relaxed);
                    if self.replace.load(Relaxed) {
                        event.player.inventory.set_held_item(rod());
                    }
                }
                _ => {}
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Events {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.deny_spawn.load(Relaxed) {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packet_cast_bobs_bites_and_reels_one_item_and_xp_on_both_editions() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, _) = mixed_content_session(&dir, "fishing").await;
    pool(&world);
    let events = Events::register(&server);
    for (index, player) in players.iter().enumerate() {
        player.inventory.set_held_item(rod());
        use_rod(&server, player, 1);
        let actor = hook(&world, player).ok_or("no hook after cast")?;
        let hook = actor
            .cast_any()
            .downcast_ref::<FishingBobberEntity>()
            .ok_or("wrong hook")?;
        assert_eq!(hook.entity.data.load(Relaxed), player.entity_id());
        let meta = hook.entity_bedrock_spawn_metadata().ok_or("no metadata")?;
        assert!(
            matches!(meta.0.get(&entity_data_key::OWNER), Some(MetadataValue::Int64(id)) if *id == i64::from(player.entity_id()))
        );
        assert!(matches!(
            meta.0.get(&entity_data_key::TARGET),
            Some(MetadataValue::Int64(0))
        ));
        assert!(matches!(
            meta.0.get(&entity_data_key::HEIGHT),
            Some(MetadataValue::Float(0.5))
        ));
        assert!(hook.wait_countdown.load(Relaxed) <= 300);
        if player.client.bedrock().is_some() {
            use_rod(&server, player, 2);
            assert_eq!(player.fishing_bobber.load(Relaxed), hook.entity.entity_id);
        }
        land(hook, &server);
        await_bite(hook, &server);
        use_rod(&server, player, 1);
        assert!(hook.entity.is_removed());
        assert_eq!(player.fishing_bobber.load(Relaxed), -1);
        assert_eq!(uses(player), 1);
        assert_eq!(player.inventory.held_item().get_damage(), 1);
        let (items, xp) = rewards(&world);
        assert_eq!(items.len(), index + 1);
        assert_eq!(xp, 7 * (index as i32 + 1));
        let log = std::mem::take(&mut *events.log.lock().unwrap_or_else(PoisonError::into_inner));
        assert_eq!(log.len(), 3);
        assert!(
            log.iter()
                .all(|(_, uuid, _)| *uuid == hook.entity.entity_uuid)
        );
        assert!(log[0].0 == PlayerFishState::Fishing);
        assert!(log[1].0 == PlayerFishState::Bite);
        assert!(log[2].0 == PlayerFishState::CaughtFish);
        assert!(log[2].2.is_some_and(|caught| items.contains(&caught)));
        assert_eq!(hook.reel_in(player, &player.inventory.held_item()), 0);
        assert_eq!(rewards(&world).1, xp);
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn treasure_requires_consecutive_uniform_source_layers_and_clear_surface() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], _) = mixed_content_session(&dir, "all").await;
    pool(&world);
    player.inventory.set_held_item(rod());
    use_rod(&server, &player, 1);
    let hook = hook(&world, &player).ok_or("no hook")?;
    hook.get_entity().set_pos(SURFACE.to_centered_f64());
    let has_treasure = || {
        // At this synthetic luck both non-treasure pools have zero weight.
        let params = LootContextParameters {
            position: Some(hook.get_entity().pos.load()),
            this_entity: Some(hook.as_ref()),
            world: Some(&world),
            tool: Some(rod()),
            luck: 100.0,
            ..Default::default()
        };
        !generate_loot_with_context(&sculith_data::loot_table::GAMEPLAY_FISHING, 47, &params)
            .is_empty()
    };
    assert!(has_treasure());
    let corner = BlockPos::new(8, 99, 12);
    world.set_block_state(&corner.up(), Block::LILY_PAD.default_state.id, SET);
    assert!(has_treasure());
    world.set_block_state(&corner.up().up(), Block::STONE.default_state.id, SET);
    assert!(!has_treasure());
    world.set_block_state(&corner.up().up(), Block::AIR.default_state.id, SET);
    world.set_block_state(&corner.up(), Block::AIR.default_state.id, SET);
    world.set_block_state(&corner.down(), Block::AIR.default_state.id, SET);
    assert!(!has_treasure());
    world.set_block_state(&corner.down(), Block::WATER.default_state.id, SET);
    world.set_block_state(
        &corner,
        WaterLikeProperties { level: 1 }.to_state_id(&Block::WATER),
        SET,
    );
    assert!(!has_treasure());
    world.set_block_state(&corner, Block::SEAGRASS.default_state.id, SET);
    assert!(has_treasure());
    world.set_block_state(&corner, Block::WATER.default_state.id, SET);
    let bobber = hook
        .cast_any()
        .downcast_ref::<FishingBobberEntity>()
        .ok_or("wrong hook")?;
    land(bobber, &server);
    world.set_block_state(&corner, Block::STONE.default_state.id, SET);
    await_bite(bobber, &server);
    world.set_block_state(&corner, Block::WATER.default_state.id, SET);
    assert!(
        !has_treasure(),
        "opening the pool at reel time cannot undo an obstruction"
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fishing_veto_and_identical_rod_swaps_leave_no_orphan_or_reward() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, _) = mixed_content_session(&dir, "all").await;
    pool(&world);
    let events = Events::register(&server);
    for player in &players {
        player.inventory.set_held_item(rod());
        events.deny_cast.store(true, Relaxed);
        use_rod(&server, player, 1);
        assert_eq!(player.fishing_bobber.load(Relaxed), -1);
        assert_eq!(uses(player), 0);
        events.deny_cast.store(false, Relaxed);
        events.deny_spawn.store(true, Relaxed);
        use_rod(&server, player, 1);
        assert_eq!(player.fishing_bobber.load(Relaxed), -1);
        assert_eq!(uses(player), 0);
        events.deny_spawn.store(false, Relaxed);
        use_rod(&server, player, 1);
        let actor = hook(&world, player).ok_or("missing hook")?;
        let bobber = actor
            .cast_any()
            .downcast_ref::<FishingBobberEntity>()
            .ok_or("wrong hook")?;
        land(bobber, &server);
        await_bite(bobber, &server);
        events.deny_catch.store(true, Relaxed);
        use_rod(&server, player, 1);
        assert_eq!(rewards(&world), (vec![], 0));
        assert_eq!(player.inventory.held_item().get_damage(), 0);
        events.deny_catch.store(false, Relaxed);
        events.replace.store(true, Relaxed);
        use_rod(&server, player, 1);
        assert_eq!(rewards(&world), (vec![], 0));
        assert_eq!(player.inventory.held_item().get_damage(), 0);
        events.replace.store(false, Relaxed);
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::STICK));
        bobber.tick(bobber, &server);
        assert!(bobber.entity.is_removed());
        assert_eq!(player.fishing_bobber.load(Relaxed), -1);
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trading_rod_does_not_create_a_disabled_bobber_or_award_a_use() -> Result {
    for modules in ["none", "villager_trading"] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, players, _) = mixed_content_session(&dir, modules).await;
        let events = Events::register(&server);
        assert!(!server.content.entity(&EntityType::FISHING_BOBBER));
        assert_eq!(
            server.content.item(&Item::FISHING_ROD),
            modules == "villager_trading"
        );
        for player in &players {
            player.inventory.set_held_item(rod());
            use_rod(&server, player, 1);
            assert_eq!(player.fishing_bobber.load(Relaxed), -1);
            assert_eq!(uses(player), 0);
        }
        assert!(
            events
                .log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offhand_cast_flies_into_the_pool_without_sinking_and_awards_natural_xp() -> Result {
    use sculith_util::Hand;
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [peer, player], _) = mixed_content_session(&dir, "all").await;
    peer.get_entity().set_pos(Vector3::new(2.5, 100.0, 2.5));
    for x in 0..=11 {
        for z in 7..=13 {
            world.set_block_state(&BlockPos::new(x, 96, z), Block::STONE.default_state.id, SET);
            for y in 97..=99 {
                world.set_block_state(&BlockPos::new(x, y, z), Block::WATER.default_state.id, SET);
            }
        }
    }
    player.get_entity().set_rotation(90.0, 0.0);
    player
        .inventory
        .set_held_item(ItemStack::new(1, &Item::STICK));
    player.inventory.set_stack_in_hand(Hand::Left, rod());
    let client = player.client.java().ok_or("missing Java client")?;
    let interact = |seq| {
        client.handle_use_item(
            &player,
            &SUseItem {
                hand: VarInt(1),
                sequence: VarInt(seq),
                yaw: 90.0,
                pitch: 0.0,
            },
            &server,
        );
    };
    interact(1);
    let actor = hook(&world, &player).ok_or("missing hook")?;
    let bobber = actor
        .cast_any()
        .downcast_ref::<FishingBobberEntity>()
        .ok_or("wrong hook")?;
    for _ in 0..60 {
        bobber.tick(bobber, &server);
    }
    let pos = bobber.entity.pos.load();
    assert!(
        (0.0..9.0).contains(&pos.x) && (99.0..100.0).contains(&pos.y),
        "{pos:?}"
    );
    assert!(bobber.entity.is_in_water());
    assert!(!bobber.in_ground.load(Relaxed));
    if bobber.bite_countdown.load(Relaxed) == 0 {
        bobber.wait_countdown.store(1, Relaxed);
        await_bite(bobber, &server);
    }
    interact(2);
    let (items, xp) = rewards(&world);
    assert_eq!(items.len(), 1);
    assert!((1..=6).contains(&xp));
    assert_eq!(
        player.inventory.get_stack_in_hand(Hand::Left).get_damage(),
        1
    );
    assert_eq!(player.inventory.held_item().item, &Item::STICK);
    assert!(bobber.entity.is_removed());
    world.level.shutdown().await;
    Ok(())
}

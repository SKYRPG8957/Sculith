use super::FireworkRocketItem;
use crate::{
    block::registry::BlockActionResult,
    entity::{EntityBase, player::Player},
    item::ItemBehaviour,
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            entity::{entity_spawn::EntitySpawnEvent, firework_explode::FireworkExplodeEvent},
            player::player_elytra_boost::PlayerElytraBoostEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{
    Block, BlockDirection, data_component_impl::EquipmentSlot, entity::EntityType, item::Item,
    item_stack::ItemStack, statistic::StatisticCategory,
};
use sculith_protocol::{
    ConnectionState,
    bedrock::{
        network_item::NetworkItemDescriptor,
        server::inventory_transaction::{
            HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::server::play::{SUseItem, SUseItemOn},
};
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const STONE: BlockPos = BlockPos::new(10, 99, 10);

#[derive(Default)]
struct LaunchHooks {
    deny_spawn: AtomicBool,
    deny_boost: AtomicBool,
    replace_stack: AtomicBool,
    boosts: AtomicUsize,
    spawns: AtomicUsize,
    expires: AtomicUsize,
    rocket_id: AtomicI32,
}

impl LaunchHooks {
    fn register(self: &Arc<Self>, server: &Server) {
        let handlers = &server.plugin_manager;
        handlers.register::<EntitySpawnEvent, _>(self.clone(), EventPriority::Normal, true);
        handlers.register::<PlayerElytraBoostEvent, _>(self.clone(), EventPriority::Normal, true);
        handlers.register::<FireworkExplodeEvent, _>(self.clone(), EventPriority::Normal, true);
    }
}

impl EventHandler<EntitySpawnEvent> for LaunchHooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::FIREWORK_ROCKET.id.to_string() {
                self.spawns.fetch_add(1, Relaxed);
                if self.replace_stack.load(Relaxed) {
                    for player in event.world.players.load().iter() {
                        player
                            .inventory
                            .set_held_item(ItemStack::new(2, &Item::FIREWORK_ROCKET));
                    }
                }
                event.cancelled = self.deny_spawn.load(Relaxed);
            }
        })
    }
}

impl EventHandler<PlayerElytraBoostEvent> for LaunchHooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerElytraBoostEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.boosts.fetch_add(1, Relaxed);
            self.rocket_id.store(event.firework_id, Relaxed);
            event.cancelled = self.deny_boost.load(Relaxed);
        })
    }
}

impl EventHandler<FireworkExplodeEvent> for LaunchHooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut FireworkExplodeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.expires.fetch_add(1, Relaxed);
            event.cancelled = true;
        })
    }
}

fn glide(player: &Arc<Player>, server: &Arc<Server>) -> Result {
    let chest = player
        .inventory
        .equipment_slot_index(&EquipmentSlot::CHEST)
        .ok_or("no chest slot")?;
    player
        .inventory
        .set_slot(chest, ItemStack::new(1, &Item::ELYTRA));
    player.get_entity().on_ground.store(false, Relaxed);
    if player.client.bedrock().is_some() {
        player.apply_bedrock_glide_input(server, true);
    } else {
        assert!(player.try_to_start_fall_flying(server));
    }
    assert!(player.get_entity().is_fall_flying());
    Ok(())
}

fn use_rocket(server: &Arc<Server>, player: &Arc<Player>, hand: Hand, block: bool) {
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
                    action_type: VarInt(i32::from(!block)),
                    trigger_type: 1,
                    block_position: STONE,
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
        let hand = VarInt(i32::from(hand == Hand::Left));
        if block {
            let packet = SUseItemOn {
                hand,
                position: STONE,
                face: VarInt(1),
                cursor_pos: point,
                inside_block: false,
                is_against_world_border: false,
                sequence: VarInt(1),
            };
            assert!(client.handle_use_item_on(player, &packet, server).is_ok());
        } else {
            client.handle_use_item(
                player,
                &SUseItem {
                    hand,
                    sequence: VarInt(1),
                    yaw: 0.0,
                    pitch: 0.0,
                },
                server,
            );
        }
    }
}

fn uses(player: &Player) -> i32 {
    player.get_stat(StatisticCategory::Used, i32::from(Item::FIREWORK_ROCKET.id))
}

fn rockets(world: &World) -> usize {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| {
            let entity = actor.get_entity();
            entity.entity_type == &EntityType::FIREWORK_ROCKET && !entity.is_removed()
        })
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn veto_and_identical_stack_switch_do_not_consume_a_rocket_or_drop_a_lead() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, _) = mixed_content_session(&dir, "all").await;
    let hooks = Arc::new(LaunchHooks::default());
    hooks.register(&server);
    world.set_block_state(
        &STONE,
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    for player in &players {
        let animal = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(8.5, 100.0, 9.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        assert!(world.spawn_entity(animal.clone()));
        let holder: Arc<dyn EntityBase> = player.clone();
        animal.get_entity().attach_leash(&holder);
        for block in [true, false] {
            if !block {
                glide(player, &server)?;
            }
            for replace in [false, true] {
                let held = ItemStack::new(2, &Item::FIREWORK_ROCKET);
                player.inventory.set_held_item(held.clone());
                hooks.deny_spawn.store(!replace, Relaxed);
                hooks.replace_stack.store(replace, Relaxed);
                let spawns = hooks.spawns.load(Relaxed);
                use_rocket(&server, player, Hand::Right, block);
                let current = player.inventory.held_item();
                assert_eq!(hooks.spawns.load(Relaxed), spawns + 1);
                assert_eq!(current.uid != held.uid, replace);
                assert!(current.are_equal(&held));
                assert_eq!(uses(player), 0);
                assert_eq!(rockets(&world), 0);
                assert!(animal.get_entity().is_leashed());
            }
        }
        hooks.replace_stack.store(false, Relaxed);
        hooks.deny_boost.store(true, Relaxed);
        let boosts = hooks.boosts.load(Relaxed);
        use_rocket(&server, player, Hand::Right, false);
        assert_eq!(hooks.boosts.load(Relaxed), boosts + 1);
        assert_eq!(rockets(&world), 0);
        assert_eq!(uses(player), 0);
        assert_eq!(player.inventory.held_item().item_count, 2);
        assert!(animal.get_entity().is_leashed());
        hooks.deny_boost.store(false, Relaxed);
        use_rocket(&server, player, Hand::Right, false);
        assert!(!animal.get_entity().is_leashed());
        assert_eq!(uses(player), 1);
        assert_eq!(player.inventory.held_item().item_count, 1);
        let rocket = world
            .get_entity_by_id(hooks.rocket_id.load(Relaxed))
            .ok_or("no accepted rocket")?;
        rocket.get_entity().remove();
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_rockets_charge_once_follow_the_glider_and_expire_even_when_explosion_is_cancelled()
-> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    let hooks = Arc::new(LaunchHooks::default());
    hooks.register(&server);
    world.set_block_state(
        &STONE,
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    for actor in [&bedrock, &java] {
        actor
            .inventory
            .set_held_item(ItemStack::new(3, &Item::FIREWORK_ROCKET));
        use_rocket(&server, actor, Hand::Right, false);
        assert_eq!(uses(actor), 0);
        use_rocket(&server, actor, Hand::Right, true);
        assert_eq!(uses(actor), 1);
        assert_eq!(actor.inventory.held_item().item_count, 2);
        glide(actor, &server)?;
    }
    assert_eq!(rockets(&world), 2);
    assert_eq!(hooks.boosts.load(Relaxed), 0);
    for (protocol, version, hand) in [
        (2225, JavaMinecraftVersion::V_26_3, Hand::Left),
        (2259, JavaMinecraftVersion::V_26_4, Hand::Right),
    ] {
        client.protocol_version.store(protocol, Relaxed);
        connection.version.store(version);
        for actor in [&bedrock, &java] {
            let creative = hand == Hand::Right;
            if creative {
                actor.gamemode.store(GameMode::Creative);
            }
            let stack = ItemStack::new(2, &Item::FIREWORK_ROCKET);
            actor.inventory.set_stack_in_hand(hand, stack.clone());
            let before = uses(actor);
            let boosts = hooks.boosts.load(Relaxed);
            let expires = hooks.expires.load(Relaxed);
            use_rocket(
                &server,
                actor,
                hand,
                actor.client.bedrock().is_some() && creative,
            );
            assert_eq!(uses(actor), before + 1);
            let after = actor.inventory.get_stack_in_hand(hand);
            assert_eq!(after.uid, stack.uid);
            assert_eq!(after.item_count, if creative { 2 } else { 1 });
            assert_eq!(hooks.boosts.load(Relaxed), boosts + 1);
            let id = hooks.rocket_id.load(Relaxed);
            let rocket = world
                .get_entity_by_id(id)
                .ok_or("missing attached firework")?;
            let base = rocket.get_entity();
            let shooter = actor.get_entity();
            assert_eq!(base.entity_type, &EntityType::FIREWORK_ROCKET);
            for _ in 0..3 {
                rocket.tick(rocket.as_ref(), &server);
                assert!(!base.is_removed());
                assert_eq!(base.pos.load(), shooter.pos.load());
                assert!(shooter.velocity.load().length_squared() > 0.0);
            }
            for _ in 0..64 {
                if base.is_removed() {
                    break;
                }
                rocket.tick(rocket.as_ref(), &server);
            }
            assert!(base.is_removed());
            assert_eq!(hooks.expires.load(Relaxed), expires + 1);
            assert_eq!(hooks.boosts.load(Relaxed), boosts + 1);
            assert_eq!(uses(actor), before + 1);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_rocket_content_cannot_consume_a_stack_or_start_a_boost() -> Result {
    let dir = tempfile::tempdir()?;
    let (server, world, [player, _], _) = mixed_content_session(&dir, "none").await;
    assert!(!world.allows_entity(&EntityType::FIREWORK_ROCKET));
    let hooks = Arc::new(LaunchHooks::default());
    hooks.register(&server);
    world.set_block_state(
        &STONE,
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let mut held = ItemStack::new(2, &Item::FIREWORK_ROCKET);
    player.inventory.set_held_item(held.clone());
    let result = FireworkRocketItem.use_on_block(
        &mut held,
        &player,
        STONE,
        BlockDirection::Up,
        Vector3::new(0.5, 1.0, 0.5),
        &Block::STONE,
        &server,
    );
    assert!(matches!(result, BlockActionResult::Fail));
    assert_eq!(held.item_count, 2);
    glide(&player, &server)?;
    FireworkRocketItem.normal_use(&Item::FIREWORK_ROCKET, &player);
    assert_eq!(player.inventory.held_item().item_count, 2);
    assert_eq!(uses(&player), 0);
    assert_eq!(rockets(&world), 0);
    assert_eq!(hooks.boosts.load(Relaxed), 0);
    assert_eq!(hooks.spawns.load(Relaxed), 0);
    Ok(())
}

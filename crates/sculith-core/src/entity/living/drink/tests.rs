use crate::{
    entity::player::Player,
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::entity_potion_effect::EntityPotionEffectEvent,
        player::{
            item_held::PlayerItemHeldEvent, player_interact_event::PlayerInteractEvent,
            player_statistic_increment::PlayerStatisticIncrementEvent,
        },
    },
    server::Server,
};
use sculith_data::{
    data_component_impl::PotionContentsImpl, effect::StatusEffect, item::Item,
    item_stack::ItemStack, potion::Potion,
};
use sculith_protocol::{
    bedrock::{
        network_item::NetworkItemDescriptor,
        server::inventory_transaction::{
            HandSlot, ReleaseItemTransactionData, SInventoryTransaction, TransactionData,
            UseItemTransactionData,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::server::play::{SPlayerAction, SSetHeldItem, SUseItem, Status},
};
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
    version::{BedrockMinecraftVersion, JavaMinecraftVersion},
};
use std::sync::{Arc, atomic::Ordering::Relaxed};

type Check = Result<(), Box<dyn std::error::Error>>;

fn potion() -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::POTION);
    stack.set_data_component(PotionContentsImpl {
        potion_id: Some(i32::from(Potion::LONG_POISON.id)),
        custom_color: None,
        custom_effects: vec![],
        custom_name: None,
    });
    stack
}

fn use_item(server: &Arc<Server>, player: &Arc<Player>, hand: Hand, release: bool) -> Check {
    if let Some(client) = player.client.bedrock() {
        let item_in_hand = NetworkItemDescriptor::for_protocol(
            &player.inventory.get_stack_in_hand(hand),
            client.protocol_version.load(Relaxed) == 2225,
        );
        let hot_bar_slot = VarInt(i32::from(player.inventory.get_selected_slot()));
        let hand = match hand {
            Hand::Right => HandSlot::Mainhand,
            Hand::Left => HandSlot::Offhand,
        };
        let position = player.position().to_f32_lossy();
        let transaction_data = if release {
            TransactionData::ReleaseItem(ReleaseItemTransactionData {
                action_type: VarInt(0),
                hot_bar_slot,
                item_in_hand,
                head_position: position,
                hand,
            })
        } else {
            TransactionData::UseItem(UseItemTransactionData {
                action_type: VarInt(1),
                trigger_type: 1,
                block_position: BlockPos::ZERO,
                block_face: 0,
                hot_bar_slot,
                hand,
                item_in_hand,
                player_position: position,
                click_position: Vector3::new(0.0, 0.0, 0.0),
                block_runtime_id: VarUInt(0),
                client_prediction: 1,
                client_cooldown_state: 0,
            })
        };
        client.handle_inventory_action(
            player,
            SInventoryTransaction {
                legacy_request_id: VarInt(0),
                legacy_set_item_slots: vec![],
                has_value: false,
                actions: vec![],
                transaction_type: VarUInt(if release { 4 } else { 2 }),
                transaction_data,
            },
        );
    } else {
        let client = player.client.java().ok_or("missing Java client")?;
        if release {
            client.handle_player_action(
                player,
                &SPlayerAction {
                    status: VarInt(Status::ReleaseItemInUse as i32),
                    position: BlockPos::ZERO,
                    face: 0,
                    sequence: VarInt(0),
                },
                server,
            );
        } else {
            client.handle_use_item(
                player,
                &SUseItem {
                    hand: VarInt(i32::from(hand == Hand::Left)),
                    sequence: VarInt(1),
                    yaw: 0.0,
                    pitch: 0.0,
                },
                server,
            );
        }
    }
    Ok(())
}

fn select(server: &Arc<Server>, player: &Arc<Player>, slot: u8) -> Check {
    if let Some(client) = player.client.bedrock() {
        client.select_hotbar_slot(server, player, slot, 0);
    } else {
        let client = player.client.java().ok_or("missing Java client")?;
        client.handle_set_held_item(
            server,
            player,
            &SSetHeldItem {
                slot: i16::from(slot),
            },
        );
    }
    Ok(())
}

fn tick(server: &Server, player: &Player, ticks: i32) {
    for _ in 0..ticks {
        player.living_entity.tick_active_item(player, server, None);
    }
}

fn before_last_tick(server: &Arc<Server>, player: &Arc<Player>, hand: Hand) -> Check {
    let duration = player.inventory.get_stack_in_hand(hand).get_max_use_time();
    assert!(duration > 1);
    use_item(server, player, hand, false)?;
    assert_eq!(player.living_entity.drinking_hand(), Some(hand));
    tick(server, player, duration - 1);
    assert_eq!(player.living_entity.item_use_time.load(Relaxed), 1);
    Ok(())
}

fn interrupted(server: &Arc<Server>, player: &Arc<Player>) -> Check {
    let inventory = &player.inventory;
    let original = potion();
    let protected = ItemStack::new(7, &Item::DIAMOND);
    inventory.set_selected_slot(0);
    inventory.set_slot(0, original.clone());
    inventory.set_slot(1, protected.clone());

    // Selecting away and back before the next world tick still cancels.
    before_last_tick(server, player, Hand::Right)?;
    select(server, player, 1)?;
    assert_eq!(inventory.get_selected_slot(), 1);
    assert_eq!(player.living_entity.drinking_hand(), None);
    select(server, player, 0)?;
    tick(server, player, 1);
    assert!(inventory.get_slot(1).are_equal(&protected));
    assert_eq!(inventory.held_item().uid, original.uid);

    before_last_tick(server, player, Hand::Right)?;
    use_item(server, player, Hand::Right, true)?;
    tick(server, player, 1);
    assert_eq!(inventory.held_item().uid, original.uid);

    before_last_tick(server, player, Hand::Right)?;
    let replacement = potion();
    assert!(original.are_equal(&replacement));
    assert_ne!(original.uid, replacement.uid);
    inventory.set_held_item(replacement.clone());
    tick(server, player, 1);
    assert_eq!(inventory.held_item().uid, replacement.uid);

    inventory.set_stack_in_hand(Hand::Left, original.clone());
    before_last_tick(server, player, Hand::Left)?;
    player.swap_item();
    player.swap_item();
    tick(server, player, 1);
    assert_eq!(inventory.off_hand_item().uid, original.uid);
    assert_eq!(inventory.held_item().uid, replacement.uid);
    assert!(!player.has_effect(&StatusEffect::POISON));

    before_last_tick(server, player, Hand::Right)?;
    let mut recolored = inventory.held_item();
    recolored
        .get_data_component_mut::<PotionContentsImpl>()
        .ok_or("missing contents")?
        .custom_color = Some(0x12_34_56);
    inventory.set_held_item(recolored.clone());
    tick(server, player, 1);
    assert!(inventory.held_item().are_equal(&recolored));
    assert!(!player.has_effect(&StatusEffect::POISON));

    before_last_tick(server, player, Hand::Right)?;
    player.gamemode.store(GameMode::Creative);
    tick(server, player, 1);
    assert_eq!(inventory.held_item().uid, recolored.uid);
    assert!(!player.has_effect(&StatusEffect::POISON));
    player.gamemode.store(GameMode::Survival);

    // Emulate a replacement between the final tick's validation and commit.
    let honey = ItemStack::new(2, &Item::HONEY_BOTTLE);
    inventory.set_held_item(honey.clone());
    player.hunger_manager.set_level(10);
    before_last_tick(server, player, Hand::Right)?;
    let mut changed = honey;
    changed.set_count(3);
    inventory.set_held_item(changed.clone());
    player
        .living_entity
        .finish_active_hand(player.as_ref(), None);
    assert!(inventory.held_item().are_equal(&changed));
    assert!(!inventory.contains_item(&Item::GLASS_BOTTLE));
    assert_eq!(player.hunger_manager.level.load(), 10);
    Ok(())
}

fn completed(server: &Arc<Server>, player: &Arc<Player>) -> Check {
    let inventory = &player.inventory;
    let main = potion();
    let next = potion();
    let off = potion();
    inventory.set_selected_slot(0);
    inventory.set_slot(0, main.clone());
    inventory.set_slot(1, next.clone());
    inventory.set_stack_in_hand(Hand::Left, off.clone());

    if player.client.bedrock().is_some() {
        // A matching stack in a different hand must start from zero.
        before_last_tick(server, player, Hand::Right)?;
    }
    before_last_tick(server, player, Hand::Left)?;
    if player.client.bedrock().is_some() {
        use_item(server, player, Hand::Left, false)?;
        assert_eq!(player.living_entity.item_use_time.load(Relaxed), 1);
    }
    select(server, player, 1)?;
    tick(server, player, 1);
    assert_eq!(inventory.get_slot(0).uid, main.uid);
    assert_eq!(inventory.get_slot(1).uid, next.uid);
    assert_eq!(inventory.off_hand_item().item.id, Item::GLASS_BOTTLE.id);
    let effect = player
        .get_effect(&StatusEffect::POISON)
        .ok_or("missing poison")?;
    assert_eq!(effect.duration, 1800);
    assert_eq!(player.living_entity.drinking_hand(), None);

    inventory.set_stack_in_hand(Hand::Left, ItemStack::EMPTY.clone());
    inventory.set_held_item(ItemStack::new(2, &Item::HONEY_BOTTLE));
    player.hunger_manager.set_level(10);
    before_last_tick(server, player, Hand::Right)?;
    tick(server, player, 1);
    assert_eq!(inventory.held_item().item.id, Item::HONEY_BOTTLE.id);
    assert_eq!(inventory.held_item().item_count, 1);
    assert!(inventory.contains_item(&Item::GLASS_BOTTLE));
    assert_eq!(player.hunger_manager.level.load(), 16);
    assert!(!player.has_effect(&StatusEffect::POISON));

    inventory.set_held_item(off.clone());
    player.gamemode.store(GameMode::Creative);
    before_last_tick(server, player, Hand::Right)?;
    tick(server, player, 1);
    assert_eq!(inventory.held_item().uid, off.uid);
    assert!(player.remove_effect(&StatusEffect::POISON));
    player.gamemode.store(GameMode::Survival);
    Ok(())
}

struct Hooks;

impl EventHandler<PlayerItemHeldEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerItemHeldEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = true;
        })
    }
}

impl EventHandler<EntityPotionEffectEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut EntityPotionEffectEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(player) = server.worlds.load()[0].get_player_by_id(event.entity_id)
                && player.inventory.held_item().item.id == Item::GLASS_BOTTLE.id
            {
                player
                    .inventory
                    .set_held_item(ItemStack::new(7, &Item::DIAMOND));
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<PlayerStatisticIncrementEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerStatisticIncrementEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let inventory = &event.player.inventory;
            let original = inventory.held_item();
            inventory.set_held_item(ItemStack::EMPTY.clone());
            inventory.set_slot(2, original);
            inventory.set_selected_slot(2);
            event.cancelled = true;
        })
    }
}

impl EventHandler<PlayerInteractEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerInteractEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = true;
        })
    }
}

fn check_hooks(server: &Arc<Server>, players: [&Arc<Player>; 2]) -> Check {
    let hooks = Arc::new(Hooks);
    let manager = &server.plugin_manager;
    manager.register::<PlayerItemHeldEvent, _>(hooks.clone(), EventPriority::Normal, true);
    manager.register::<EntityPotionEffectEvent, _>(hooks.clone(), EventPriority::Normal, true);
    for player in players {
        player.inventory.set_selected_slot(0);
        player.inventory.set_held_item(potion());
        before_last_tick(server, player, Hand::Right)?;
        select(server, player, 1)?;
        assert_eq!(player.inventory.get_selected_slot(), 0);
        tick(server, player, 1);
        // The effect handler saw the empty bottle, cancelled the effect and
        // replaced it. Finishing must not touch the handler's replacement.
        let stack = player.inventory.held_item();
        assert_eq!((stack.item.id, stack.item_count), (Item::DIAMOND.id, 7));
        assert!(!player.has_effect(&StatusEffect::POISON));
    }

    manager.register::<PlayerStatisticIncrementEvent, _>(
        hooks.clone(),
        EventPriority::Normal,
        true,
    );
    for player in players {
        let stack = potion();
        player.inventory.set_held_item(stack.clone());
        use_item(server, player, Hand::Right, false)?;
        assert_eq!(player.inventory.get_selected_slot(), 2);
        assert_eq!(player.inventory.held_item().uid, stack.uid);
        assert_eq!(player.living_entity.drinking_hand(), None);
    }

    manager.register::<PlayerInteractEvent, _>(hooks, EventPriority::Normal, true);
    for player in players {
        let stack = potion();
        player.inventory.set_selected_slot(0);
        player.inventory.set_held_item(stack.clone());
        use_item(server, player, Hand::Right, false)?;
        assert_eq!(player.inventory.get_selected_slot(), 0);
        assert_eq!(player.inventory.held_item().uid, stack.uid);
        assert_eq!(player.living_entity.drinking_hand(), None);
    }
    Ok(())
}

async fn with_players(run: fn(&Arc<Server>, [&Arc<Player>; 2]) -> Check) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.version.store(JavaMinecraftVersion::V_26_4_1);
    client.protocol_version.store(2259, Relaxed);
    client
        .version
        .store(BedrockMinecraftVersion::from_protocol(2259));
    let result = run(&server, [&java, &bedrock]);
    world.players.store(Arc::default());
    connection.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_and_bedrock_drinks_require_the_original_hand_and_stack() -> Check {
    with_players(|server, players| {
        for player in players {
            interrupted(server, player)?;
            completed(server, player)?;
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_and_bedrock_drinks_respect_callbacks_before_and_after_commit() -> Check {
    with_players(check_hooks).await
}

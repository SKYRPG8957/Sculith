mod mud;

use super::{LingeringPotionEntity, SplashPotionEntity};
use crate::{
    entity::{EntityBase, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
};
use sculith_data::{
    data_component_impl::{MaxStackSizeImpl, PotionContentsImpl, UseCooldownImpl},
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Potion,
    statistic::StatisticCategory,
};
use sculith_protocol::{
    ConnectionState, RawPacket,
    bedrock::{
        network_item::NetworkItemDescriptor, server::inventory_transaction::SInventoryTransaction,
    },
    codec::var_int::VarInt,
    java::server::play::SUseItem,
    packet::{MultiVersionJavaPacket, Packet},
    serial::PacketWrite,
};
use sculith_util::{
    GameMode, Hand,
    atomic_cell::AtomicCell,
    math::{position::BlockPos, vector3::Vector3},
    version::{BedrockMinecraftVersion, JavaMinecraftVersion as Java},
};
use std::sync::{
    Arc,
    atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const GROUP: &str = "sculith:throw_potion";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Allow,
    Cancel,
    Select,
    Replace(Hand),
    Mode,
}

#[derive(Default)]
struct Throws {
    next: AtomicCell<Option<(i32, Change)>>,
    count: AtomicUsize,
    last: AtomicI32,
}

impl EventHandler<EntitySpawnEvent> for Throws {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::SPLASH_POTION.id.to_string()
                && event.entity_type != EntityType::LINGERING_POTION.id.to_string()
            {
                return;
            }
            self.count.fetch_add(1, Relaxed);
            self.last.store(event.entity_id, Relaxed);
            let Some((id, change)) = self.next.take() else {
                return;
            };
            let Some(player) = event.world.get_player_by_id(id) else {
                return;
            };
            match change {
                Change::Allow => {}
                Change::Cancel => event.cancelled = true,
                Change::Select => player.inventory.set_selected_slot(1),
                Change::Replace(hand) => {
                    let original = player.inventory.get_stack_in_hand(hand);
                    player
                        .inventory
                        .set_stack_in_hand(hand, original.copy_with_count(original.item_count));
                }
                Change::Mode => player.gamemode.store(GameMode::Creative),
            }
        })
    }
}

fn stack(item: &'static Item, count: u8) -> ItemStack {
    let mut stack = ItemStack::new(count, item);
    stack.set_data_component(PotionContentsImpl {
        potion_id: Some(i32::from(Potion::LONG_POISON.id)),
        custom_color: Some(0x12_34_56),
        custom_effects: vec![],
        custom_name: None,
    });
    if count > 1 {
        stack.set_data_component(MaxStackSizeImpl { size: 16 });
    }
    stack.set_data_component(UseCooldownImpl::new(5.0, Some(GROUP.into())));
    stack
}

fn click_air(server: &Arc<Server>, player: &Arc<Player>, hand: Hand) -> Result<()> {
    let off_hand = u8::from(hand == Hand::Left);
    if let Some(client) = player.client.bedrock() {
        // InventoryTransaction with no legacy actions, followed by a click in air.
        let mut payload = vec![0, 0, 2, 0];
        VarInt(1).write(&mut payload)?;
        payload.push(1);
        BlockPos::ZERO.write(&mut payload)?;
        payload.push(0);
        VarInt(i32::from(player.inventory.get_selected_slot())).write(&mut payload)?;
        payload.push(off_hand);
        NetworkItemDescriptor::for_protocol(
            &player.inventory.get_stack_in_hand(hand),
            client.protocol_version.load(Relaxed) == 2225,
        )
        .write(&mut payload)?;
        player.bedrock_pos().to_f32_lossy().write(&mut payload)?;
        Vector3::new(0.0f32, 0.0, 0.0).write(&mut payload)?;
        payload.extend([0, 1, 0]);
        let packet = RawPacket {
            id: SInventoryTransaction::PACKET_ID,
            payload: payload.into(),
        };
        client.handle_play_packet(player, server, &packet)?;
    } else {
        let client = player.client.java().ok_or("missing Java client")?;
        let mut payload = vec![off_hand, 1];
        payload.extend(90.0f32.to_be_bytes());
        payload.extend(0.0f32.to_be_bytes());
        let packet = RawPacket {
            id: SUseItem::to_id(client.version.load()),
            payload: payload.into(),
        };
        client
            .handle_play_packet(player, server, &packet)
            .map_err(|_| "Java potion use failed")?;
    }
    Ok(())
}

fn attempt(
    server: &Arc<Server>,
    player: &Arc<Player>,
    hand: Hand,
    hook: &Throws,
    change: Change,
) -> Result<i32> {
    let before = hook.count.load(Relaxed);
    hook.next
        .store(Some((player.get_entity().entity_id, change)));
    click_air(server, player, hand)?;
    assert_eq!(hook.count.load(Relaxed), before + 1);
    Ok(hook.last.load(Relaxed))
}

fn rejected(
    server: &Arc<Server>,
    player: &Arc<Player>,
    item: &'static Item,
    hook: &Throws,
) -> Result<()> {
    let inventory = &player.inventory;
    let before = player.get_stat(StatisticCategory::Used, i32::from(item.id));
    let protected = ItemStack::new(7, &Item::DIAMOND);
    inventory.set_slot(1, protected.clone());
    for (hand, change) in [
        (Hand::Right, Change::Cancel),
        (Hand::Left, Change::Cancel),
        (Hand::Right, Change::Select),
        (Hand::Right, Change::Replace(Hand::Right)),
        (Hand::Left, Change::Replace(Hand::Left)),
        (Hand::Left, Change::Mode),
    ] {
        player.gamemode.store(GameMode::Survival);
        inventory.set_selected_slot(0);
        let original = stack(item, 2);
        inventory.set_stack_in_hand(hand, original.clone());
        let id = attempt(server, player, hand, hook, change)?;
        assert!(player.world().get_entity_by_id(id).is_none());
        assert_eq!(
            player.get_stat(StatisticCategory::Used, i32::from(item.id)),
            before
        );
        assert!(!player.is_on_cooldown(GROUP));
        assert!(inventory.get_slot(1).are_equal(&protected));
        assert_eq!(
            inventory.get_selected_slot(),
            u8::from(change == Change::Select)
        );
        inventory.set_selected_slot(0);
        let current = inventory.get_stack_in_hand(hand);
        assert!(current.are_equal(&original));
        assert_eq!(current.uid != original.uid, change == Change::Replace(hand));
    }
    player.gamemode.store(GameMode::Survival);
    Ok(())
}

fn verify_projectile(player: &Player, id: i32, source: &ItemStack) -> Result<()> {
    let actor = player
        .world()
        .get_entity_by_id(id)
        .ok_or("missing potion")?;
    assert!(
        actor
            .get_projectile_owner()
            .is_some_and(|owner| owner.matches(player.get_entity()))
    );
    let velocity = actor.get_entity().velocity.load();
    if player.client.java().is_some() {
        // Java supplied a 90-degree yaw on this action.
        assert!(velocity.x < -0.4);
    } else {
        assert!(velocity.z > 0.4);
    }
    let payload = if source.item.id == Item::SPLASH_POTION.id {
        &actor
            .cast_any()
            .downcast_ref::<SplashPotionEntity>()
            .ok_or("wrong splash")?
            .item_stack
    } else {
        &actor
            .cast_any()
            .downcast_ref::<LingeringPotionEntity>()
            .ok_or("wrong lingering")?
            .item_stack
    };
    let thrown = payload.try_read().map_err(|_| "busy potion")?.clone();
    assert!(thrown.are_items_and_components_equal(source));
    assert_eq!(thrown.item_count, 1);
    assert_ne!(thrown.uid, source.uid);
    actor.get_entity().remove();
    Ok(())
}

fn accepted(
    server: &Arc<Server>,
    player: &Arc<Player>,
    item: &'static Item,
    hook: &Throws,
    hand: Hand,
    mode: GameMode,
    count: u8,
) -> Result<()> {
    player.gamemode.store(mode);
    player.get_entity().set_rotation(0.0, 0.0);
    let inventory = &player.inventory;
    inventory.set_selected_slot(0);
    let original = stack(item, count);
    let other = original.copy_with_count(count);
    let opposite = match hand {
        Hand::Left => Hand::Right,
        Hand::Right => Hand::Left,
    };
    inventory.set_stack_in_hand(hand, original.clone());
    inventory.set_stack_in_hand(opposite, other.clone());
    let before = player.get_stat(StatisticCategory::Used, i32::from(item.id));
    let id = attempt(server, player, hand, hook, Change::Allow)?;
    verify_projectile(player, id, &original)?;
    let current = inventory.get_stack_in_hand(hand);
    let remaining = count - u8::from(mode != GameMode::Creative);
    if remaining == 0 {
        assert!(current.is_empty());
    } else {
        assert_eq!((current.uid, current.item_count), (original.uid, remaining));
        assert!(current.are_items_and_components_equal(&original));
    }
    let unchanged = inventory.get_stack_in_hand(opposite);
    assert!(unchanged.are_equal(&other));
    assert_eq!(unchanged.uid, other.uid);
    assert_eq!(
        player.get_stat(StatisticCategory::Used, i32::from(item.id)),
        before + 1
    );
    assert!(player.is_on_cooldown(GROUP));

    // The same cooldown group applies to the other hand too.
    let attempts = hook.count.load(Relaxed);
    click_air(server, player, opposite)?;
    assert_eq!(hook.count.load(Relaxed), attempts);
    assert_eq!(inventory.get_stack_in_hand(opposite).uid, other.uid);
    assert_eq!(
        player.get_stat(StatisticCategory::Used, i32::from(item.id)),
        before + 1
    );
    player.set_item_cooldown(GROUP, 0);
    Ok(())
}

type Scenario = fn(&Arc<Server>, [&Arc<Player>; 2], &Throws) -> Result<()>;

async fn session(run: Scenario) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    connection.version.store(Java::V_26_4_1);
    client.set_player(bedrock.clone());
    client.protocol_version.store(2259, Relaxed);
    client
        .version
        .store(BedrockMinecraftVersion::from_protocol(2259));
    let hook = Arc::new(Throws::default());
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        hook.clone(),
        EventPriority::Normal,
        true,
    );
    let result = run(&server, [&java, &bedrock], &hook);
    connection.clear_player();
    client.clear_player();
    world.players.store(Arc::default());
    connection.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_and_stale_potion_throws_leave_both_hands_uncharged() -> Result<()> {
    session(|server, players, hook| {
        for player in players {
            for item in [&Item::SPLASH_POTION, &Item::LINGERING_POTION] {
                rejected(server, player, item, hook)?;
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_potion_throws_preserve_payload_and_charge_exactly_one_use() -> Result<()> {
    session(|server, [java, bedrock], hook| {
        let connection = java.client.java().ok_or("missing Java client")?;
        let client = bedrock.client.bedrock().ok_or("missing Bedrock client")?;
        for (protocol, version, hand, mode, count) in [
            (2225, Java::V_26_3, Hand::Left, GameMode::Survival, 2),
            (2259, Java::V_26_4, Hand::Right, GameMode::Creative, 1),
            (2259, Java::V_26_4_1, Hand::Right, GameMode::Survival, 1),
            (2259, Java::V_26_4_1, Hand::Left, GameMode::Survival, 1),
        ] {
            connection.version.store(version);
            client.protocol_version.store(protocol, Relaxed);
            client
                .version
                .store(BedrockMinecraftVersion::from_protocol(protocol));
            for player in [java, bedrock] {
                for item in [&Item::SPLASH_POTION, &Item::LINGERING_POTION] {
                    accepted(server, player, item, hook, hand, mode, count)?;
                }
            }
        }
        Ok(())
    })
    .await
}

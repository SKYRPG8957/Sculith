use crate::{
    entity::player::Player,
    item::items::glass_bottle::water_bottle,
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        player::player_statistic_increment::PlayerStatisticIncrementEvent,
    },
    server::Server,
    world::World,
};
use sculith_data::{
    Block,
    block_properties::RespawnAnchorLikeProperties,
    item::Item,
    item_stack::ItemStack,
    statistic::{CustomStatistic, StatisticCategory},
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_protocol::{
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
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

const POS: BlockPos = BlockPos::new(10, 100, 11);
type Check = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct SwitchSlot {
    source: AtomicUsize,
    observations: Mutex<Vec<(String, u16, u8)>>,
}

impl EventHandler<PlayerStatisticIncrementEvent> for SwitchSlot {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerStatisticIncrementEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let used = event.statistic_id.starts_with("Used:");
            if !used
                && ![CustomStatistic::UseCauldron, CustomStatistic::FillCauldron]
                    .into_iter()
                    .any(|stat| event.statistic_id == format!("Custom:{}", stat as i32))
            {
                return;
            }
            let inv = &event.player.inventory;
            let source = self.source.load(Relaxed);
            let stack = inv.get_slot(source);
            if let Ok(mut seen) = self.observations.try_lock() {
                seen.push((event.statistic_id.clone(), stack.item.id, stack.item_count));
            }
            if !used {
                return;
            }
            // A plugin may change either hand, even if it suppresses the counter.
            inv.set_selected_slot(4);
            if source == PlayerInventory::OFF_HAND_SLOT {
                inv.set_slot(source, ItemStack::new(1, &Item::EMERALD));
            }
            event.cancelled = true;
        })
    }
}

fn use_block(server: &Arc<Server>, player: &Arc<Player>, hand: Hand) -> Check {
    let point = Vector3::new(0.5, 1.0, 0.5);
    if let Some(client) = player.client.bedrock() {
        let item_in_hand = NetworkItemDescriptor::for_protocol(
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
                    action_type: VarInt(0),
                    trigger_type: 1,
                    block_position: POS,
                    block_face: 1,
                    hot_bar_slot: VarInt(0),
                    hand: HandSlot::Mainhand,
                    item_in_hand,
                    player_position: player.position().to_f32_lossy(),
                    click_position: point,
                    block_runtime_id: VarUInt(0),
                    client_prediction: 1,
                    client_cooldown_state: 0,
                }),
            },
        );
    } else {
        let packet = SUseItemOn {
            hand: VarInt(i32::from(hand == Hand::Left)),
            position: POS,
            face: VarInt(1),
            cursor_pos: point,
            inside_block: false,
            is_against_world_border: false,
            sequence: VarInt(1),
        };
        let java = player.client.java().ok_or("missing Java client")?;
        assert!(java.handle_use_item_on(player, &packet, server).is_ok());
    }
    Ok(())
}

fn check_change(
    server: &Arc<Server>,
    player: &Arc<Player>,
    observer: &SwitchSlot,
    hand: Hand,
    input: ItemStack,
    expected: &ItemStack,
    custom: Option<CustomStatistic>,
) -> Check {
    let slot = match hand {
        Hand::Right => 0,
        Hand::Left => PlayerInventory::OFF_HAND_SLOT,
    };
    observer.source.store(slot, Relaxed);
    let inv = &player.inventory;
    let id = input.item.id;
    inv.set_selected_slot(0);
    inv.set_slot(0, ItemStack::EMPTY.clone());
    inv.set_slot(PlayerInventory::OFF_HAND_SLOT, ItemStack::EMPTY.clone());
    inv.set_slot(slot, input);
    let protected = ItemStack::new(7, &Item::DIAMOND);
    inv.set_slot(4, protected.clone());
    let old = player.get_stat(StatisticCategory::Used, i32::from(id));
    use_block(server, player, hand)?;
    let observed = std::mem::take(
        &mut *observer
            .observations
            .try_lock()
            .map_err(|_| "busy observations")?,
    );
    let mut events = Vec::new();
    if let Some(stat) = custom {
        events.push((
            format!("Custom:{}", stat as i32),
            expected.item.id,
            expected.item_count,
        ));
    }
    events.push((format!("Used:{id}"), expected.item.id, expected.item_count));
    assert_eq!(observed, events);
    assert_eq!(player.get_stat(StatisticCategory::Used, i32::from(id)), old);
    assert_eq!(inv.get_selected_slot(), 4);
    assert!(inv.held_item().are_equal(&protected));
    if hand == Hand::Left {
        assert_eq!(inv.off_hand_item().item.id, Item::EMERALD.id);
    } else {
        assert!(inv.get_slot(0).are_equal(expected));
    }
    Ok(())
}

fn exercise(
    server: &Arc<Server>,
    world: &Arc<World>,
    player: &Arc<Player>,
    observer: &SwitchSlot,
    hand: Hand,
) -> Check {
    player.gamemode.store(GameMode::Survival);
    world.set_block_state(
        &POS,
        Block::RESPAWN_ANCHOR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    check_change(
        server,
        player,
        observer,
        hand,
        ItemStack::new(2, &Item::GLOWSTONE),
        &ItemStack::new(1, &Item::GLOWSTONE),
        None,
    )?;
    assert_eq!(
        RespawnAnchorLikeProperties::from_state_id(world.get_block_state_id(&POS)).charges,
        1
    );
    world.set_block_state(&POS, Block::STONE.default_state.id, BlockFlags::FORCE_STATE);
    world.set_block_state(
        &POS.up(),
        Block::AIR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    check_change(
        server,
        player,
        observer,
        hand,
        ItemStack::new(2, &Item::GLASS),
        &ItemStack::new(1, &Item::GLASS),
        None,
    )?;
    assert_eq!(
        world.get_block_state_id(&POS.up()),
        Block::GLASS.default_state.id
    );
    world.set_block_state(
        &POS.up(),
        Block::AIR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    Ok(())
}

fn cauldron_transfers(
    server: &Arc<Server>,
    world: &Arc<World>,
    player: &Arc<Player>,
    observer: &SwitchSlot,
    hand: Hand,
) -> Check {
    use CustomStatistic::{FillCauldron, UseCauldron};
    let bucket = || ItemStack::new(1, &Item::BUCKET);
    let water = || ItemStack::new(1, &Item::WATER_BUCKET);
    let glass = || ItemStack::new(1, &Item::GLASS_BOTTLE);
    for mode in [GameMode::Survival, GameMode::Creative] {
        player.gamemode.store(mode);
        world.set_block_state(
            &POS,
            Block::CAULDRON.default_state.id,
            BlockFlags::FORCE_STATE,
        );
        for (input, output, stat) in [
            (water(), bucket(), FillCauldron),
            (bucket(), water(), UseCauldron),
            (water_bottle(), glass(), UseCauldron),
            (water_bottle(), glass(), UseCauldron),
            (glass(), water_bottle(), UseCauldron),
        ] {
            let expected = if mode == GameMode::Creative {
                input.clone()
            } else {
                output
            };
            let old = player.get_custom_stat(stat);
            check_change(server, player, observer, hand, input, &expected, Some(stat))?;
            assert_eq!(player.get_custom_stat(stat), old + 1);
        }
    }
    // Underwater lava returns Consume, preventing placement without a transfer.
    world.set_block_state(
        &POS,
        Block::CAULDRON.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    world.set_block_state(
        &POS.up(),
        Block::WATER.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    player.gamemode.store(GameMode::Survival);
    player.inventory.set_selected_slot(0);
    let lava = ItemStack::new(1, &Item::LAVA_BUCKET);
    player.inventory.set_slot(0, lava.clone());
    use_block(server, player, Hand::Right)?;
    assert_eq!(
        world.get_block_state_id(&POS),
        Block::CAULDRON.default_state.id
    );
    assert!(player.inventory.held_item().are_equal(&lava));
    assert!(
        observer
            .observations
            .try_lock()
            .map_err(|_| "busy observations")?
            .is_empty()
    );
    world.set_block_state(
        &POS.up(),
        Block::AIR.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_use_commits_each_hand_before_statistic_hooks() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    let observer = Arc::new(SwitchSlot::default());
    server
        .plugin_manager
        .register::<PlayerStatisticIncrementEvent, _>(
            observer.clone(),
            EventPriority::Normal,
            true,
        );
    for (protocol, version) in [
        (2225, JavaMinecraftVersion::V_26_3),
        (2259, JavaMinecraftVersion::V_26_4),
    ] {
        client.protocol_version.store(protocol, Relaxed);
        connection.version.store(version);
        exercise(&server, &world, &bedrock, &observer, Hand::Right)?;
        exercise(&server, &world, &java, &observer, Hand::Right)?;
        exercise(&server, &world, &java, &observer, Hand::Left)?;
        cauldron_transfers(&server, &world, &bedrock, &observer, Hand::Right)?;
        cauldron_transfers(&server, &world, &java, &observer, Hand::Right)?;
        cauldron_transfers(&server, &world, &java, &observer, Hand::Left)?;
    }
    world.players.store(Arc::default());
    connection.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

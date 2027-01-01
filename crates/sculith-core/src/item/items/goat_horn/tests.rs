use crate::{
    entity::{EntityBase, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, player::player_interact_event::PlayerInteractEvent,
        server::packet::PacketSentEvent,
    },
    server::Server,
};
use sculith_data::{
    Block,
    bedrock_packet::{CLIENT_START_ITEM_COOLDOWN, LEVEL_SOUND_EVENT},
    data_component_impl::InstrumentImpl,
    instrument::Instrument,
    item::Item,
    item_stack::ItemStack,
    statistic::StatisticCategory,
};
use sculith_protocol::{
    ConnectionState, MultiVersionJavaPacket,
    bedrock::{
        network_item::NetworkItemDescriptor,
        server::inventory_transaction::{
            HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt},
    java::{
        client::play::{CItemCooldown, CSoundEffect},
        server::play::SUseItem,
    },
    ser::NetworkReadExt,
};
use sculith_util::{
    Hand,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

const STONE: BlockPos = BlockPos::new(10, 99, 10);

#[derive(Default)]
struct Outputs {
    bedrock: Vec<Vec<u8>>,
    java: Vec<Vec<u8>>,
    cooldowns: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Observer {
    packets: Mutex<Outputs>,
    cancel: AtomicBool,
}

impl EventHandler<PlayerInteractEvent> for Observer {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerInteractEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.cancel.load(Relaxed) {
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<PacketSentEvent> for Observer {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut out = self.packets.lock().unwrap_or_else(PoisonError::into_inner);
            let list = if let Some(java) = event.player.client.java() {
                let version = java.version.load();
                if event.packet_id == CSoundEffect::to_id(version) {
                    &mut out.java
                } else if event.packet_id == CItemCooldown::to_id(version) {
                    &mut out.cooldowns
                } else {
                    return;
                }
            } else {
                match event.packet_id {
                    LEVEL_SOUND_EVENT => &mut out.bedrock,
                    CLIENT_START_ITEM_COOLDOWN => &mut out.cooldowns,
                    _ => return,
                }
            };
            list.push(event.payload.to_vec());
        })
    }
}

fn play(server: &Arc<Server>, player: &Arc<Player>, on_block: bool, forge: bool) {
    if let Some(client) = player.client.bedrock() {
        let mut held = NetworkItemDescriptor::for_protocol(
            &player.inventory.held_item(),
            client.protocol_version.load(Relaxed) == 2225,
        );
        if forge {
            held.aux_value.0 ^= 1;
        }
        client.handle_inventory_action(
            player,
            SInventoryTransaction {
                legacy_request_id: VarInt(0),
                legacy_set_item_slots: vec![],
                has_value: false,
                actions: vec![],
                transaction_type: VarUInt(2),
                transaction_data: TransactionData::UseItem(UseItemTransactionData {
                    action_type: VarInt(i32::from(!on_block)),
                    trigger_type: 1,
                    block_position: STONE,
                    block_face: 1,
                    hot_bar_slot: VarInt(i32::from(player.inventory.get_selected_slot())),
                    hand: HandSlot::Mainhand,
                    item_in_hand: held,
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
                hand: VarInt(1),
                sequence: VarInt(1),
                yaw: 0.,
                pitch: 0.,
            },
            server,
        );
    }
}

fn tick(server: &Server, player: &Player) {
    player.tick_counter.fetch_add(1, Relaxed);
    if let Some(client) = player.client.bedrock() {
        client.tick_item_cooldowns(server, player, None);
    }
    player.living_entity.tick(player, server);
}

impl Observer {
    fn assert_horn_packets(
        &self,
        version: JavaMinecraftVersion,
        instrument: Instrument,
        aux: usize,
        source: Vector3<f32>,
        user: &Player,
        hand: Hand,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let out = std::mem::take(&mut *self.packets.lock().unwrap_or_else(PoisonError::into_inner));
        assert_eq!(out.java.len(), 1);
        assert_eq!(out.bedrock.len(), 1);
        let sound = sculith_data::java::sound(instrument.sound() as u16, version)
            .ok_or("unmapped Java horn")?;
        assert_eq!(
            out.java[0].as_slice().get_var_int()?.0,
            i32::from(sound) + 1
        );
        // BDS 1.26.63.1: horn_callN, position, -1, player, flags, unique ID and no override.
        let mut expected = format!("\x0ahorn_call{aux}").into_bytes();
        for coord in [source.x, source.y, source.z] {
            expected.extend_from_slice(&coord.to_le_bytes());
        }
        expected.extend_from_slice(b"\x01\x10minecraft:player\0\0");
        expected.extend_from_slice(&i64::from(user.entity_id()).to_le_bytes());
        expected.push(0);
        assert_eq!(out.bedrock[0], expected);
        let category: &[u8] = if hand == Hand::Right {
            b"\x13minecraft:goat_horn\x98\x02"
        } else {
            b"\x09goat_horn\x8c\x01"
        };
        assert_eq!(out.cooldowns.len(), 1);
        assert_eq!(out.cooldowns[0].as_slice(), category);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_horn_plays_the_authoritative_variant_once_and_never_consumes_the_hand()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    for x in [9, 10, 12] {
        world.set_block_state(
            &BlockPos::new(x, 99, 10),
            Block::STONE.default_state.id,
            BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    }
    let observer = Arc::new(Observer::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<PlayerInteractEvent, _>(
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
        for (aux, instrument) in [
            Instrument::PonderGoatHorn,
            Instrument::SingGoatHorn,
            Instrument::SeekGoatHorn,
            Instrument::FeelGoatHorn,
            Instrument::AdmireGoatHorn,
            Instrument::CallGoatHorn,
            Instrument::YearnGoatHorn,
            Instrument::DreamGoatHorn,
        ]
        .into_iter()
        .enumerate()
        {
            let (user, hand) = if aux % 2 == 0 {
                (&bedrock, Hand::Right)
            } else {
                (&java, Hand::Left)
            };
            let mut stack = ItemStack::new(1, &Item::GOAT_HORN);
            stack.set_data_component(InstrumentImpl {
                instrument: Cow::Borrowed(instrument.asset_id()),
            });
            user.inventory.set_stack_in_hand(hand, stack.clone());
            let stat = || user.get_stat(StatisticCategory::Used, i32::from(Item::GOAT_HORN.id));
            let before = stat();
            let on_block = aux == 6;
            observer.cancel.store(true, Relaxed);
            play(&server, user, on_block, false);
            observer.cancel.store(false, Relaxed);
            if hand == Hand::Right {
                play(&server, user, on_block, true);
            }
            assert_eq!(user.get_item_cooldown("goat_horn"), None);
            assert_eq!(stat(), before);
            let mut source = user.eye_position().to_f32_lossy();
            source.y -= 0.1;
            play(&server, user, on_block, false);
            assert_eq!(user.get_item_cooldown("goat_horn"), Some(140));
            for _ in 0..139 {
                tick(&server, user);
            }
            assert_eq!(user.get_item_cooldown("goat_horn"), Some(1));
            play(&server, user, false, false);
            assert_eq!(stat(), before + 1);
            world.packets_seen().await;
            observer.assert_horn_packets(version, instrument, aux, source, user, hand)?;
            if aux >= 6 {
                stack = ItemStack::new(2, &Item::STONE);
                user.inventory.set_stack_in_hand(hand, stack.clone());
            }
            tick(&server, user);
            assert_eq!(user.get_item_cooldown("goat_horn"), None);
            assert_eq!(user.living_entity.item_use_time.load(Relaxed), 0);
            let held = user.inventory.get_stack_in_hand(hand);
            assert_eq!(held.uid, stack.uid);
            assert!(held.are_equal(&stack));
        }
    }
    connection.clear_player();
    client.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

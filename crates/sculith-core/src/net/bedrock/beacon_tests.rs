mod overlap;
mod payment;

use super::{BedrockClient, mixed_content_session, split_raw_packet};
use crate::{
    entity::{EntityBase, player::Player},
    plugin::{
        BoxFuture, EventHandler, api::events::EventPriority, server::packet::PacketSentEvent,
    },
    server::Server,
    world::World,
};
use bytes::Bytes;
use sculith_config::chunk::ChunkConfig;
use sculith_data::{Block, BlockState, item::Item, item_stack::ItemStack, screen::WindowType};
use sculith_protocol::{
    ConnectionState, RawPacket,
    bedrock::{
        client::{
            block_actor_data::CBlockActorData,
            inventory_slot::CInventorySlot,
            item_stack_response::{CItemStackResponse, ItemStackResponseInfo},
        },
        network_item::{ContainerName, NetworkItemDescriptor},
    },
    codec::{var_uint::VarUInt, var_ulong::VarULong},
    ser::NetworkReadExt,
    serial::{PacketRead, PacketReadSlice, PacketWrite},
};
use sculith_util::{
    math::{position::BlockPos, vector3::Vector3},
    version::{BedrockMinecraftVersion, JavaMinecraftVersion as Java},
};
use sculith_world::{cylindrical_chunk_iterator::Cylindrical, world::BlockFlags};
use std::{
    num::NonZeroU8,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::time::timeout;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(10, 100, 11);

fn place_and_open(player: &Player, click: impl Fn(BlockPos) -> Result<()>) -> Result<u8> {
    let world = player.world();
    world.set_block_state(&POS, Block::AIR.default_state.id, BlockFlags::FORCE_STATE);
    player.remove_all_effects();
    player
        .inventory
        .set_held_item(ItemStack::new(1, &Item::BEACON));
    click(POS.down())?;
    assert_eq!(
        world.get_block_state_id(&POS),
        Block::BEACON.default_state.id
    );
    assert!(player.inventory.held_item().is_empty());
    click(POS)?;
    assert_eq!(player.open_container_pos.load(), Some(POS));
    let current = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    let menu = current.try_lock().map_err(|_| "busy menu")?;
    assert_eq!(menu.window_type(), Some(WindowType::Beacon));
    player
        .inventory
        .set_held_item(ItemStack::new(2, &Item::EMERALD));
    Ok(menu.sync_id())
}

fn pulse(player: &Player) -> Result<()> {
    assert_eq!(player.open_container_pos.load(), None);
    let held = player.inventory.held_item();
    assert_eq!((held.item.id, held.item_count), (Item::EMERALD.id, 1));
    let world = player.world();
    world
        .level_time
        .try_lock()
        .map_err(|_| "busy clock")?
        .world_age = 80;
    world
        .get_block_entity(&POS)
        .ok_or("missing beacon")?
        .tick(&world);
    Ok(())
}

#[derive(Default)]
struct JavaFrames(Mutex<Vec<(i32, Bytes)>>);

impl EventHandler<PacketSentEvent> for JavaFrames {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.player.client.java().is_some() {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((event.packet_id, event.payload.clone()));
            }
        })
    }
}

fn pay_for_speed(server: &Arc<Server>, player: &Arc<Player>) -> Result<u8> {
    let client = player.client.java().ok_or("missing Java client")?;
    let send = |id, bytes: Vec<u8>| -> Result<()> {
        let packet = RawPacket {
            id,
            payload: bytes.into(),
        };
        client
            .handle_play_packet(player, server, &packet)
            .map_err(|_| "Java packet failed".into())
    };
    let window = place_and_open(player, |pos| {
        let mut click = vec![0];
        click.extend(pos.as_long().to_be_bytes());
        click.push(1);
        for value in [0.5f32, 1.0, 0.5] {
            click.extend(value.to_be_bytes());
        }
        click.extend([0, 0, if pos == POS { 2 } else { 1 }]);
        send(66, click)
    })?;
    // Pick up half the two-emerald stack and place one in the payment slot.
    send(18, vec![window, 1, 0, 28, 1, 0, 0, 0])?;
    send(18, vec![window, 2, 0, 0, 0, 0, 0, 0])?;
    assert_eq!(player.inventory.held_item().item_count, 1);
    // A late close and a wider VarInt with the same low byte are both stale.
    send(19, vec![window - 1])?;
    send(19, vec![window | 0x80, 2])?;
    assert_eq!(player.open_container_pos.load(), Some(POS));
    assert_eq!(player.inventory.held_item().item_count, 1);
    send(53, vec![1, 0, 1, 0])?;
    send(19, vec![window])?;
    Ok(window)
}

// Initial Speed II, 340 ticks, ambient with particles, icon and blend.
fn speed_ii(player: &Player, mut payload: &[u8]) -> bool {
    payload
        .get_var_int()
        .is_ok_and(|target| target.0 == player.entity_id())
        && payload == [0, 1, 0xd4, 2, 15]
}

fn check_java(server: &Arc<Server>, player: &Arc<Player>) -> Result<()> {
    let client = player.client.java().ok_or("missing Java client")?;
    let wire = Arc::new(JavaFrames::default());
    server
        .plugin_manager
        .register::<PacketSentEvent, _>(wire.clone(), EventPriority::Normal, true);

    // 26.4 shifted both the beacon menu registry entry and the three clientbound IDs.
    for (version, menu, open, property, effect) in [
        (Java::V_26_3, 9, 60, 19, 135),
        (Java::V_26_4, 10, 61, 20, 136),
        (Java::V_26_4_1, 10, 61, 20, 136),
    ] {
        client.version.store(version);
        let window = pay_for_speed(server, player)?;
        pulse(player)?;
        player.client.wait_for_packets();

        let mut frames = wire.0.try_lock().map_err(|_| "busy Java capture")?;
        assert!(
            frames
                .iter()
                .any(|(id, body)| *id == open && body.starts_with(&[window, menu]))
        );
        for (key, value) in [(0, 4), (1, 0), (2, 0), (1, 1), (2, 1)] {
            assert!(frames.iter().any(|(id, body)| {
                *id == property && body.as_ref() == [window, 0, key, 0, value]
            }));
        }
        assert!(
            frames
                .iter()
                .any(|(id, body)| *id == effect && speed_ii(player, body))
        );
        frames.clear();
    }
    Ok(())
}

#[derive(Default)]
struct BedrockFrames {
    opened: Vec<Bytes>,
    closed: Vec<Bytes>,
    slots: Vec<(u32, u32, u16)>,
    actors: Vec<[i32; 3]>,
    responses: Vec<ItemStackResponseInfo>,
    effects: Vec<(u64, Vec<u8>)>,
}

impl BedrockFrames {
    fn read(client: &BedrockClient) -> Result<Self> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(client.packets_seen());
        });
        let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
        let receiver = queue.as_mut().ok_or("missing Bedrock queue")?;
        let mut frames = Self::default();
        while let Ok(packet) = receiver.try_recv() {
            let (id, body) = split_raw_packet(&packet.data).ok_or("invalid frame")?;
            let mut payload = body.as_ref();
            match id {
                28 => frames
                    .effects
                    .push((VarULong::read(&mut payload)?.0, payload.to_vec())),
                46 => frames.opened.push(body),
                47 => frames.closed.push(body),
                50 => {
                    let slot = CInventorySlot::read(&mut payload)?;
                    if slot
                        .full_container_name
                        .is_some_and(|name| name.container_name == ContainerName::BeaconPayment)
                    {
                        frames
                            .slots
                            .push((slot.container_id.0, slot.slot.0, slot.item.stack_size));
                    }
                }
                56 => {
                    let actor = CBlockActorData::read_slice(&mut payload)?;
                    let tags = actor.actor_data_tags;
                    if actor.block_position == POS && tags.get_string("id") == Some("Beacon") {
                        frames.actors.push([
                            tags.get_int("Levels").ok_or("missing level")?,
                            tags.get_int("primary").ok_or("missing primary")?,
                            tags.get_int("secondary").ok_or("missing secondary")?,
                        ]);
                    }
                }
                148 => frames
                    .responses
                    .extend(CItemStackResponse::read(&mut payload)?.responses),
                _ => {}
            }
        }
        Ok(frames)
    }

    fn payment(&self, request: i32, count: u8) -> Result<i32> {
        let [response] = self.responses.as_slice() else {
            return Err("expected one stack response".into());
        };
        assert_eq!(
            (response.client_request_id.0, response.result),
            (request, 0)
        );
        let payment = response
            .containers
            .iter()
            .find(|container| {
                container.full_container_name.container_name == ContainerName::BeaconPayment
            })
            .ok_or("missing payment response")?;
        let [update] = payment.slots.as_slice() else {
            return Err("expected one payment slot".into());
        };
        assert_eq!(
            (update.requested_slot, update.slot, update.amount),
            (27, 27, count)
        );
        Ok(update.item_stack_net_id.0)
    }
}

fn check_bedrock(
    server: &Arc<Server>,
    player: &Arc<Player>,
    client: &Arc<BedrockClient>,
) -> Result<()> {
    let send = |id, bytes: Vec<u8>| {
        let packet = RawPacket {
            id,
            payload: bytes.into(),
        };
        client.handle_play_packet(player, server, &packet)
    };
    let _ = BedrockFrames::read(client)?;
    for protocol in [2225, 2259] {
        client.protocol_version.store(protocol, Relaxed);
        client
            .version
            .store(BedrockMinecraftVersion::from_protocol(protocol));
        let window = place_and_open(player, |pos| {
            // InventoryTransaction, UseItem on the top face from the main hand.
            let mut click = vec![0, 0, 2, 0, 0, 1];
            pos.write(&mut click)?;
            click.extend([1, 0, 0]);
            NetworkItemDescriptor::for_protocol(&player.inventory.held_item(), protocol == 2225)
                .write(&mut click)?;
            player.bedrock_pos().to_f32_lossy().write(&mut click)?;
            Vector3::new(0.5f32, 1.0, 0.5).write(&mut click)?;
            let state = player.world().get_block_state_id(&pos);
            VarUInt(BlockState::to_be_network_id(state)).write(&mut click)?;
            click.extend([0, 0]);
            send(30, click)?;
            Ok(())
        })?;
        let opened = BedrockFrames::read(client)?;
        assert_eq!(
            opened.opened,
            [Bytes::from(vec![window, 13, 20, 200, 1, 22, 1])]
        );
        assert!(opened.slots.contains(&(124, 27, 0)));
        assert!(opened.actors.contains(&[4, 0, 0]));

        // Place one emerald from hotbar 0 into BeaconPayment 27, request -3.
        let mut place = vec![1, 5, 1, 1, 1, 1, 28, 0, 0];
        place.extend(player.inventory.held_item().uid.get().to_le_bytes());
        place.extend([8, 0, 27]);
        place.extend([0; 9]); // Empty stack ID, no filters, filter cause zero.
        send(147, place)?;
        let payment = BedrockFrames::read(client)?.payment(-3, 1)?;
        assert!(payment > 0);
        assert_eq!(player.inventory.held_item().item_count, 1);

        let stale = vec![window - 1, 13, 0];
        send(47, stale.clone())?;
        let reply = BedrockFrames::read(client)?;
        assert_eq!(reply.closed, [Bytes::from(stale)]);
        assert!(reply.slots.is_empty());
        assert_eq!(player.open_container_pos.load(), Some(POS));
        assert_eq!(player.inventory.held_item().item_count, 1);

        // BeaconPayment (Haste + Regeneration), then Destroy in the same request -5.
        let mut select = vec![1, 9, 2, 8, 8, 6, 20, 4, 4, 1, 8, 0, 27];
        select.extend(payment.to_le_bytes());
        select.extend([0; 5]);
        send(147, select)?;
        send(47, vec![window, 13, 0])?;
        pulse(player)?;
        let applied = BedrockFrames::read(client)?;
        assert_eq!(applied.payment(-5, 0)?, 0);
        assert!(applied.slots.contains(&(124, 27, 0)));
        assert!(applied.actors.contains(&[4, 3, 10]));
        for id in [6, 20] {
            // Signed effect IDs and duration, unsigned world tick, ambient flag.
            assert!(applied.effects.contains(&(
                u64::try_from(player.entity_id())?,
                vec![1, id, 0, 1, 0xa8, 5, 80, 1],
            )));
        }
    }
    Ok(())
}

fn build_base(world: &World) {
    for layer in 1..=4 {
        for x in -layer..=layer {
            for z in -layer..=layer {
                world
                    .level
                    .set_block_state(&POS.add(x, -layer, z), Block::IRON_BLOCK.default_state.id);
            }
        }
    }
}

fn prepare_clients(java: &Arc<Player>, bedrock: &Arc<Player>) -> Result<()> {
    let radius = NonZeroU8::new(4).ok_or("radius")?;
    for player in [java, bedrock] {
        player
            .watched_section
            .store(Cylindrical::new(POS.chunk_position(), radius));
        player
            .screen_handler_sync_handler
            .store_player(player.clone());
    }
    let java_client = java.client.java().ok_or("missing Java client")?;
    java_client.connection_state.store(ConnectionState::Play);
    java_client.set_player(java.clone());
    Ok(())
}

async fn close_clients(
    world: &World,
    java: &Player,
    bedrock: &Player,
    client: &BedrockClient,
) -> Result<()> {
    let java_client = java.client.java().ok_or("missing Java client")?;
    java_client.clear_player();
    java.screen_handler_sync_handler.clear_player();
    bedrock.screen_handler_sync_handler.clear_player();
    world.players.store(Arc::default());
    java_client.close();
    client.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn beacon_placement_payment_and_effects_on_native_protocols() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    build_base(&world);
    prepare_clients(&java, &bedrock)?;
    let checks =
        check_java(&server, &java).and_then(|()| check_bedrock(&server, &bedrock, &client));
    close_clients(&world, &java, &bedrock, &client).await?;
    world.level.shutdown().await;
    checks
}

async fn load_pump_chunk(world: &World) -> Result<()> {
    let pos = POS.chunk_position();
    // The mixed client fixture inserts a placeholder outside the region scheduler.
    // Only a scheduler-owned chunk takes part in the normal shutdown save.
    world.level.loaded_chunks.remove(&pos);
    world.set_force_loaded_chunks([pos], true);
    timeout(
        Duration::from_secs(30),
        world.level.get_or_fetch_chunk(pos, |_| ()),
    )
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paid_beacon_pulses_after_cold_pump_restart_without_reopening() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    for restarted in [false, true] {
        let (server, world, [bedrock, java], client) = mixed_content_session(&root, "auto").await;
        assert!(matches!(
            server.advanced_config.world.chunk,
            ChunkConfig::Pump
        ));
        prepare_clients(&java, &bedrock)?;
        let java_client = java.client.java().ok_or("missing Java client")?;
        java_client.version.store(Java::V_26_4_1);
        client.protocol_version.store(2259, Relaxed);
        client
            .version
            .store(BedrockMinecraftVersion::from_protocol(2259));
        let wire = Arc::new(JavaFrames::default());
        server.plugin_manager.register::<PacketSentEvent, _>(
            wire.clone(),
            EventPriority::Normal,
            true,
        );

        let checks: Result<()> = async {
            load_pump_chunk(&world).await?;
            if restarted {
                assert_eq!(world.get_world_age(), 79);
                assert_eq!(
                    world.get_block_state_id(&POS),
                    Block::BEACON.default_state.id
                );
                // Let activation discover the saved actor. Looking it up here would
                // construct it on demand and hide a missing chunk migration.
                world.tick(&server);
                assert_eq!(world.get_world_age(), 80);
                java.client.packets_seen().await;
                let frames = wire.0.try_lock().map_err(|_| "busy Java capture")?;
                assert!(frames.iter().all(|(id, _)| *id != 61));
                assert!(
                    frames
                        .iter()
                        .any(|(id, body)| *id == 136 && speed_ii(&java, body))
                );
                drop(frames);
                let packets = BedrockFrames::read(&client)?;
                assert!(packets.opened.is_empty());
                assert!(packets.actors.contains(&[4, 1, 1]));
                // Bedrock encodes both Speed (1) and amplifier (1) as signed VarInts.
                assert!(packets.effects.contains(&(
                    u64::try_from(bedrock.entity_id())?,
                    vec![1, 2, 2, 1, 0xa8, 5, 80, 1],
                )));
            } else {
                build_base(&world);
                pay_for_speed(&server, &java)?;
                assert_eq!(java.open_container_pos.load(), None);
                assert_eq!(java.inventory.held_item().item_count, 1);
                world
                    .level_time
                    .try_lock()
                    .map_err(|_| "busy clock")?
                    .world_age = 79;
            }
            Ok(())
        }
        .await;
        close_clients(&world, &java, &bedrock, &client).await?;
        timeout(Duration::from_secs(30), server.shutdown()).await?;
        checks?;
    }
    Ok(())
}

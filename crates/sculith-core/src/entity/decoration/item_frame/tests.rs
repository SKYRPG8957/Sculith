use super::{Entity, EntityBase, ItemFrameEntity, Player};
use crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent;
use crate::{
    block::registry::BlockActionResult,
    item::{ItemBehaviour, items::hanging_entity::HangingEntityItem},
};
use crate::{
    net::bedrock::{BedrockClient, mixed_content_session},
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::item_spawn::ItemSpawnEvent,
        player::player_interact_entity_event::PlayerInteractEntityEvent,
        server::packet::PacketSentEvent,
    },
    server::Server,
};
use sculith_data::{
    Block, BlockDirection, BlockState,
    bedrock_packet::{ADD_ACTOR, BLOCK_ACTOR_DATA, LEVEL_EVENT, REMOVE_ACTOR, UPDATE_BLOCK},
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    ConnectionState, MultiVersionJavaPacket,
    bedrock::{
        client::CBlockActorData,
        network_item::NetworkItemDescriptor,
        server::{
            inventory_transaction::{
                HandSlot, SInventoryTransaction, TransactionData, UseItemTransactionData,
            },
            player_action::{PlayerActionType, SPlayerAction},
        },
    },
    codec::{var_int::VarInt, var_uint::VarUInt, var_ulong::VarULong},
    java::client::play::CSetEntityMetadata,
    ser::NetworkReadExt,
    serial::{PacketRead, PacketReadSlice},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::{cylindrical_chunk_iterator::Cylindrical, world::BlockFlags};
use std::{
    num::NonZeroU8,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(10, 101, 10);
const WEST: u32 = 4_182_908_482;

#[derive(Default)]
struct Observer {
    packets: Mutex<Vec<(i32, Vec<u8>)>>,
    cancel: AtomicBool,
    deny_drop: AtomicBool,
}

impl EventHandler<EntitySpawnEvent> for Observer {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.cancel.load(Relaxed) {
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<ItemSpawnEvent> for Observer {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.deny_drop.load(Relaxed) {
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<PlayerInteractEntityEvent> for Observer {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerInteractEntityEvent,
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
            let kind = if let Some(java) = event.player.client.java() {
                if event.packet_id != CSetEntityMetadata::to_id(java.version.load()) {
                    return;
                }
                -1
            } else {
                event.packet_id
            };
            self.packets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((kind, event.payload.to_vec()));
        })
    }
}

#[derive(Default)]
struct FrameView {
    blocks: Vec<u32>,
    actors: Vec<NbtCompound>,
    events: Vec<i32>,
    java: Vec<i32>,
    bedrock_entity: bool,
}

impl Observer {
    async fn take(
        &self,
        world: &crate::world::World,
    ) -> std::result::Result<FrameView, Box<dyn std::error::Error>> {
        world.packets_seen().await;
        let mut view = FrameView::default();
        for (kind, packet) in
            std::mem::take(&mut *self.packets.lock().unwrap_or_else(PoisonError::into_inner))
        {
            let mut data = packet.as_slice();
            match kind {
                UPDATE_BLOCK if BlockPos::read(&mut data)? == POS => {
                    let id = VarUInt::read(&mut data)?.0;
                    let _flags = VarUInt::read(&mut data)?;
                    if VarUInt::read(&mut data)?.0 == 0 {
                        view.blocks.push(id);
                    }
                }
                BLOCK_ACTOR_DATA => {
                    let actor = CBlockActorData::read_slice(&mut data)?;
                    if actor.block_position == POS {
                        view.actors.push(actor.actor_data_tags);
                    }
                }
                LEVEL_EVENT => view.events.push(VarInt::read(&mut data)?.0),
                -1 => view.java.push(data.get_var_int()?.0),
                ADD_ACTOR | REMOVE_ACTOR => view.bedrock_entity = true,
                _ => {}
            }
        }
        Ok(view)
    }
}

fn place(player: &Player) -> Result {
    let chunk = POS.chunk_position();
    player
        .watched_section
        .store(Cylindrical::new(chunk, NonZeroU8::new(4).ok_or("no view")?));
    player
        .chunk_sender
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_sent_out_of_band(chunk);
    Ok(())
}

fn click(client: &BedrockClient, player: &Arc<Player>, runtime: u32) {
    let in_hand = NetworkItemDescriptor::for_protocol(
        &player.inventory.held_item(),
        !client.uses_26_70_layout(),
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
                block_face: 4,
                hot_bar_slot: VarInt(i32::from(player.inventory.get_selected_slot())),
                hand: HandSlot::Mainhand,
                item_in_hand: in_hand,
                player_position: player.position().to_f32_lossy(),
                click_position: Vector3::new(0.9, 0.5, 0.5),
                block_runtime_id: VarUInt(runtime),
                client_prediction: 1,
                client_cooldown_state: 0,
            }),
        },
    );
}

fn punch(client: &BedrockClient, player: &Arc<Player>, server: &Arc<Server>) {
    for action in [
        PlayerActionType::StartDestroyBlock,
        PlayerActionType::ContinueDestroyBlock,
        PlayerActionType::AbortDestroyBlock,
    ] {
        client.handle_player_action(
            player,
            server,
            &SPlayerAction {
                player_runtime_id: VarULong(player.entity_id() as u64),
                action,
                block_position: POS,
                result_pos: POS,
                face: VarInt(4),
            },
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_pair_as_directional_bedrock_blocks_and_restore_the_world_on_unpair() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, _], client) = mixed_content_session(&dir, "all").await;
    client.set_player(bedrock.clone());
    place(&bedrock)?;
    let observer = Arc::new(Observer::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    // BDS 1.26.63.1, block layer 0, photo and map bits clear.
    for (kind, id, states) in [
        (
            &EntityType::ITEM_FRAME,
            "ItemFrame",
            [2_475_575_814, 2_334_315_807, WEST],
        ),
        (
            &EntityType::GLOW_ITEM_FRAME,
            "GlowItemFrame",
            [209_894_407, 1_926_062_766, 350_970_419],
        ),
    ] {
        for (face, state) in [
            BlockDirection::Down,
            BlockDirection::Up,
            BlockDirection::West,
        ]
        .into_iter()
        .zip(states)
        {
            let entity = Entity::new(world.clone(), Vector3::new(10.5, 101.5, 10.5), kind);
            let frame = Arc::new(ItemFrameEntity::new(entity));
            frame.set_facing(face);
            assert!(world.spawn_entity(frame.clone()));
            let tracked = world
                .entity_tracker
                .get_tracked_entity(frame.get_entity().entity_id)
                .ok_or("missing frame")?;
            tracked.update_player(&bedrock, &world);
            let view = observer.take(&world).await?;
            assert_eq!(view.blocks, [state]);
            assert!(!view.bedrock_entity);
            let nbt = view.actors.last().ok_or("missing Bedrock frame")?;
            assert_eq!(nbt.get_string("id"), Some(id));
            assert_eq!(nbt.get_int("BlockEntityVersion"), Some(0));
            assert_eq!(nbt.get_int("x"), Some(10));
            assert_eq!(nbt.get_int("y"), Some(101));
            assert_eq!(nbt.get_int("z"), Some(10));
            assert!(nbt.get_compound("Item").is_none());
            assert!(world.get_block_state(&POS).is_air());
            tracked.remove_player(&bedrock);
            let view = observer.take(&world).await?;
            assert_eq!(
                view.blocks,
                [BlockState::to_be_network_id(Block::AIR.default_state.id)]
            );
            assert!(!view.bedrock_entity);
            frame.get_entity().remove();
        }
    }
    world.level.shutdown().await;
    Ok(())
}

async fn check_fill_and_rotation(
    observer: &Observer,
    id: i32,
    client: &BedrockClient,
    bedrock: &Arc<Player>,
    state: u32,
    frame: &ItemFrameEntity,
) -> Result {
    let view = observer.take(&bedrock.world()).await?;
    assert!(view.java.contains(&id));
    assert!(view.events.contains(&1040));
    let filled = view.actors.last().ok_or("no filled frame")?;
    let item = filled.get_compound("Item").ok_or("missing elytra")?;
    assert_eq!(item.get_string("Name"), Some("minecraft:elytra"));
    assert_eq!(item.get_byte("Count"), Some(1));
    assert_eq!(
        item.get_compound("tag")
            .and_then(|tag| tag.get_int("Damage")),
        Some(0)
    );
    click(client, bedrock, state);
    assert_eq!(frame.get_rotation(), 1);
    let view = observer.take(&bedrock.world()).await?;
    assert!(view.events.contains(&1044));
    assert_eq!(
        view.actors
            .last()
            .and_then(|nbt| nbt.get_float("ItemRotation")),
        Some(45.0)
    );
    let mut saved = NbtCompound::new();
    frame.write_custom_nbt(&mut saved);
    assert_eq!(saved.get_byte("Facing"), Some(4));
    assert_eq!(saved.get_byte("ItemRotation"), Some(1));
    assert_eq!(
        saved
            .get_compound("Item")
            .and_then(ItemStack::read_item_stack)
            .map(|stack| stack.item.id),
        Some(Item::ELYTRA.id)
    );
    Ok(())
}

fn interactions(server: &Server) -> Arc<Observer> {
    let observer = Arc::new(Observer::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    server
        .plugin_manager
        .register::<PlayerInteractEntityEvent, _>(observer.clone(), EventPriority::Normal, true);
    server.plugin_manager.register::<ItemSpawnEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    observer
}

fn dropped_elytras(world: &crate::world::World) -> usize {
    world
        .entities
        .load()
        .iter()
        .filter_map(|actor| {
            actor
                .cast_any()
                .downcast_ref::<crate::entity::item::ItemEntity>()
        })
        .filter_map(crate::entity::item::ItemEntity::try_spawn_stack)
        .filter(|stack| stack.item.id == Item::ELYTRA.id)
        .map(|stack| usize::from(stack.item_count))
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bedrock_click_rotate_and_punch_share_one_elytra_with_java_and_honor_vetoes() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let connection = java.client.java().ok_or("missing Java client")?;
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    client.set_player(bedrock.clone());
    place(&bedrock)?;
    place(&java)?;
    world.set_block_state(
        &BlockPos::new(11, 101, 10),
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let observer = interactions(&server);
    for (protocol, kind, state) in [
        (2225, &EntityType::ITEM_FRAME, WEST),
        (2259, &EntityType::GLOW_ITEM_FRAME, 350_970_419),
    ] {
        client.protocol_version.store(protocol, Relaxed);
        let frame = Arc::new(ItemFrameEntity::new(Entity::new(
            world.clone(),
            Vector3::new(10.96875, 101.5, 10.5),
            kind,
        )));
        frame.set_facing(BlockDirection::West);
        assert!(world.spawn_entity(frame.clone()));
        let id = frame.get_entity().entity_id;
        let tracked = world
            .entity_tracker
            .get_tracked_entity(id)
            .ok_or("missing frame")?;
        for player in [&bedrock, &java] {
            tracked.update_player(player, &world);
        }
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::ELYTRA));
        let stale = if state == WEST { 350_970_419 } else { WEST };
        click(&client, &bedrock, stale);
        assert!(frame.get_item().is_empty());
        observer.cancel.store(true, Relaxed);
        click(&client, &bedrock, state);
        assert!(frame.get_item().is_empty());
        assert_eq!(bedrock.inventory.held_item().item.id, Item::ELYTRA.id);
        observer.cancel.store(false, Relaxed);
        observer.take(&world).await?;
        click(&client, &bedrock, state);
        assert_eq!(frame.get_item().item.id, Item::ELYTRA.id);
        assert!(bedrock.inventory.held_item().is_empty());
        tracked.send_changes(&world);
        check_fill_and_rotation(&observer, id, &client, &bedrock, state, &frame).await?;
        tracked.remove_player(&bedrock);
        click(&client, &bedrock, state);
        assert_eq!(frame.get_rotation(), 1);
        let mut empty = ItemStack::EMPTY.clone();
        assert!(frame.interact(&java, &mut empty));
        tracked.update_player(&bedrock, &world);
        assert_eq!(
            observer
                .take(&world)
                .await?
                .actors
                .last()
                .and_then(|nbt| nbt.get_float("ItemRotation")),
            Some(90.0)
        );
        observer.cancel.store(true, Relaxed);
        punch(&client, &bedrock, &server);
        assert_eq!(frame.get_item().item.id, Item::ELYTRA.id);
        observer.cancel.store(false, Relaxed);
        let before = dropped_elytras(&world);
        observer.deny_drop.store(true, Relaxed);
        punch(&client, &bedrock, &server);
        assert_eq!(frame.get_item().item.id, Item::ELYTRA.id);
        assert_eq!(dropped_elytras(&world), before);
        observer.deny_drop.store(false, Relaxed);
        punch(&client, &bedrock, &server);
        assert_eq!(dropped_elytras(&world), before + 1);
        assert!(frame.get_item().is_empty());
        assert!(!frame.get_entity().is_removed());
        let view = observer.take(&world).await?;
        assert!(view.events.contains(&1043));
        assert!(
            view.actors
                .last()
                .is_some_and(|nbt| nbt.get_compound("Item").is_none())
        );
        frame.get_entity().remove();
        assert_eq!(
            observer.take(&world).await?.blocks.last(),
            Some(&BlockState::to_be_network_id(Block::AIR.default_state.id))
        );
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_placement_requires_free_space_and_a_committed_spawn() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_bedrock, java], _) = mixed_content_session(&dir, "all").await;
    let support = BlockPos::new(11, 101, 10);
    world.set_block_state(
        &support,
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let observer = Arc::new(Observer::default());
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        observer.clone(),
        EventPriority::Normal,
        true,
    );
    let put = |stack: &mut ItemStack| {
        HangingEntityItem.use_on_block(
            stack,
            &java,
            support,
            BlockDirection::West,
            Vector3::new(0.0, 0.5, 0.5),
            &Block::STONE,
            &server,
        )
    };
    java.inventory
        .set_held_item(ItemStack::new(2, &Item::GLOW_ITEM_FRAME));
    let mut stack = java.inventory.held_item();
    observer.cancel.store(true, Relaxed);
    assert!(matches!(put(&mut stack), BlockActionResult::Fail));
    assert_eq!(stack.item_count, 2);
    observer.cancel.store(false, Relaxed);
    assert!(matches!(put(&mut stack), BlockActionResult::Success));
    assert_eq!(stack.item_count, 1);
    java.inventory.set_held_item(stack.clone());
    assert!(matches!(put(&mut stack), BlockActionResult::Fail));
    assert_eq!(stack.item_count, 1);
    {
        let frames = world.entities.load();
        let mut actors = frames
            .iter()
            .filter_map(|actor| actor.cast_any().downcast_ref::<ItemFrameEntity>());
        let frame = actors.next().ok_or("no frame")?;
        assert!(frame.is_glow());
        assert_eq!(frame.get_facing(), BlockDirection::West);
        assert_eq!(frame.get_entity().block_pos.load(), POS);
        assert!(actors.next().is_none());
    };
    world.level.shutdown().await;
    Ok(())
}

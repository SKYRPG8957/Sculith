use super::{BedrockClient, mixed_content_session, split_raw_packet};
use crate::{
    block::{
        BlockBehaviour, GetScreenHandlerFactoryArgs,
        blocks::cartography_table::CartographyTableBlock,
    },
    entity::player::Player,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, inventory::craft_item::CraftItemEvent},
    },
    server::Server,
};
use sculith_data::{
    Block,
    data_component_impl::{MapIdImpl, MapPostProcessingImpl},
    item::Item,
    item_stack::ItemStack,
    statistic::StatisticCategory,
};
use sculith_inventory::{
    cartography_table_screen_handler::CartographyTableScreenHandler, screen_handler::ScreenHandler,
};
use sculith_protocol::{
    bedrock::{
        client::{
            inventory_content::CInventoryContent,
            inventory_slot::CInventorySlot,
            item_stack_response::{CItemStackResponse, ItemStackResponseInfo},
        },
        network_item::{ContainerName as Name, FullContainerName, ItemStackWrapper},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo as Info,
            SItemStackRequest,
        },
    },
    codec::{item_stack_seralizer::OptionalItemStackHash, var_int::VarInt, var_uint::VarUInt},
    java::server::play::{SClickSlot, SlotActionType},
    serial::{PacketRead, PacketWrite},
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn open_table(player: &Arc<Player>, server: &Server) -> Result<u8> {
    let world = player.world();
    let position = BlockPos::new(10, 100, 11);
    world.set_block_state(
        &position,
        Block::CARTOGRAPHY_TABLE.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    let factory = CartographyTableBlock
        .get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server,
            world: &world,
            block: &Block::CARTOGRAPHY_TABLE,
            position: &position,
            player,
        })
        .ok_or("missing cartography factory")?;
    player
        .open_handled_screen(factory.as_ref(), Some(position))
        .ok_or_else(|| "table did not open".into())
}

fn table(player: &Player) -> Result<[ItemStack; 3]> {
    let current = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    let handler = current.try_lock().map_err(|_| "busy screen")?;
    let screen = handler
        .as_any()
        .downcast_ref::<CartographyTableScreenHandler>()
        .ok_or("not a cartography screen")?;
    Ok(std::array::from_fn(|i| {
        screen.get_behaviour().slots[i].get_cloned_stack()
    }))
}

#[derive(Default)]
struct Gate {
    action: AtomicU8,
    calls: AtomicUsize,
}

impl EventHandler<CraftItemEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CraftItemEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.calls.fetch_add(1, Relaxed);
            // Event handlers must be able to inspect and edit a live table without deadlocking.
            let Ok(current) = event.player.current_screen_handler.try_lock() else {
                return;
            };
            let Ok(handler) = current.try_lock() else {
                return;
            };
            let slots = &handler.get_behaviour().slots;
            match self.action.load(Relaxed) {
                1 => event.cancelled = true,
                2 => slots[1].set_stack(slots[1].get_cloned_stack().copy_with_count(7)),
                _ => {}
            }
        })
    }
}

fn new_map(player: &Player, server: &Server, scale: i8) -> Result<ItemStack> {
    let id = server.try_next_map_id().ok_or("map limit")?;
    let data = server
        .map_manager
        .create_world_map(id, &player.world(), 32, -72, scale);
    data.try_lock().map_err(|_| "busy map")?.set_color(4, 1, 33);
    Ok(filled_map(id))
}

fn filled_map(id: i32) -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::FILLED_MAP);
    stack.set_data_component(MapIdImpl { id });
    stack
}

fn map_id(stack: &ItemStack) -> Result<i32> {
    assert_eq!(stack.item.id, Item::FILLED_MAP.id);
    assert!(
        stack
            .get_data_component::<MapPostProcessingImpl>()
            .and_then(|p| p.processing)
            .is_none()
    );
    stack
        .get_data_component::<MapIdImpl>()
        .map(|v| v.id)
        .ok_or_else(|| "missing map ID".into())
}

fn verify_result(server: &Server, stack: &ItemStack, old: i32, material: &Item) -> Result<()> {
    let id = map_id(stack)?;
    let clone = material.id == Item::MAP.id;
    let locked = material.id == Item::GLASS_PANE.id;
    assert_eq!(stack.item_count, if clone { 2 } else { 1 });
    assert_eq!(id == old, clone);
    let data = server.map_manager.get_map(id).ok_or("missing result")?;
    {
        let result = data.try_lock().map_err(|_| "busy output")?;
        assert_eq!(result.locked, locked);
        assert_eq!(result.scale, if clone || locked { 1 } else { 2 });
        if clone || locked {
            assert_eq!(result.colors[132], 33);
        }
    }
    let original = server.map_manager.get_map(old).ok_or("missing input")?;
    let data = original.try_lock().map_err(|_| "busy original")?;
    assert_eq!((data.locked, data.scale, data.colors[132]), (false, 1, 33));
    Ok(())
}

fn click(
    player: &Arc<Player>,
    server: &Arc<Server>,
    window: u8,
    slot: i16,
    mode: SlotActionType,
    button: i8,
) {
    player.on_slot_click(
        SClickSlot {
            sync_id: VarInt(i32::from(window)),
            revision: VarInt(0),
            slot,
            button,
            mode,
            length_of_array: VarInt(0),
            array_of_changed_slots: Vec::new(),
            carried_item: OptionalItemStackHash(None),
        },
        server,
    );
}

fn load_java(
    player: &Arc<Player>,
    server: &Arc<Server>,
    window: u8,
    map: ItemStack,
    material: &'static Item,
) {
    player.inventory.set_slot(0, map);
    player.inventory.set_slot(1, ItemStack::new(1, material));
    for slot in [30, 31] {
        click(player, server, window, slot, SlotActionType::QuickMove, 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_java_survival_commits_scale_lock_and_clone_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_viewer, player], client) = mixed_content_session(&root, "all").await;
    let window = open_table(&player, &server)?;
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<CraftItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    for (material, mode, button) in [
        (&Item::PAPER, SlotActionType::QuickMove, 0),
        (&Item::GLASS_PANE, SlotActionType::Swap, 8),
        (&Item::MAP, SlotActionType::Pickup, 1),
    ] {
        let map = new_map(&player, &server, 1)?;
        let id = map_id(&map)?;
        let count = server.map_manager.maps.len();
        load_java(&player, &server, window, map, material);
        assert_eq!(table(&player)?[2].item.id, Item::FILLED_MAP.id);
        assert_eq!(server.map_manager.maps.len(), count);
        click(&player, &server, window, 2, mode.clone(), button);
        if mode == SlotActionType::Pickup {
            click(&player, &server, window, 38, SlotActionType::Pickup, 0);
        }
        assert!(table(&player)?.iter().all(ItemStack::is_empty));
        verify_result(&server, &player.inventory.get_slot(8), id, material)?;
        assert_eq!(
            server.map_manager.maps.len(),
            count + usize::from(material.id != Item::MAP.id)
        );
        player.inventory.set_slot(8, ItemStack::EMPTY.clone());
    }
    assert_eq!(gate.calls.load(Relaxed), 3);
    assert_eq!(
        player.get_stat(StatisticCategory::Crafted, i32::from(Item::FILLED_MAP.id)),
        4
    );
    player.close_handled_screen();
    world.players.store(Arc::default());
    player.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_java_rechecks_hooks_capacity_unknown_and_max_scale() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_viewer, player], client) = mixed_content_session(&root, "all").await;
    for map in [filled_map(i32::MAX), new_map(&player, &server, 4)?] {
        let window = open_table(&player, &server)?;
        load_java(&player, &server, window, map, &Item::PAPER);
        assert!(table(&player)?[2].is_empty());
        player.close_handled_screen();
    }
    let window = open_table(&player, &server)?;
    let map = new_map(&player, &server, 1)?;
    let id = map_id(&map)?;
    let count = server.map_manager.maps.len();
    load_java(&player, &server, window, map, &Item::PAPER);
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<CraftItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    let take = || click(&player, &server, window, 2, SlotActionType::QuickMove, 0);
    gate.action.store(1, Relaxed);
    take();
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 1, 1]);
    gate.action.store(2, Relaxed);
    take();
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 7, 1]);
    assert!(player.inventory.get_slot(8).is_empty());
    gate.action.store(0, Relaxed);
    for i in 0..36 {
        player
            .inventory
            .set_slot(i, ItemStack::new(64, &Item::STONE));
    }
    take();
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 7, 1]);
    assert_eq!(server.map_manager.maps.len(), count);
    player.inventory.set_slot(8, ItemStack::EMPTY.clone());
    take();
    assert_eq!(table(&player)?.map(|s| s.item_count), [0, 6, 0]);
    verify_result(&server, &player.inventory.get_slot(8), id, &Item::PAPER)?;
    assert_eq!(server.map_manager.maps.len(), count + 1);
    player.close_handled_screen();
    world.players.store(Arc::default());
    player.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

fn slot(name: Name, slot_id: u8, stack_id: i32) -> Info {
    Info {
        container_name: FullContainerName {
            container_name: name,
            dynamic_id: None,
        },
        slot_id,
        stack_id,
    }
}

#[derive(Default)]
struct Wire {
    opened: Vec<(u8, u8)>,
    inputs: Vec<(Name, u32, u16)>,
    responses: Vec<ItemStackResponseInfo>,
    map_uuid: Option<i64>,
}

fn wire(client: &BedrockClient) -> Result<Wire> {
    let mut queue = client.outgoing_packet_queue_recv.try_lock()?;
    let receiver = queue.as_mut().ok_or("missing outbound queue")?;
    let mut wire = Wire::default();
    while let Ok(packet) = receiver.try_recv() {
        let (id, body) = split_raw_packet(&packet.data).ok_or("invalid frame")?;
        let mut payload = body.as_ref();
        match id {
            46 => wire
                .opened
                .push((u8::read(&mut payload)?, u8::read(&mut payload)?)),
            49 => {
                let content = CInventoryContent::read(&mut payload)?;
                if content.container_id.0 == 0 {
                    wire.map_uuid = if let Some(stack) = content.slots.get(2) {
                        let mut bytes = Vec::new();
                        stack.write(&mut bytes)?;
                        let mut data = bytes.as_slice();
                        let wrapped = ItemStackWrapper::read(&mut data)?;
                        assert!(data.is_empty());
                        wrapped.nbt_data.get_long("map_uuid")
                    } else {
                        None
                    };
                }
            }
            50 => {
                let update = CInventorySlot::read(&mut payload)?;
                if let Some(name) = update.full_container_name
                    && INPUTS
                        .iter()
                        .any(|&(other, _)| other == name.container_name)
                {
                    assert_eq!(update.container_id.0, 124);
                    wire.inputs
                        .push((name.container_name, update.slot.0, update.item.stack_size));
                }
            }
            148 => wire
                .responses
                .extend(CItemStackResponse::read(&mut payload)?.responses),
            _ => {}
        }
    }
    Ok(wire)
}

fn send(
    player: &Arc<Player>,
    client: &BedrockClient,
    actions: Vec<Action>,
    status: u8,
) -> Result<Wire> {
    client.handle_item_stack_request(
        player,
        SItemStackRequest {
            requests: vec![ItemStackRequest {
                request_id: VarInt(-3),
                actions,
                filter_strings: Vec::new(),
                filter_cause: 0,
            }],
        },
    );
    let wire = wire(client)?;
    assert_eq!(wire.responses.len(), 1);
    assert_eq!(wire.responses[0].client_request_id.0, -3);
    assert_eq!(wire.responses[0].result, status);
    Ok(wire)
}

// The static recipe IDs are shared by the 2225/2259 Sculith palettes.
// BDS advertises the same multi-recipe UUIDs with server-local network IDs.
const DUPLICATE: u32 = 3288;
const SCALE: u32 = 3289;
const LOCK: u32 = 3290;
const INPUTS: [(Name, u8); 2] = [
    (Name::CartographyInput, 12),
    (Name::CartographyAdditional, 13),
];

fn place(player: &Arc<Player>, client: &BedrockClient, items: [ItemStack; 2]) -> Result<()> {
    for ((i, (name, id)), stack) in (0u8..).zip(INPUTS).zip(items) {
        let uid = stack.uid;
        let count = stack.item_count;
        player.inventory.set_slot(usize::from(i), stack);
        let wire = send(
            player,
            client,
            vec![Action::Place {
                count,
                source: slot(Name::Inventory, i, uid.get()),
                destination: slot(name, id, 0),
            }],
            0,
        )?;
        assert!(
            wire.inputs
                .contains(&(name, u32::from(id), u16::from(count)))
        );
        assert_eq!(table(player)?[usize::from(i)].uid, uid);
        assert!(player.inventory.get_slot(usize::from(i)).is_empty());
    }
    Ok(())
}

fn craft(inputs: &[ItemStack; 3], id: u32) -> Vec<Action> {
    let mut actions = vec![Action::CraftRecipe {
        recipe_id: VarUInt(id),
        repetitions: 1,
    }];
    for ((name, slot_id), stack) in INPUTS.into_iter().zip(inputs) {
        actions.push(Action::Consume {
            count: 1,
            source: slot(name, slot_id, stack.uid.get()),
        });
    }
    actions.push(Action::Take {
        count: inputs[2].item_count,
        source: slot(Name::CreatedOutput, 50, -3),
        destination: slot(Name::Inventory, 2, 0),
    });
    actions
}

async fn check_bedrock(protocol: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(protocol, Relaxed);
    let window = open_table(&player, &server)?;
    assert_eq!(wire(&client)?.opened, [(window, 30)]);
    for (material, recipe) in [
        (&Item::PAPER, SCALE),
        (&Item::GLASS_PANE, LOCK),
        (&Item::MAP, DUPLICATE),
    ] {
        let map = new_map(&player, &server, 1)?;
        let id = map_id(&map)?;
        let count = server.map_manager.maps.len();
        place(&player, &client, [map, ItemStack::new(1, material)])?;
        let before = table(&player)?;
        let accepted = send(&player, &client, craft(&before, recipe), 0)?;
        for (name, slot_id) in INPUTS {
            let changes = accepted.responses[0]
                .containers
                .iter()
                .find(|c| c.full_container_name.container_name == name)
                .ok_or("missing response")?;
            assert_eq!(changes.slots.len(), 1);
            let update = &changes.slots[0];
            assert_eq!(
                (update.slot, update.requested_slot, update.amount),
                (slot_id, slot_id, 0)
            );
            assert!(accepted.inputs.contains(&(name, u32::from(slot_id), 0)));
        }
        assert!(table(&player)?.iter().all(ItemStack::is_empty));
        let result = player.inventory.get_slot(2);
        verify_result(&server, &result, id, material)?;
        assert_eq!(accepted.map_uuid, Some(i64::from(map_id(&result)?) + 1));
        send(&player, &client, craft(&before, recipe), 1)?;
        assert!(player.inventory.get_slot(2).are_equal(&result));
        assert_eq!(
            server.map_manager.maps.len(),
            count + usize::from(material.id != Item::MAP.id)
        );
        player.inventory.set_slot(2, ItemStack::EMPTY.clone());
    }
    assert_eq!(
        player.get_stat(StatisticCategory::Crafted, i32::from(Item::FILLED_MAP.id)),
        4
    );
    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_survival_wire_2225_2259() -> Result<()> {
    for protocol in [2225, 2259] {
        check_bedrock(protocol).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_bedrock_validates_revision_payment_and_plugin_changes() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    open_table(&player, &server)?;
    let map = new_map(&player, &server, 1)?;
    let id = map_id(&map)?;
    let count = server.map_manager.maps.len();
    place(&player, &client, [map, ItemStack::new(1, &Item::PAPER)])?;
    let inputs = table(&player)?;
    let valid = || craft(&inputs, SCALE);
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<CraftItemEvent, _>(gate.clone(), EventPriority::Normal, true);

    send(&player, &client, craft(&inputs, LOCK), 1)?;
    let mut repeated = valid();
    repeated.insert(
        1,
        Action::Consume {
            count: 1,
            source: slot(Name::CartographyInput, 12, inputs[0].uid.get()),
        },
    );
    send(&player, &client, repeated, 1)?;
    let mut stale = valid();
    stale[1] = Action::Consume {
        count: 1,
        source: slot(Name::CartographyInput, 12, inputs[1].uid.get()),
    };
    send(&player, &client, stale, 1)?;
    let mut forged = valid();
    forged[3] = Action::Take {
        count: 1,
        source: slot(Name::CreatedOutput, 50, -9),
        destination: slot(Name::Inventory, 2, 0),
    };
    send(&player, &client, forged, 1)?;
    let mut unpaid = valid();
    unpaid.remove(1);
    send(&player, &client, unpaid, 1)?;
    assert_eq!(gate.calls.load(Relaxed), 0);
    gate.action.store(1, Relaxed);
    send(&player, &client, valid(), 1)?;
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 1, 1]);
    gate.action.store(2, Relaxed);
    send(&player, &client, valid(), 1)?;
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 7, 1]);
    assert!(player.inventory.get_slot(2).is_empty());
    assert_eq!(server.map_manager.maps.len(), count);
    gate.action.store(0, Relaxed);
    send(&player, &client, craft(&table(&player)?, SCALE), 0)?;
    assert_eq!(table(&player)?.map(|s| s.item_count), [0, 6, 0]);
    verify_result(&server, &player.inventory.get_slot(2), id, &Item::PAPER)?;
    assert_eq!(server.map_manager.maps.len(), count + 1);
    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

mod drop_result;
mod locator;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_left_in_a_saved_world_requires_the_table_item() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "none").await;
    assert!(!server.content.item(&Item::CARTOGRAPHY_TABLE));
    assert!(open_table(&player, &server).is_err());
    assert!(open_table(&java, &server).is_err());
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cartography_explorer_lock_offhand_and_clone_require_full_capacity() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_viewer, player], client) = mixed_content_session(&root, "all").await;
    let window = open_table(&player, &server)?;
    let id = map_id(&new_map(&player, &server, 1)?)?;
    let mut explorer = ItemStack::new(1, &Item::WOODLAND_MANSION_MAP);
    explorer.set_data_component(MapIdImpl { id });
    load_java(&player, &server, window, explorer, &Item::PAPER);
    assert!(table(&player)?[2].is_empty());
    player
        .inventory
        .set_slot(1, ItemStack::new(1, &Item::GLASS_PANE));
    click(&player, &server, window, 1, SlotActionType::Swap, 1);
    click(&player, &server, window, 2, SlotActionType::Swap, 40);
    let locked = player.inventory.get_slot(40);
    assert_eq!(locked.item.id, Item::WOODLAND_MANSION_MAP.id);
    let copy = locked
        .get_data_component::<MapIdImpl>()
        .ok_or("missing lock ID")?
        .id;
    assert_ne!(id, copy);
    let data = server
        .map_manager
        .get_map(copy)
        .ok_or("missing locked data")?;
    assert!(data.try_lock().map_err(|_| "busy map")?.locked);
    let total = server.map_manager.maps.len();
    click(&player, &server, window, 0, SlotActionType::Swap, 40);
    player.inventory.set_slot(1, ItemStack::new(1, &Item::MAP));
    click(&player, &server, window, 31, SlotActionType::QuickMove, 0);
    assert!(table(&player)?[2].are_equal(&locked.copy_with_count(2)));
    for index in 0..36 {
        player
            .inventory
            .set_slot(index, ItemStack::new(64, &Item::STONE));
    }
    player.inventory.set_slot(8, locked.copy_with_count(63));
    click(&player, &server, window, 2, SlotActionType::QuickMove, 0);
    assert_eq!(player.inventory.get_slot(8).item_count, 63);
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 1, 2]);
    player.inventory.set_slot(7, locked.copy_with_count(63));
    click(&player, &server, window, 2, SlotActionType::QuickMove, 0);
    for i in [7, 8] {
        assert!(
            player
                .inventory
                .get_slot(i)
                .are_equal(&locked.copy_with_count(64))
        );
    }
    assert!(table(&player)?.iter().all(ItemStack::is_empty));
    assert_eq!(server.map_manager.maps.len(), total);
    player.close_handled_screen();
    world.players.store(Arc::default());
    player.client.java().ok_or("missing Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

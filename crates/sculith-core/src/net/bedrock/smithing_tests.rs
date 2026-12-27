use super::{BedrockClient, mixed_content_session, split_raw_packet};
use crate::{
    block::{
        BlockBehaviour, GetScreenHandlerFactoryArgs, blocks::smithing_table::SmithingTableBlock,
    },
    entity::player::Player,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, inventory::smith_item::SmithItemEvent},
    },
    server::Server,
};
use sculith_data::{
    Block, data_component_impl::TrimImpl, enchantment::Enchantment, item::Item,
    item_stack::ItemStack, statistic::StatisticCategory, trim_material::TrimMaterial,
    trim_pattern::TrimPattern,
};
use sculith_inventory::{
    crafting::recipe_provider::RecipeProvider, inventory::Inventory, screen_handler::ScreenHandler,
    smithing_table_screen_handler::SmithingTableScreenHandler,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::{
        client::{
            inventory_slot::CInventorySlot,
            item_stack_response::{CItemStackResponse, ItemStackResponseInfo},
        },
        network_item::{ContainerName as Name, FullContainerName, NetworkItemDescriptor},
        server::item_stack_request::{
            ItemStackRequest, ItemStackRequestAction as Action, ItemStackRequestSlotInfo as Info,
            SItemStackRequest,
        },
    },
    codec::{
        item_stack_seralizer::OptionalItemStackHash, recipe::DynamicRecipe, var_int::VarInt,
        var_uint::VarUInt,
    },
    java::server::play::{SClickSlot, SlotActionType},
    serial::PacketRead,
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicUsize, Ordering::Relaxed},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Static recipe IDs in both Bedrock palettes. The template follows the other two UI inputs.
const HELMET: u32 = 4761;
const TRIM: u32 = 4770;
const INPUTS: [(Name, u8); 3] = [
    (Name::SmithingTableTemplate, 53),
    (Name::SmithingTableInput, 51),
    (Name::SmithingTableMaterial, 52),
];

fn ingredients(armor: ItemStack, trim: bool) -> [ItemStack; 3] {
    let (template, addition) = if trim {
        (
            &Item::SPIRE_ARMOR_TRIM_SMITHING_TEMPLATE,
            &Item::AMETHYST_SHARD,
        )
    } else {
        (
            &Item::NETHERITE_UPGRADE_SMITHING_TEMPLATE,
            &Item::NETHERITE_INGOT,
        )
    };
    [
        ItemStack::new(2, template),
        armor,
        ItemStack::new(2, addition),
    ]
}

fn helmet() -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::DIAMOND_HELMET);
    stack.set_damage(31);
    stack.enchant(&Enchantment::PROTECTION, 3);
    stack
}

fn check_result(stack: &ItemStack, expected: &Item) -> Result<()> {
    assert_eq!(stack.item.id, expected.id);
    assert_eq!(stack.item_count, 1);
    assert_eq!(stack.get_damage(), 31);
    assert_eq!(stack.get_enchantment_level(&Enchantment::PROTECTION), 3);
    let trim = stack
        .get_data_component::<TrimImpl>()
        .ok_or("missing trim")?;
    assert_eq!(trim.material_enum(), Some(TrimMaterial::Amethyst));
    assert_eq!(trim.pattern_enum(), Some(TrimPattern::Spire));
    let mut nbt = NbtCompound::new();
    stack.write_item_stack(&mut nbt);
    assert!(ItemStack::read_item_stack(&nbt).is_some_and(|restored| restored.are_equal(stack)));
    Ok(())
}

fn open_table(player: &Arc<Player>, server: &Server) -> Result<u8> {
    let world = player.world();
    let position = BlockPos::new(10, 100, 11);
    world.set_block_state(
        &position,
        Block::SMITHING_TABLE.default_state.id,
        BlockFlags::FORCE_STATE,
    );
    let factory = SmithingTableBlock
        .get_screen_handler_factory(GetScreenHandlerFactoryArgs {
            server,
            world: &world,
            block: &Block::SMITHING_TABLE,
            position: &position,
            player,
        })
        .ok_or("missing smithing factory")?;
    player
        .open_handled_screen(factory.as_ref(), Some(position))
        .ok_or_else(|| "table did not open".into())
}

fn table(player: &Player) -> Result<[ItemStack; 4]> {
    let current = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    let handler = current.try_lock().map_err(|_| "busy screen")?;
    let screen = handler
        .as_any()
        .downcast_ref::<SmithingTableScreenHandler>()
        .ok_or("not a smithing screen")?;
    Ok(std::array::from_fn(|i| {
        screen.get_behaviour().slots[i].get_cloned_stack()
    }))
}

#[derive(Default)]
struct Gate {
    action: AtomicU8,
    calls: AtomicUsize,
}

impl EventHandler<SmithItemEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut SmithItemEvent,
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
                2 => slots[2].set_stack(slots[2].get_cloned_stack().copy_with_count(7)),
                _ => {}
            }
        })
    }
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

fn place(player: &Arc<Player>, client: &BedrockClient, items: [ItemStack; 3]) -> Result<()> {
    let mut actions = Vec::new();
    for ((i, (name, id)), stack) in (0u8..).zip(INPUTS).zip(items) {
        actions.push(Action::Place {
            count: stack.item_count,
            source: slot(Name::HotBar, i, stack.uid.get()),
            destination: slot(name, id, 0),
        });
        player.inventory.set_slot(usize::from(i), stack);
    }
    let received = send(player, client, actions, 0)?;
    for ((name, id), count) in INPUTS.into_iter().zip([2, 1, 2]) {
        assert!(received.inputs.contains(&(name, u32::from(id), count)));
    }
    Ok(())
}

fn craft(inputs: &[ItemStack; 4], id: u32) -> Vec<Action> {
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
        count: 1,
        source: slot(Name::CreatedOutput, 50, -3),
        destination: slot(Name::HotBar, 8, 0),
    });
    actions
}

fn completed(wire: &Wire, player: &Player) -> Result<()> {
    for ((name, id), count) in INPUTS.into_iter().zip([1, 0, 1]) {
        let response = wire.responses[0]
            .containers
            .iter()
            .find(|c| c.full_container_name.container_name == name)
            .ok_or("missing input update")?;
        assert_eq!(response.slots.len(), 1);
        let update = &response.slots[0];
        assert_eq!(
            (update.requested_slot, update.slot, update.amount),
            (id, id, count)
        );
        assert!(
            wire.inputs
                .contains(&(name, u32::from(id), u16::from(count)))
        );
    }
    assert_eq!(table(player)?.map(|s| s.item_count), [1, 0, 1, 0]);
    Ok(())
}

async fn check_bedrock(protocol: u32) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    client.protocol_version.store(protocol, Relaxed);
    let window = open_table(&player, &server)?;
    assert_eq!(wire(&client)?.opened, [(window, 33)]);

    place(&player, &client, ingredients(helmet(), true))?;
    let first = table(&player)?;
    check_result(&first[3], &Item::DIAMOND_HELMET)?;
    completed(&send(&player, &client, craft(&first, TRIM), 0)?, &player)?;
    let trimmed = player.inventory.get_slot(8);
    check_result(&trimmed, &Item::DIAMOND_HELMET)?;
    let data = NetworkItemDescriptor::for_protocol(&trimmed, protocol == 2225).nbt_data;
    let trim = data.get_compound("Trim").ok_or("missing Bedrock trim")?;
    assert_eq!(trim.get_string("Pattern"), Some("spire"));
    assert_eq!(trim.get_string("Material"), Some("amethyst"));

    player.close_handled_screen();
    player.inventory.set_slot(8, ItemStack::EMPTY.clone());
    open_table(&player, &server)?;
    let _ = wire(&client)?;
    place(&player, &client, ingredients(trimmed, false))?;
    let second = table(&player)?;
    check_result(&second[3], &Item::NETHERITE_HELMET)?;
    let mut without_consume = craft(&second, HELMET);
    without_consume.retain(|a| !matches!(a, Action::Consume { .. }));
    completed(&send(&player, &client, without_consume, 0)?, &player)?;
    check_result(&player.inventory.get_slot(8), &Item::NETHERITE_HELMET)?;
    for item in [&Item::DIAMOND_HELMET, &Item::NETHERITE_HELMET] {
        assert_eq!(
            player.get_stat(StatisticCategory::Crafted, i32::from(item.id)),
            1
        );
    }
    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smithing_native_ui_trims_and_upgrades_once_on_2225_and_2259() -> Result<()> {
    check_bedrock(2225).await?;
    check_bedrock(2259).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smithing_bedrock_invalid_or_cancelled_actions_never_spend_any_input() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [player, java], client) = mixed_content_session(&root, "all").await;
    open_table(&player, &server)?;
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<SmithItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    let items = ingredients(helmet(), false);
    for (i, stack) in items.into_iter().enumerate() {
        let current = player
            .current_screen_handler
            .try_lock()
            .map_err(|_| "player locked")?
            .clone();
        let handler = current.try_lock().map_err(|_| "table locked")?;
        let smith = handler
            .as_any()
            .downcast_ref::<SmithingTableScreenHandler>()
            .ok_or("missing smith")?;
        smith.input_inventory.set_stack(i, stack);
        smith.update_output();
    }
    let before = table(&player)?;
    let mut partial = craft(&before, HELMET);
    partial.remove(1);
    let mut repeated = craft(&before, HELMET);
    repeated.push(Action::Consume {
        count: 1,
        source: slot(Name::SmithingTableInput, 51, before[1].uid.get()),
    });
    let mut overdraw = craft(&before, HELMET);
    overdraw[0] = Action::CraftRecipe {
        recipe_id: VarUInt(HELMET),
        repetitions: 2,
    };
    let mut missing = craft(&before, HELMET);
    let _ = missing.pop();
    let reject = |actions| -> Result<()> {
        send(&player, &client, actions, 1)?;
        assert!(player.inventory.get_slot(8).is_empty());
        for (a, b) in table(&player)?.iter().zip(&before) {
            assert!(a.are_equal(b));
        }
        Ok(())
    };
    for actions in [craft(&before, TRIM), partial, repeated, overdraw, missing] {
        reject(actions)?;
    }
    player
        .inventory
        .set_slot(8, ItemStack::new(1, &Item::STONE));
    send(&player, &client, craft(&before, HELMET), 1)?;
    assert_eq!(player.inventory.get_slot(8).item.id, Item::STONE.id);
    player.inventory.set_slot(8, ItemStack::EMPTY.clone());
    assert_eq!(gate.calls.load(Relaxed), 0);
    gate.action.store(1, Relaxed);
    reject(craft(&before, HELMET))?;
    gate.action.store(2, Relaxed);
    send(&player, &client, craft(&before, HELMET), 1)?;
    assert_eq!(gate.calls.load(Relaxed), 2);
    assert_eq!(table(&player)?.map(|s| s.item_count), [2, 1, 7, 1]);
    assert!(player.inventory.get_slot(8).is_empty());
    gate.action.store(0, Relaxed);
    send(&player, &client, craft(&table(&player)?, HELMET), 0)?;
    assert_eq!(gate.calls.load(Relaxed), 3);
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 0, 6, 0]);
    assert_eq!(
        player.inventory.get_slot(8).item.id,
        Item::NETHERITE_HELMET.id
    );
    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smithing_java_shift_click_rechecks_inputs_and_counts_the_actual_item() -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_viewer, player], client) = mixed_content_session(&root, "all").await;
    let window = open_table(&player, &server)?;
    let gate = Arc::new(Gate::default());
    server
        .plugin_manager
        .register::<SmithItemEvent, _>(gate.clone(), EventPriority::Normal, true);
    let shift = |slot| {
        player.on_slot_click(
            SClickSlot {
                sync_id: VarInt(i32::from(window)),
                revision: VarInt(0),
                slot,
                button: 0,
                mode: SlotActionType::QuickMove,
                length_of_array: VarInt(0),
                array_of_changed_slots: Vec::new(),
                carried_item: OptionalItemStackHash(None),
            },
            &server,
        );
    };
    let mut base = helmet();
    base.set_data_component(TrimImpl::new(TrimMaterial::Amethyst, TrimPattern::Spire));
    for (i, stack) in (0u8..).zip(ingredients(base, false)) {
        player.inventory.set_slot(usize::from(i), stack);
        shift(31 + i16::from(i));
    }
    check_result(&table(&player)?[3], &Item::NETHERITE_HELMET)?;
    gate.action.store(1, Relaxed);
    shift(3);
    assert_eq!(table(&player)?.map(|s| s.item_count), [2, 1, 2, 1]);
    gate.action.store(2, Relaxed);
    shift(3);
    assert_eq!(table(&player)?.map(|s| s.item_count), [2, 1, 7, 1]);
    assert!(player.inventory.get_slot(8).is_empty());
    gate.action.store(0, Relaxed);
    shift(3);
    assert_eq!(table(&player)?.map(|s| s.item_count), [1, 0, 6, 0]);
    check_result(&player.inventory.get_slot(8), &Item::NETHERITE_HELMET)?;
    assert_eq!(
        player.get_stat(
            StatisticCategory::Crafted,
            i32::from(Item::NETHERITE_HELMET.id)
        ),
        1
    );
    assert_eq!(gate.calls.load(Relaxed), 3);
    player.close_handled_screen();
    world.players.store(Arc::default());
    player.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

struct Disabled(&'static Item);
impl RecipeProvider for Disabled {
    fn item_enabled(&self, item: &Item) -> bool {
        item.id != self.0.id
    }
    fn get_dynamic_recipes(&self) -> Vec<DynamicRecipe> {
        Vec::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smithing_rejects_disabled_input_or_output_and_identical_trim() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (_server, world, [player, java], client) = mixed_content_session(&root, "none").await;
    for blocked in [
        &Item::NETHERITE_UPGRADE_SMITHING_TEMPLATE,
        &Item::DIAMOND_HELMET,
        &Item::NETHERITE_INGOT,
        &Item::NETHERITE_HELMET,
    ] {
        let menu = SmithingTableScreenHandler::new(
            1,
            &player.inventory,
            Some(Arc::new(Disabled(blocked))),
        );
        for (i, stack) in ingredients(helmet(), false).into_iter().enumerate() {
            if stack.item.id == blocked.id {
                assert!(!menu.get_behaviour().slots[i].can_insert(&stack));
            }
            menu.input_inventory.set_stack(i, stack);
        }
        menu.update_output();
        assert!(menu.output_inventory.get_stack(0).is_empty());
    }
    let menu = SmithingTableScreenHandler::new(1, &player.inventory, None);
    let mut base = helmet();
    base.set_data_component(TrimImpl::new(TrimMaterial::Amethyst, TrimPattern::Spire));
    for (i, stack) in ingredients(base, true).into_iter().enumerate() {
        menu.input_inventory.set_stack(i, stack);
    }
    menu.update_output();
    assert!(menu.output_inventory.get_stack(0).is_empty());
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

mod drop_result;

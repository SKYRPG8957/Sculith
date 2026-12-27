use super::{
    Action, HELMET, Name, Result, craft, helmet, ingredients, mixed_content_session, open_table,
    send, slot, table,
};
use crate::{
    entity::{item::ItemEntity, player::Player},
    plugin::{
        BoxFuture, EventHandler,
        api::events::{
            EventPriority, entity::entity_spawn::EntitySpawnEvent,
            player::player_drop_item::PlayerDropItemEvent,
        },
    },
    server::Server,
};
use sculith_data::{enchantment::Enchantment, item::Item, statistic::StatisticCategory};
use sculith_inventory::{
    inventory::Inventory, smithing_table_screen_handler::SmithingTableScreenHandler,
};
use sculith_protocol::{
    codec::{item_stack_seralizer::OptionalItemStackHash, var_int::VarInt},
    java::server::play::{SClickSlot, SlotActionType},
};
use std::sync::{
    Arc,
    atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
};

#[derive(Default)]
struct DropGate {
    drops: AtomicUsize,
    spawns: AtomicUsize,
    last_id: AtomicI32,
}

impl EventHandler<PlayerDropItemEvent> for DropGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerDropItemEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.drops.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for DropGate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.last_id.store(event.entity_id, Relaxed);
            if self.spawns.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

fn fill(player: &Player) -> Result<()> {
    let current = player
        .current_screen_handler
        .try_lock()
        .map_err(|_| "busy player")?
        .clone();
    let handler = current.try_lock().map_err(|_| "busy table")?;
    let smith = handler
        .as_any()
        .downcast_ref::<SmithingTableScreenHandler>()
        .ok_or("bad table")?;
    for (i, stack) in ingredients(helmet(), false).into_iter().enumerate() {
        smith.input_inventory.set_stack(i, stack);
    }
    smith.update_output();
    Ok(())
}

async fn check(bedrock: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [native, java], client) = mixed_content_session(&root, "all").await;
    let player = if bedrock { &native } else { &java };
    let window = open_table(player, &server)?;
    fill(player)?;
    let gate = Arc::new(DropGate::default());
    server.plugin_manager.register::<PlayerDropItemEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let output = i32::from(Item::NETHERITE_HELMET.id);
    for i in 0..3 {
        if bedrock {
            let mut actions = craft(&table(player)?, HELMET);
            *actions.last_mut().ok_or("missing output")? = Action::Drop {
                source: slot(Name::CreatedOutput, 50, -3),
                count: 1,
                randomly: false,
            };
            send(player, &client, actions, u8::from(i < 2))?;
        } else {
            player.on_slot_click(
                SClickSlot {
                    sync_id: VarInt(i32::from(window)),
                    revision: VarInt(0),
                    slot: 3,
                    button: 0,
                    mode: SlotActionType::Throw,
                    length_of_array: VarInt(0),
                    array_of_changed_slots: Vec::new(),
                    carried_item: OptionalItemStackHash(None),
                },
                &server,
            );
        }
        assert_eq!(gate.drops.load(Relaxed), i + 1);
        assert_eq!(gate.spawns.load(Relaxed), i);
        let actor = world.get_entity_by_id(gate.last_id.load(Relaxed));
        if i < 2 {
            assert_eq!(table(player)?.map(|s| s.item_count), [2, 1, 2, 1]);
            assert_eq!(player.get_stat(StatisticCategory::Crafted, output), 0);
            assert_eq!(player.get_stat(StatisticCategory::Dropped, output), 0);
            if i == 1 {
                assert!(actor.is_none());
            }
        } else {
            let actor = actor.ok_or("no drop")?;
            let item = actor
                .cast_any()
                .downcast_ref::<ItemEntity>()
                .ok_or("wrong actor")?;
            let stack = item
                .get_item_stack()
                .try_lock()
                .map_err(|_| "locked item")?;
            assert_eq!(stack.item.id, Item::NETHERITE_HELMET.id);
            assert_eq!(stack.item_count, 1);
            assert_eq!(stack.get_damage(), 31);
            assert_eq!(stack.get_enchantment_level(&Enchantment::PROTECTION), 3);
        }
    }
    assert_eq!(table(player)?.map(|s| s.item_count), [1, 0, 1, 0]);
    assert_eq!(player.get_stat(StatisticCategory::Crafted, output), 1);
    assert_eq!(player.get_stat(StatisticCategory::Dropped, output), 1);

    player.close_handled_screen();
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smithing_result_drop_waits_for_both_vetoes_before_charging_once() -> Result<()> {
    check(false).await?;
    check(true).await
}

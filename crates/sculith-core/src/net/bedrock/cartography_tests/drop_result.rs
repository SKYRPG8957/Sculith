use super::{
    Action, LOCK, Name, Result, SlotActionType, click, craft, load_java, map_id,
    mixed_content_session, new_map, open_table, place, send, slot, table, verify_result,
};
use crate::{
    entity::item::ItemEntity,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{
            EventPriority, entity::entity_spawn::EntitySpawnEvent,
            player::player_drop_item::PlayerDropItemEvent,
        },
    },
    server::Server,
};
use sculith_data::{item::Item, item_stack::ItemStack, statistic::StatisticCategory};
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

async fn check(bedrock: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [native, java], client) = mixed_content_session(&root, "all").await;
    let player = if bedrock { &native } else { &java };
    let window = open_table(player, &server)?;
    let map = new_map(player, &server, 1)?;
    let original = map_id(&map)?;
    let count = server.map_manager.maps.len();
    if bedrock {
        place(player, &client, [map, ItemStack::new(1, &Item::GLASS_PANE)])?;
    } else {
        load_java(player, &server, window, map, &Item::GLASS_PANE);
    }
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
    let output = i32::from(Item::FILLED_MAP.id);
    for i in 0..3 {
        if bedrock {
            let mut actions = craft(&table(player)?, LOCK);
            *actions.last_mut().ok_or("missing output")? = Action::Drop {
                source: slot(Name::CreatedOutput, 50, -3),
                count: 1,
                randomly: false,
            };
            send(player, &client, actions, u8::from(i < 2))?;
        } else {
            click(player, &server, window, 2, SlotActionType::Throw, 0);
        }
        assert_eq!(server.map_manager.maps.len(), count + usize::from(i == 2));
        assert_eq!(gate.drops.load(Relaxed), i + 1);
        assert_eq!(gate.spawns.load(Relaxed), i);
        let actor = world.get_entity_by_id(gate.last_id.load(Relaxed));
        if i < 2 {
            assert_eq!(table(player)?.map(|s| s.item_count), [1, 1, 1]);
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
            verify_result(&server, &stack, original, &Item::GLASS_PANE)?;
        }
    }
    assert!(table(player)?.iter().all(ItemStack::is_empty));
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
async fn cartography_drop_only_allocates_a_locked_map_after_both_vetoes() -> Result<()> {
    check(false).await?;
    check(true).await
}

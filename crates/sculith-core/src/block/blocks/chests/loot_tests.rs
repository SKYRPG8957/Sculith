use super::*;
use crate::{
    block::entities::hopper::HopperBlockEntity,
    data::datapack::loot_table_loader::parse_loot_table,
    net::bedrock::mixed_content_session,
    plugin::{
        EventHandler,
        api::events::{EventPriority, world::LootGenerateEvent},
    },
    server::Server,
};
use futures::future::BoxFuture;
use sculith_data::{item::Item, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Check = Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(10, 100, 11);
const EAST: BlockPos = BlockPos::new(11, 100, 11);
const END: &str = "minecraft:chests/end_city_treasure";

async fn session(run: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    let result = run(&server, &world, &players);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn pending(key: &str) -> NbtCompound {
    let mut data = NbtCompound::new();
    data.put_string("LootTable", key.to_owned());
    data.put_long("LootTableSeed", 618);
    data
}

fn chest(world: &Arc<World>, pos: BlockPos, kind: ChestType, key: &str) -> Arc<ChestBlockEntity> {
    let mut props = ChestLikeProperties::default(&Block::CHEST);
    props.facing = HorizontalFacing::North;
    props.r#type = kind;
    world.set_block_state(
        &pos,
        props.to_state_id(&Block::CHEST),
        BlockFlags::FORCE_STATE
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
    let actor = Arc::new(ChestBlockEntity::from_nbt(&pending(key), pos));
    world.add_block_entity(actor.clone());
    actor
}

fn install(server: &Server, key: &str) -> Check {
    let table = parse_loot_table(r#"{"pools":[{"entries":[{"type":"minecraft:item","name":"minecraft:diamond_sword","modifier":{"type":"minecraft:enchant_randomly","options":"minecraft:mending"}}]}]}"#).ok_or("table")?;
    server
        .datapack_manager
        .insert_loot_table(key.to_owned(), Arc::new(table));
    Ok(())
}

fn opened(server: &Server, world: &Arc<World>, player: &Arc<Player>) -> bool {
    server
        .block_registry
        .get_screen_handler_factory(world.get_block(&POS), player, &POS, server, world)
        .is_some_and(|factory| {
            factory
                .create_screen_handler(1, player.inventory(), player.as_ref())
                .is_some()
        })
}

fn swords(inv: &dyn Inventory) -> usize {
    (0..inv.size())
        .filter(|&slot| {
            let item = inv.get_stack(slot);
            item.item == &Item::DIAMOND_SWORD
                && item.get_enchantment_level(&sculith_data::Enchantment::MENDING) == 1
        })
        .count()
}

struct Watch<F> {
    calls: Arc<AtomicUsize>,
    action: F,
}

impl<F: Fn(usize, &mut LootGenerateEvent) + Send + Sync + 'static> EventHandler<LootGenerateEvent>
    for Watch<F>
{
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut LootGenerateEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            (self.action)(self.calls.fetch_add(1, Ordering::Relaxed), event);
        })
    }
}

fn watch(
    server: &Arc<Server>,
    action: impl Fn(usize, &mut LootGenerateEvent) + Send + Sync + 'static,
) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    server.plugin_manager.register::<LootGenerateEvent, _>(
        Arc::new(Watch {
            calls: calls.clone(),
            action,
        }),
        EventPriority::Normal,
        true,
    );
    calls
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loot_chest_veto_keeps_seed_reentry_is_blocked_and_retry_pays_once() -> Check {
    session(|server, world, players| {
        install(server, END)?;
        let actor = chest(world, POS, ChestType::Single, END);
        let reentry_checked = Arc::new(AtomicBool::new(false));
        let verified = reentry_checked.clone();
        let weak = Arc::downgrade(world);
        let calls = watch(server, move |i, event| {
            if i != 0 {
                return;
            }
            event.cancelled = true;
            let Some(world) = weak.upgrade() else { return };
            // Never hang on an implementation holding the actor lock in a callback.
            if actor.loot_table.try_lock().is_err() || actor.items.try_read().is_err() {
                return;
            }
            let Some(snapshot) = world.get_block_entity_nbt(&POS) else {
                return;
            };
            verified.store(
                snapshot.get_string("LootTable") == Some(END)
                    && event.loot_table == END
                    && HopperBlockEntity::get_container_at(&world, &POS).is_none(),
                Ordering::Relaxed,
            );
        });
        players[0].gamemode.store(GameMode::Spectator);
        assert!(!opened(server, world, &players[0]));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        players[0].gamemode.store(GameMode::Survival);
        assert!(!opened(server, world, &players[0]));
        assert!(reentry_checked.load(Ordering::Relaxed));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let cancelled = world.get_block_entity_nbt(&POS).ok_or("cancelled")?;
        assert_eq!(cancelled.get_long("LootTableSeed"), Some(618));
        let restored = Arc::new(ChestBlockEntity::from_nbt(&cancelled, POS));
        world.add_block_entity(restored.clone());
        restored.set_stack(0, ItemStack::new(3, &Item::GOLD_INGOT));
        assert!(opened(server, world, &players[1]));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(swords(restored.as_ref()), 1);
        assert!(
            restored
                .get_stack(0)
                .are_equal(&ItemStack::new(3, &Item::GOLD_INGOT))
        );
        let written = world.get_block_entity_nbt(&POS).ok_or("opened")?;
        assert!(written.get("LootTable").is_none());
        let after = Arc::new(ChestBlockEntity::from_nbt(&written, POS));
        world.add_block_entity(after.clone());
        assert!(opened(server, world, &players[0]));
        assert_eq!(swords(after.as_ref()), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loot_chest_rejects_a_stale_actor_after_plugin_replacement() -> Check {
    session(|server, world, players| {
        install(server, END)?;
        let actor = chest(world, POS, ChestType::Single, END);
        let replacement = Arc::new(ChestBlockEntity::new(POS));
        replacement.set_stack(1, ItemStack::new(4, &Item::COAL));
        let new = replacement.clone();
        let weak = Arc::downgrade(world);
        let calls = watch(server, move |_, _| {
            if let Some(world) = weak.upgrade() {
                world.add_block_entity(new.clone());
            }
        });
        assert!(!opened(server, world, &players[1]));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(actor.has_loot_table());
        assert_eq!(swords(actor.as_ref()), 0);
        assert_eq!(swords(replacement.as_ref()), 0);
        assert!(
            replacement
                .get_stack(1)
                .are_equal(&ItemStack::new(4, &Item::COAL))
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loot_chest_both_halves_commit_together_when_hopper_retries() -> Check {
    session(|server, world, players| {
        install(server, END)?;
        let west = chest(world, POS, ChestType::Left, END);
        let east = chest(world, EAST, ChestType::Right, END);
        let calls = watch(server, |i, event| event.cancelled = i == 1);
        assert!(HopperBlockEntity::get_container_at(world, &POS).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(west.has_loot_table() && east.has_loot_table());
        assert_eq!(swords(west.as_ref()) + swords(east.as_ref()), 0);
        let inventory = HopperBlockEntity::get_container_at(world, &EAST).ok_or("double chest")?;
        assert_eq!(inventory.size(), 54);
        assert_eq!(swords(inventory.as_ref()), 2);
        assert!(!west.has_loot_table() && !east.has_loot_table());
        assert!(opened(server, world, &players[0]));
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loot_chest_missing_table_can_be_recovered_by_a_plugin_redirect() -> Check {
    session(|server, world, players| {
        world.set_block_state(
            &POS,
            Block::TRAPPED_CHEST.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let trap = Arc::new(TrappedChestBlockEntity::from_nbt(
            &pending("example:deferred"),
            POS,
        ));
        world.add_block_entity(trap.clone());
        assert!(!opened(server, world, &players[0]));
        assert!(trap.has_loot_table());
        install(server, "example:replacement")?;
        let calls = watch(server, |_, event| {
            event.loot_table = "example:replacement".to_owned();
        });
        assert!(opened(server, world, &players[0]));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(swords(trap.as_ref()), 1);
        Ok(())
    })
    .await
}

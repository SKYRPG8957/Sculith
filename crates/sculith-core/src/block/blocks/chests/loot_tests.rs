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

const TRAP: &str = "minecraft:chests/jungle_temple_dispenser";
const TRAP_SEED: i64 = -3_153_581_032_646_948_788;

// Use the same saved seed for both the built-in and reloaded table paths.
fn check_container(key: &str, seed: i64, size: usize, expected: &[(usize, &Item, u8)]) -> Check {
    use crate::world::loot::{
        DynamicLootTable, LootContextParameters, LootTableHandle, fill_chest_inventory,
        fill_chest_inventory_handle,
    };
    let table = sculith_data::loot_table::get_loot_table(key).ok_or("missing loot table")?;
    let dynamic = LootTableHandle::Dynamic(DynamicLootTable::from(table).into());
    let built_in: Arc<dyn Inventory> = Arc::new(sculith_inventory::SimpleInventory::new(size));
    let reloaded: Arc<dyn Inventory> = Arc::new(sculith_inventory::SimpleInventory::new(size));
    fill_chest_inventory(&built_in, table, seed);
    fill_chest_inventory_handle(&reloaded, &dynamic, seed, &LootContextParameters::default());
    for inventory in [built_in, reloaded] {
        let actual: Vec<_> = (0..size)
            .filter_map(|slot| {
                let stack = inventory.get_stack(slot);
                (!stack.is_empty()).then_some((slot, stack.item, stack.item_count))
            })
            .collect();
        assert_eq!(actual, expected, "{key}, seed {seed}");
    }
    Ok(())
}

#[test]
fn jungle_dispenser_seeds_preserve_arrow_counts_and_slots() -> Check {
    // Seed zero, dispensers at (131, 68, 1117) and (137, 68, 1115).
    let arrow = &Item::ARROW;
    check_container(
        TRAP,
        -9_005_282_505_029_675_408,
        9,
        &[
            (0, arrow, 1),
            (1, arrow, 1),
            (2, arrow, 2),
            (7, arrow, 1),
            (8, arrow, 1),
        ],
    )?;
    check_container(
        TRAP,
        TRAP_SEED,
        9,
        &[
            (0, arrow, 1),
            (2, arrow, 1),
            (3, arrow, 2),
            (4, arrow, 2),
            (7, arrow, 1),
            (8, arrow, 2),
        ],
    )
}

#[test]
fn shipwreck_treasure_preserves_split_order_across_item_types() -> Check {
    // Seed zero, treasure chest at (-1525, 48, -1011).
    check_container(
        "minecraft:chests/shipwreck_treasure",
        -1_595_759_088_717_842_768,
        27,
        &[
            (3, &Item::DIAMOND, 1),
            (4, &Item::IRON_INGOT, 3),
            (5, &Item::LAPIS_LAZULI, 1),
            (7, &Item::IRON_NUGGET, 2),
            (13, &Item::IRON_NUGGET, 2),
            (14, &Item::LAPIS_LAZULI, 1),
            (15, &Item::EMERALD, 1),
            (17, &Item::COPPER_NAUTILUS_ARMOR, 1),
            (18, &Item::IRON_INGOT, 1),
            (22, &Item::LAPIS_LAZULI, 1),
        ],
    )
}

fn trap(world: &Arc<World>) -> Arc<crate::block::entities::dispenser::DispenserBlockEntity> {
    use crate::block::entities::dispenser::DispenserBlockEntity;

    world.set_block_state(
        &POS,
        Block::DISPENSER.default_state.id,
        BlockFlags::FORCE_STATE | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
    );
    let mut data = pending(TRAP);
    data.put_long("LootTableSeed", TRAP_SEED);
    let actor = Arc::new(DispenserBlockEntity::from_nbt(&data, POS));
    world.add_block_entity(actor.clone());
    actor
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jungle_dispenser_rolls_at_first_pulse_and_keeps_unfired_arrows() -> Check {
    use crate::block::{
        OnScheduledTickArgs, blocks::redstone::dispenser::DispenserBlock,
        entities::dispenser::DispenserBlockEntity,
    };
    use sculith_data::entity::EntityType;

    session(|server, world, players| {
        let original = trap(world);
        let snapshot = world.get_block_entity_nbt(&POS).ok_or("missing trap")?;
        assert_eq!(snapshot.get_string("LootTable"), Some(TRAP));
        assert_eq!(snapshot.get_long("LootTableSeed"), Some(TRAP_SEED));
        assert!(snapshot.get_list("Items").is_none());
        assert!(original.is_empty());

        let restored = Arc::new(DispenserBlockEntity::from_nbt(&snapshot, POS));
        world.add_block_entity(restored.clone());
        let calls = watch(server, |_, _| {});
        let shoot = || {
            DispenserBlock.on_scheduled_tick(OnScheduledTickArgs {
                world,
                block: &Block::DISPENSER,
                position: &POS,
            });
        };
        let arrows = || {
            world
                .entities
                .load()
                .iter()
                .filter(|actor| actor.get_entity().entity_type == &EntityType::ARROW)
                .count()
        };

        shoot();
        assert_eq!(arrows(), 1);
        assert!(!restored.has_loot_table());
        let remaining = restored.count(&Item::ARROW);
        assert_eq!(remaining, 8);
        let saved = world
            .get_block_entity_nbt(&POS)
            .ok_or("missing trap after pulse")?;
        assert!(saved.get_string("LootTable").is_none());
        assert!(saved.get_long("LootTableSeed").is_none());
        let loaded = Arc::new(DispenserBlockEntity::from_nbt(&saved, POS));
        world.add_block_entity(loaded.clone());
        assert_eq!(loaded.count(&Item::ARROW), remaining);
        assert!(opened(server, world, &players[0]));
        assert!(opened(server, world, &players[1]));
        shoot();
        assert_eq!(arrows(), 2);
        assert_eq!(loaded.count(&Item::ARROW), remaining - 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispenser_loot_veto_keeps_the_seed_until_a_hopper_retries() -> Check {
    session(|server, world, players| {
        let actor = trap(world);
        let calls = watch(server, |i, event| event.cancelled = i == 0);
        players[0].gamemode.store(GameMode::Spectator);
        assert!(!opened(server, world, &players[0]));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!opened(server, world, &players[1]));
        let pending = world
            .get_block_entity_nbt(&POS)
            .ok_or("missing dispenser")?;
        assert_eq!(pending.get_long("LootTableSeed"), Some(TRAP_SEED));
        assert!(actor.has_loot_table());
        let inventory = HopperBlockEntity::get_container_at(world, &POS).ok_or("hopper access")?;
        let count = inventory.count(&Item::ARROW);
        assert_eq!(count, 9);
        assert!(!actor.has_loot_table());
        players[0].gamemode.store(GameMode::Survival);
        assert!(opened(server, world, &players[0]));
        assert_eq!(actor.count(&Item::ARROW), count);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        Ok(())
    })
    .await
}

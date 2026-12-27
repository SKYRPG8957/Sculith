use super::{PiglinAi, PiglinEntity};
use crate::{
    entity::{Entity, EntityBase, mob::Mob, player::Player, r#type::load_entity},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{entity_spawn::EntitySpawnEvent, piglin_barter::PiglinBarterEvent},
    },
    server::Server,
    world::World,
};
use sculith_data::{entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{GameMode, Hand, math::vector3::Vector3};
use std::sync::{
    Arc, PoisonError, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(10.5, 100.0, 10.5);

fn trader(world: &Arc<World>) -> Arc<PiglinEntity> {
    let target = PiglinEntity::new(Entity::new(world.clone(), POS, &EntityType::PIGLIN));
    assert!(world.spawn_entity(target.clone()));
    target
}

// Use the same native hand callback, fallback and hand write-back as both clients.
fn offer(piglin: &PiglinEntity, player: &Arc<Player>, mut hand: Hand) -> bool {
    let mut stack = player.inventory.get_stack_in_hand(hand);
    let accepted = piglin
        .interact_with_hand(player, &mut stack, hand)
        .unwrap_or_else(|| {
            hand = Hand::Right;
            stack = player.inventory.held_item();
            crate::entity::EntityBase::interact(piglin, player, &mut stack)
        });
    player.inventory.set_stack_in_hand(hand, stack);
    accepted
}

fn gold(player: &Player) -> usize {
    let count = |item: &ItemStack| {
        if item.item == &Item::GOLD_INGOT {
            usize::from(item.item_count)
        } else {
            0
        }
    };
    let off = count(&player.inventory.off_hand_item());
    off + player
        .inventory
        .main_inventory
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(count)
        .sum::<usize>()
}

fn drops(world: &World) -> Vec<(&'static Item, u8)> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|actor| {
            let stack = actor
                .get_item_entity()?
                .get_item_stack()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Some((stack.item, stack.item_count))
        })
        .collect()
}

fn finish(piglin: &PiglinEntity) {
    piglin.admire_timer.store(1, Relaxed);
    piglin.custom_server_ai_step(piglin);
}

#[derive(Default)]
struct Hooks {
    calls: AtomicUsize,
    cancel: AtomicBool,
    block_all: AtomicBool,
    spawns: AtomicUsize,
    block_second: AtomicBool,
    other: Option<(Weak<PiglinEntity>, Weak<Player>)>,
}

impl Hooks {
    fn register(self: &Arc<Self>, server: &Server) {
        server.plugin_manager.register::<PiglinBarterEvent, _>(
            self.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            self.clone(),
            EventPriority::Normal,
            true,
        );
    }
}

impl EventHandler<PiglinBarterEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PiglinBarterEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.input_item.item, &Item::GOLD_INGOT);
            assert_eq!(event.input_item.item_count, 1);
            let n = self.calls.fetch_add(1, Relaxed);
            if n == 0
                && let Some((target, other)) = &self.other
                && let (Some(piglin), Some(second)) = (target.upgrade(), other.upgrade())
            {
                assert!(!offer(&piglin, &second, Hand::Right));
                piglin.stop_holding_off_hand_item(true);
            }
            event.outcome = vec![
                ItemStack::new(2, &Item::OBSIDIAN),
                ItemStack::new(3, &Item::ENDER_PEARL),
            ];
            event.cancelled = self.cancel.load(Relaxed);
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Hooks {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::ITEM.id.to_string() {
                let n = self.spawns.fetch_add(1, Relaxed);
                event.cancelled =
                    self.block_all.load(Relaxed) || (n == 1 && self.block_second.load(Relaxed));
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn barter_uses_exactly_one_click_hand_and_pays_once_even_during_reentry() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "mob_piglin").await;
    let target = trader(&world);
    let hook = Arc::new(Hooks {
        other: Some((Arc::downgrade(&target), Arc::downgrade(&bedrock))),
        ..Hooks::default()
    });
    hook.register(&server);
    bedrock.gamemode.store(GameMode::Survival);
    java.gamemode.store(GameMode::Survival);
    bedrock
        .inventory
        .set_held_item(ItemStack::new(3, &Item::GOLD_INGOT));
    java.inventory
        .set_held_item(ItemStack::new(1, &Item::STRING));
    java.inventory
        .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::GOLD_INGOT));
    let mut stale = java.inventory.off_hand_item();
    java.inventory
        .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::GOLD_INGOT));
    assert_eq!(
        target.interact_with_hand(&java, &mut stale, Hand::Left),
        Some(false)
    );
    assert_eq!(stale.uid, java.inventory.off_hand_item().uid);
    assert!(offer(&target, &java, Hand::Left));
    assert!(!offer(&target, &bedrock, Hand::Right));
    assert_eq!((gold(&java), gold(&bedrock)), (1, 3));
    assert_eq!(java.inventory.held_item().item, &Item::STRING);
    assert_eq!(target.off_hand_item().item, &Item::GOLD_INGOT);
    assert_eq!(target.off_hand_item().item_count, 1);
    for _ in 1..PiglinAi::ADMIRE_DURATION {
        target.custom_server_ai_step(target.as_ref());
    }
    assert!(drops(&world).is_empty());
    assert_eq!(hook.calls.load(Relaxed), 0);
    target.custom_server_ai_step(target.as_ref());
    target.custom_server_ai_step(target.as_ref());
    assert_eq!(hook.calls.load(Relaxed), 1);
    assert!(target.off_hand_item().is_empty());
    assert_eq!((gold(&java), gold(&bedrock)), (1, 3));
    let paid = drops(&world);
    assert_eq!(paid.len(), 2);
    assert!(paid.contains(&(&Item::OBSIDIAN, 2)) && paid.contains(&(&Item::ENDER_PEARL, 3)));
    assert!(offer(&target, &bedrock, Hand::Right));
    assert_eq!((gold(&java), gold(&bedrock)), (1, 2));
    finish(&target);
    assert_eq!(hook.calls.load(Relaxed), 2);
    assert_eq!(drops(&world).len(), 4);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn barter_rejects_partial_drops_and_returns_gold_only_to_the_payer() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let target = trader(&world);
    let hook = Arc::new(Hooks::default());
    hook.register(&server);
    bedrock.gamemode.store(GameMode::Survival);
    java.gamemode.store(GameMode::Survival);
    bedrock
        .inventory
        .set_held_item(ItemStack::new(2, &Item::GOLD_INGOT));
    java.inventory
        .set_stack_in_hand(Hand::Left, ItemStack::new(1, &Item::GOLD_INGOT));
    target.set_baby(true);
    assert!(!offer(&target, &bedrock, Hand::Right));
    target.set_baby(false);
    assert_eq!(gold(&bedrock), 2);
    hook.block_second.store(true, Relaxed);
    assert!(offer(&target, &bedrock, Hand::Right));
    assert_eq!(gold(&bedrock), 1);
    finish(&target);
    assert_eq!(hook.spawns.load(Relaxed), 2);
    assert!(drops(&world).is_empty());
    assert!(target.off_hand_item().is_empty());
    assert_eq!((gold(&bedrock), gold(&java)), (2, 1));
    hook.cancel.store(true, Relaxed);
    assert!(offer(&target, &java, Hand::Left));
    assert_eq!(gold(&java), 0);
    finish(&target);
    assert_eq!((gold(&bedrock), gold(&java)), (2, 1));
    bedrock.gamemode.store(GameMode::Creative);
    assert!(offer(&target, &bedrock, Hand::Right));
    assert_eq!(gold(&bedrock), 2);
    finish(&target);
    assert_eq!(gold(&bedrock), 2);
    assert!(target.off_hand_item().is_empty());
    assert!(drops(&world).is_empty());
    assert_eq!(hook.calls.load(Relaxed), 3);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpaid_barter_survives_restart_without_rerolling_or_losing_the_coin() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, _], client) = mixed_content_session(&dir, "mob_piglin").await;
    let target = trader(&world);
    let hook = Arc::new(Hooks::default());
    hook.register(&server);
    hook.cancel.store(true, Relaxed);
    hook.block_all.store(true, Relaxed);
    bedrock.gamemode.store(GameMode::Survival);
    bedrock
        .inventory
        .set_held_item(ItemStack::new(1, &Item::GOLD_INGOT));
    assert!(offer(&target, &bedrock, Hand::Right));
    assert_eq!(gold(&bedrock), 0);
    for slot in bedrock
        .inventory
        .main_inventory
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .iter_mut()
    {
        *slot = ItemStack::new(64, &Item::STRING);
    }
    bedrock
        .inventory
        .set_stack_in_hand(Hand::Left, ItemStack::new(64, &Item::STRING));
    finish(&target);
    assert_eq!(hook.calls.load(Relaxed), 1);
    assert!(drops(&world).is_empty());
    assert_eq!(target.off_hand_item().item, &Item::GOLD_INGOT);
    let mut saved = NbtCompound::new();
    target.write_nbt(&mut saved);
    world.remove_entity(target.as_ref());
    let loaded = load_entity(&EntityType::PIGLIN, POS, &saved, &world);
    assert!(world.spawn_entity(loaded.clone()));
    let restored = loaded
        .cast_any()
        .downcast_ref::<PiglinEntity>()
        .ok_or("wrong actor")?;
    assert_eq!(restored.off_hand_item().item, &Item::GOLD_INGOT);
    hook.block_all.store(false, Relaxed);
    hook.cancel.store(false, Relaxed);
    finish(restored);
    assert_eq!(hook.calls.load(Relaxed), 1);
    assert!(restored.off_hand_item().is_empty());
    assert_eq!(drops(&world), [(&Item::GOLD_INGOT, 1)]);
    assert_eq!(gold(&bedrock), 0);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_barter_uses_the_native_loot_table_and_keeps_default_pickup_delay() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_content_session(&dir, "all").await;
    let target = trader(&world);
    java.gamemode.store(GameMode::Survival);
    java.inventory
        .set_held_item(ItemStack::new(2, &Item::GOLD_INGOT));
    java.inventory
        .set_stack_in_hand(Hand::Left, ItemStack::EMPTY.clone());
    assert!(!offer(&target, &java, Hand::Left));
    assert_eq!(gold(&java), 2);
    assert!(offer(&target, &java, Hand::Right));
    assert_eq!(gold(&java), 1);
    let mut saved = NbtCompound::new();
    target.write_nbt(&mut saved);
    world.remove_entity(target.as_ref());
    let loaded = load_entity(&EntityType::PIGLIN, POS, &saved, &world);
    assert!(world.spawn_entity(loaded.clone()));
    let restored = loaded
        .cast_any()
        .downcast_ref::<PiglinEntity>()
        .ok_or("wrong actor")?;
    assert_eq!(
        restored.admire_timer.load(Relaxed),
        PiglinAi::ADMIRE_DURATION
    );
    finish(restored);
    let paid = drops(&world);
    assert_eq!(paid.len(), 1);
    assert!(paid[0].0 != &Item::GOLD_INGOT && paid[0].1 > 0);
    assert!(
        world
            .entities
            .load()
            .iter()
            .filter_map(|entity| entity.get_item_entity())
            .all(|item| item.get_pickup_delay()
                == crate::entity::item::ItemEntity::DEFAULT_PICKUP_DELAY)
    );
    assert!(restored.off_hand_item().is_empty());
    assert_eq!(gold(&java), 1);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

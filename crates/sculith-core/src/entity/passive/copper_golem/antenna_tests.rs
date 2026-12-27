use super::*;
use crate::{
    entity::{
        ai::goal::{Goal, offer_flower::OfferFlowerGoal},
        passive::iron_golem::IronGolemEntity,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
            player::player_shear_entity::PlayerShearEntityEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::statistic::StatisticCategory;
use sculith_util::{GameMode, Hand, math::vector3::Vector3};
use std::sync::{PoisonError, atomic::AtomicU8};

type Check = Result<(), Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(9.5, 100.0, 10.5);

pub(super) async fn run(
    modules: &str,
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2], &Arc<CopperGolemEntity>) -> Check,
) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, modules).await;
    let target = CopperGolemEntity::new(Entity::new(world.clone(), POS, &EntityType::COPPER_GOLEM));
    assert!(world.spawn_entity(target.clone()));
    for player in &players {
        player.gamemode.store(GameMode::Survival);
        player.inventory.set_selected_slot(4);
    }
    let result = check(&server, &world, &players, &target);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

// Drive a genuine completed iron golem offer without waiting for its random start roll.
fn offer(world: &Arc<World>, target: &CopperGolemEntity) {
    let iron = IronGolemEntity::new(Entity::new(world.clone(), POS, &EntityType::IRON_GOLEM));
    assert!(world.spawn_entity(iron.clone()));
    let mut goal = OfferFlowerGoal::new();
    goal.target_entity_id = Some(target.get_entity().entity_id);
    goal.start(iron.as_ref());
    while goal.tick > 0 {
        goal.tick(iron.as_ref());
    }
    goal.stop(iron.as_ref());
    assert!(goal.target_entity_id.is_none());
}

fn slot(target: &CopperGolemEntity, slot: &EquipmentSlot) -> ItemStack {
    target
        .mob_entity
        .living_entity
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(slot)
}

fn drops(world: &World) -> Vec<(ItemStack, Vector3<f64>)> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|entity| {
            let item = entity.get_item_entity()?;
            let stack = item
                .get_item_stack()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Some((stack.clone(), item.get_entity().pos.load()))
        })
        .collect()
}

// Packet handlers write the supplied stack back after the native interaction.
fn use_hand(target: &CopperGolemEntity, player: &Arc<Player>, hand: Hand) -> bool {
    let mut stack = player.inventory.get_stack_in_hand(hand);
    let result = target.interact_with_hand(player, &mut stack, hand);
    player.inventory.set_stack_in_hand(hand, stack);
    result == Some(true)
}

fn uses(player: &Player, item: &Item) -> i32 {
    player.get_stat(StatisticCategory::Used, i32::from(item.id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_antenna_real_offer_and_offhand_shearing_preserve_the_cargo() -> Check {
    run("all", |_, world, [_, java], target| {
        let cargo = ItemStack::new(11, &Item::EMERALD);
        target
            .mob_entity
            .set_item_slot(&EquipmentSlot::MAIN_HAND, cargo.clone());
        java.inventory
            .set_held_item(ItemStack::new(2, &Item::POPPY));
        assert!(!use_hand(target, java, Hand::Right));
        assert!(!target.ready_for_shearing());
        offer(world, target);
        assert!(target.ready_for_shearing());
        let flower = slot(target, &EQUIPMENT_SLOT_ANTENNA);
        offer(world, target);
        assert_eq!(flower.uid, slot(target, &EQUIPMENT_SLOT_ANTENNA).uid);
        let mut shears = ItemStack::new(1, &Item::SHEARS);
        shears.set_damage(shears.get_max_damage().ok_or("durability")? - 1);
        java.inventory.set_stack_in_hand(Hand::Left, shears);
        assert!(use_hand(target, java, Hand::Left));
        assert!(java.inventory.off_hand_item().is_empty());
        assert_eq!(java.inventory.held_item().item_count, 2);
        assert_eq!(uses(java, &Item::SHEARS), 1);
        assert_eq!(
            java.get_stat(StatisticCategory::Broken, i32::from(Item::SHEARS.id)),
            1
        );
        assert!(!target.ready_for_shearing());
        assert!(cargo.are_equal(&slot(target, &EquipmentSlot::MAIN_HAND)));
        let items = drops(world);
        assert_eq!(items.len(), 1);
        assert!(flower.are_equal(&items[0].0));
        assert_eq!(items[0].1.y, POS.y + 1.5);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_antenna_inactive_gifts_and_equipment_cannot_enter_a_partial_pack() -> Check {
    run(
        "entity.copper_golem,entity.iron_golem",
        |server, world, [bedrock, _], target| {
            assert!(!server.content.item(&Item::POPPY));
            offer(world, target);
            assert!(!target.ready_for_shearing());
            let cargo = ItemStack::new(2, &Item::POPPY);
            target
                .mob_entity
                .set_item_slot(&EquipmentSlot::MAIN_HAND, cargo.clone());
            bedrock.inventory.set_held_item(ItemStack::EMPTY.clone());
            assert!(!use_hand(target, bedrock, Hand::Right));
            assert!(slot(target, &EquipmentSlot::MAIN_HAND).are_equal(&cargo));
            assert!(drops(world).is_empty());
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_antenna_wax_scrape_and_tool_stats_follow_the_actual_hand() -> Check {
    run("all", |_, _, [bedrock, java], target| {
        target.set_weather_state(WeatherState::Weathered);
        let comb = ItemStack::new(3, &Item::HONEYCOMB);
        java.inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_AXE));
        java.inventory.set_stack_in_hand(Hand::Left, comb);
        assert!(use_hand(target, java, Hand::Left));
        assert!(!use_hand(target, java, Hand::Left));
        assert_eq!(java.inventory.off_hand_item().item_count, 2);
        assert_eq!(java.inventory.held_item().get_damage(), 0);
        assert_eq!(uses(java, &Item::HONEYCOMB), 1);
        assert_eq!(target.next_weathering_tick.load(Ordering::Relaxed), -2);
        bedrock
            .inventory
            .set_held_item(ItemStack::new(1, &Item::IRON_AXE));
        for state in [
            WeatherState::Weathered,
            WeatherState::Exposed,
            WeatherState::Unaffected,
        ] {
            assert!(use_hand(target, bedrock, Hand::Right));
            assert_eq!(target.get_weather_state(), state);
            assert_eq!(target.next_weathering_tick.load(Ordering::Relaxed), -1);
        }
        assert!(!use_hand(target, bedrock, Hand::Right));
        assert_eq!(bedrock.inventory.held_item().get_damage(), 3);
        assert_eq!(uses(bedrock, &Item::IRON_AXE), 3);
        java.gamemode.store(GameMode::Creative);
        assert!(use_hand(target, java, Hand::Left));
        assert!(use_hand(target, java, Hand::Right));
        assert_eq!(java.inventory.off_hand_item().item_count, 2);
        assert_eq!(java.inventory.held_item().get_damage(), 0);
        java.gamemode.store(GameMode::Spectator);
        assert!(!use_hand(target, java, Hand::Left));
        assert_eq!(target.next_weathering_tick.load(Ordering::Relaxed), -1);
        Ok(())
    })
    .await
}

#[derive(Default)]
struct Gate {
    stage: AtomicU8,
    hand: AtomicU8,
    target: Weak<CopperGolemEntity>,
}
impl EventHandler<PlayerShearEntityEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerShearEntityEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.hand.store(event.hand, Ordering::Relaxed);
            match self.stage.load(Ordering::Relaxed) {
                1 => event.cancelled = true,
                4 => event
                    .player
                    .inventory
                    .set_stack_in_hand(Hand::Left, ItemStack::new(2, &Item::STONE)),
                _ => (),
            }
        })
    }
}

impl EventHandler<ItemSpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.stage.load(Ordering::Relaxed) == 2 {
                event.cancelled = true;
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::ITEM.id.to_string() {
                return;
            }
            match self.stage.load(Ordering::Relaxed) {
                3 => event.cancelled = true,
                5 => {
                    if let Some(target) = self.target.upgrade() {
                        target.mob_entity.set_item_slot(
                            &EQUIPMENT_SLOT_ANTENNA,
                            ItemStack::new(1, &Item::POPPY),
                        );
                    }
                }
                _ => (),
            }
        })
    }
}

fn gate(server: &Arc<Server>, target: &Arc<CopperGolemEntity>) -> Arc<Gate> {
    let gate = Arc::new(Gate {
        target: Arc::downgrade(target),
        ..Gate::default()
    });
    server.plugin_manager.register::<PlayerShearEntityEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server
        .plugin_manager
        .register::<ItemSpawnEvent, _>(gate.clone(), EventPriority::Normal, true);
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    gate
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_antenna_veto_or_replaced_hand_or_flower_aborts_without_consuming() -> Check {
    run("all", |server, world, [_, java], target| {
        offer(world, target);
        let hooks = gate(server, target);
        let shears = ItemStack::new(1, &Item::SHEARS);
        java.inventory.set_stack_in_hand(Hand::Left, shears.clone());
        for stage in [1, 2, 3, 5, 4] {
            let old = slot(target, &EQUIPMENT_SLOT_ANTENNA);
            hooks.stage.store(stage, Ordering::Relaxed);
            assert!(!use_hand(target, java, Hand::Left));
            assert_eq!(hooks.hand.load(Ordering::Relaxed), 1);
            assert!(target.ready_for_shearing());
            assert_eq!(
                old.uid != slot(target, &EQUIPMENT_SLOT_ANTENNA).uid,
                stage == 5
            );
            assert_eq!(uses(java, &Item::SHEARS), 0);
            assert!(drops(world).is_empty());
            if stage != 4 {
                assert!(java.inventory.off_hand_item().are_equal(&shears));
            }
        }
        assert_eq!(java.inventory.off_hand_item().item, &Item::STONE);
        assert_eq!(java.inventory.off_hand_item().item_count, 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_antenna_empty_hand_releases_cargo_once_after_drop_approval() -> Check {
    run("all", |server, world, [bedrock, _], target| {
        let mut cargo = ItemStack::new(16, &Item::EMERALD);
        cargo.set_custom_name("shipment".into());
        target
            .mob_entity
            .set_item_slot(&EquipmentSlot::MAIN_HAND, cargo.clone());
        bedrock.inventory.set_held_item(ItemStack::EMPTY.clone());
        let hooks = gate(server, target);
        for stage in [2, 3] {
            hooks.stage.store(stage, Ordering::Relaxed);
            assert!(!use_hand(target, bedrock, Hand::Right));
            assert!(slot(target, &EquipmentSlot::MAIN_HAND).are_equal(&cargo));
            assert!(drops(world).is_empty());
        }
        hooks.stage.store(0, Ordering::Relaxed);
        assert!(use_hand(target, bedrock, Hand::Right));
        assert!(!use_hand(target, bedrock, Hand::Right));
        assert!(slot(target, &EquipmentSlot::MAIN_HAND).is_empty());
        let items = drops(world);
        assert_eq!(items.len(), 1);
        assert!(items[0].0.are_equal(&cargo));
        assert_eq!(items[0].1.y, target.get_entity().get_eye_y() - 0.3);
        Ok(())
    })
    .await
}

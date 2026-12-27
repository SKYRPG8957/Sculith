use super::{
    ReputationEventType, VillagerData, VillagerEntity, VillagerProfession, VillagerType,
    ZombieVillagerEntity,
};
use crate::{
    entity::{Entity, EntityBase, mob::Mob, r#type::load_entity},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{entity_spawn::EntitySpawnEvent, item_spawn::ItemSpawnEvent},
    },
    server::Server,
    world::World,
};
use sculith_data::{
    data_component_impl::EquipmentSlot, effect::StatusEffect, entity::EntityType, item::Item,
    item_stack::ItemStack, potion::Effect,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::client::set_actor_data::{MetadataValue, entity_data_flag, entity_data_key},
    java::client::play::MerchantOffer,
};
use sculith_util::{GameMode, Hand, math::vector3::Vector3};
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(10.5, 100.0, 10.5);

fn zombie(world: &Arc<World>) -> Arc<ZombieVillagerEntity> {
    ZombieVillagerEntity::new(Entity::new(
        world.clone(),
        POS,
        &EntityType::ZOMBIE_VILLAGER,
    ))
}

fn weaken(target: &ZombieVillagerEntity) {
    target.get_mob_entity().living_entity.add_effect(Effect {
        effect_type: &StatusEffect::WEAKNESS,
        duration: 200,
        amplifier: 0,
        ambient: false,
        show_particles: true,
        show_icon: true,
        blend: false,
    });
}

fn trade_data() -> MerchantOffer {
    MerchantOffer {
        base_cost_a: ItemStack::new(12, &Item::EMERALD).into(),
        cost_b: Some(ItemStack::new(1, &Item::BOOK).into()),
        output: ItemStack::new(1, &Item::NAME_TAG).into(),
        reward_exp: true,
        uses: 5,
        max_uses: 9,
        xp: 15,
        special_price: -1,
        price_multiplier: 0.05,
        demand: 7,
    }
}

struct Gate {
    source: AtomicI32,
    attempts: AtomicUsize,
    drops: AtomicUsize,
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::VILLAGER.id.to_string() {
                return;
            }
            let Some(source) = event.world.get_entity_by_id(self.source.load(Relaxed)) else {
                return;
            };
            match self.attempts.fetch_add(1, Relaxed) {
                0 => event.cancelled = true,
                1 => {
                    if let Some(mob) = source.get_mob() {
                        // A nested tick during the approval must not produce another villager.
                        mob.mob_tick(source.as_ref());
                    }
                }
                2 => event.world.remove_entity(source.as_ref()),
                _ => {}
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
            self.drops.fetch_add(1, Relaxed);
            event.cancelled = event.item_name == "shield";
        })
    }
}

fn villagers(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|a| a.get_entity().entity_type == &EntityType::VILLAGER)
        .cloned()
        .collect()
}

fn retry_cure_after_veto(
    server: &Server,
    world: &World,
    loaded: &dyn EntityBase,
    original: &NbtCompound,
    saved: &NbtCompound,
) -> std::result::Result<Arc<Gate>, Box<dyn std::error::Error>> {
    let mob = loaded.get_mob().ok_or("not a mob")?;
    let equipment = mob.get_mob_entity();
    equipment.set_item_slot_and_drop_when_killed(
        &EquipmentSlot::MAIN_HAND,
        ItemStack::new(1, &Item::IRON_SWORD),
    );
    equipment.set_item_slot_and_drop_when_killed(
        &EquipmentSlot::OFF_HAND,
        ItemStack::new(1, &Item::SHIELD),
    );
    let gate = Arc::new(Gate {
        source: AtomicI32::new(loaded.get_entity().entity_id),
        attempts: AtomicUsize::new(0),
        drops: AtomicUsize::new(0),
    });
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server
        .plugin_manager
        .register::<ItemSpawnEvent, _>(gate.clone(), EventPriority::Normal, true);
    mob.mob_tick(loaded);
    assert_eq!(gate.attempts.load(Relaxed), 1);
    assert!(!loaded.get_entity().is_removed());
    assert!(villagers(world).is_empty());
    assert_eq!(gate.drops.load(Relaxed), 0);
    assert_eq!(
        equipment
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&EquipmentSlot::OFF_HAND)
            .item,
        &Item::SHIELD
    );
    let mut waiting = NbtCompound::new();
    loaded.write_nbt(&mut waiting);
    assert!(waiting.get_int("ConversionTime").is_some_and(|n| n > 0));
    assert_eq!(
        waiting.get_compound("Offers"),
        original.get_compound("Offers")
    );
    assert_eq!(
        waiting.get_uuid("ConversionPlayer"),
        saved.get_uuid("ConversionPlayer")
    );
    for _ in 0..20 {
        mob.mob_tick(loaded);
    }
    assert!(loaded.get_entity().is_removed());
    assert_eq!(gate.attempts.load(Relaxed), 2);
    assert_eq!(gate.drops.load(Relaxed), 2);
    Ok(gate)
}

fn assert_only_sword_dropped(world: &World) {
    let items: Vec<_> = world
        .entities
        .load()
        .iter()
        .filter_map(|e| {
            Some(
                e.get_item_entity()?
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .item
                    .id,
            )
        })
        .collect();
    assert_eq!(items, [Item::IRON_SWORD.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cure_waits_for_approval_and_keeps_original_trades_after_restart() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&dir, "all").await;
    let old = VillagerEntity::new(Entity::new(world.clone(), POS, &EntityType::VILLAGER));
    let data = VillagerData::new(VillagerType::Taiga, VillagerProfession::Librarian, 3);
    old.set_villager_data(data);
    old.xp.store(103, Relaxed);
    old.offers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(trade_data());
    old.on_reputation_event_from(ReputationEventType::Trade, java.get_entity().entity_uuid);
    let mut original = NbtCompound::new();
    old.mob_write_nbt(&mut original);
    assert!(original.get_compound("Offers").is_some());
    let target = zombie(&world);
    target.set_villager_data_finalized(true);
    target.copy_villager(&old);
    assert!(world.spawn_entity(target.clone()));
    let mut apple = ItemStack::new(2, &Item::GOLDEN_APPLE);
    bedrock.inventory.set_held_item(apple.clone());
    assert!(EntityBase::interact(target.as_ref(), &bedrock, &mut apple));
    assert!(!target.is_converting());
    assert_eq!(apple.item_count, 2);
    weaken(&target);
    assert!(
        target
            .interact_with_hand(&bedrock, &mut apple, Hand::Right)
            .unwrap_or_else(|| EntityBase::interact(target.as_ref(), &bedrock, &mut apple))
    );
    assert_eq!(apple.item_count, 1);
    assert!(target.is_converting());
    let living = &target.get_mob_entity().living_entity;
    assert!(!living.has_effect(&StatusEffect::WEAKNESS));
    assert!(living.has_effect(&StatusEffect::STRENGTH));
    let mut saved = NbtCompound::new();
    target.write_nbt(&mut saved);
    assert!((3600..=6000).contains(&saved.get_int("ConversionTime").ok_or("no timer")?));
    assert_eq!(
        saved.get_uuid("ConversionPlayer"),
        Some(bedrock.get_entity().entity_uuid)
    );
    assert_eq!(
        saved.get_compound("Offers"),
        original.get_compound("Offers")
    );
    world.remove_entity(target.as_ref());
    // Only accelerate the timer. Reload all merchant and conversion state using the ordinary codec.
    saved.put_int("ConversionTime", 1);
    let loaded = load_entity(&EntityType::ZOMBIE_VILLAGER, POS, &saved, &world);
    assert!(world.spawn_entity(loaded.clone()));
    let gate = retry_cure_after_veto(&server, &world, loaded.as_ref(), &original, &saved)?;
    let made = villagers(&world);
    assert_eq!(made.len(), 1);
    let cured = made[0]
        .cast_any()
        .downcast_ref::<VillagerEntity>()
        .ok_or("not a villager")?;
    let mut result = NbtCompound::new();
    cured.mob_write_nbt(&mut result);
    assert_eq!(
        result.get_compound("VillagerData"),
        original.get_compound("VillagerData")
    );
    assert_eq!(
        result.get_compound("Offers"),
        original.get_compound("Offers")
    );
    assert_eq!(result.get_int("Xp"), Some(103));
    assert_eq!(cured.get_player_reputation(&java), 2);
    assert_eq!(cured.get_player_reputation(&bedrock), 125);
    assert_eq!(
        cured
            .inventory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)[5]
            .item,
        &Item::SHIELD
    );
    assert_only_sword_dropped(&world);

    // The source can also disappear while the plugin is deciding.
    let other = zombie(&world);
    assert!(world.spawn_entity(other.clone()));
    gate.source.store(other.get_entity().entity_id, Relaxed);
    other.start_converting(None, 1);
    other.mob_tick(other.as_ref());
    assert_eq!(gate.attempts.load(Relaxed), 3);
    assert!(other.get_entity().is_removed());
    assert_eq!(villagers(&world).len(), 1);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cure_obeys_pack_hand_and_creative_mode_and_publishes_bedrock_flags() -> Result {
    for modules in ["none", "all"] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [_bedrock, java], client) = mixed_content_session(&dir, modules).await;
        let target = zombie(&world);
        let mut stack = ItemStack::new(1, &Item::GOLDEN_APPLE);
        if modules == "none" {
            // Simulate a saved actor whose destination module has since been disabled.
            world.add_entity_silent(target.clone());
            weaken(&target);
            assert!(EntityBase::interact(target.as_ref(), &java, &mut stack));
            assert!(!target.is_converting());
            assert_eq!(stack.item_count, 1);
            target.start_converting(None, 1);
            target.mob_tick(target.as_ref());
            assert!(!target.get_entity().is_removed());
            assert!(villagers(&world).is_empty());
        } else {
            assert!(world.spawn_entity(target.clone()));
            weaken(&target);
            java.gamemode.store(GameMode::Creative);
            let main = ItemStack::new(5, &Item::STONE);
            java.inventory.set_held_item(main.clone());
            java.inventory.set_stack_in_hand(Hand::Left, stack.clone());
            let mut stale = ItemStack::new(1, &Item::GOLDEN_APPLE);
            assert_ne!(stale.uid, stack.uid);
            let _ = target.interact_with_hand(&java, &mut stale, Hand::Left);
            assert!(!target.is_converting());
            assert_eq!(
                target.interact_with_hand(&java, &mut stack, Hand::Left),
                Some(true)
            );
            assert!(target.is_converting());
            assert_eq!(java.inventory.off_hand_item().item_count, 1);
            assert!(java.inventory.held_item().are_equal(&main));
            let flags = target.get_entity().bedrock_metadata();
            let needed =
                (1i64 << entity_data_flag::CONVERTING) | (1i64 << entity_data_flag::SHAKING);
            assert!(
                matches!(flags.0.get(&entity_data_key::FLAGS),Some(MetadataValue::Int64(bits)) if *bits&needed==needed)
            );
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

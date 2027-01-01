use super::*;
use crate::{
    entity::{EntityBase, player::Player, synched_entity_data::SynchedEntityData},
    net::{bedrock::mixed_block_session, java::JavaClient},
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::entity_spawn::EntitySpawnEvent, server::packet::PacketSentEvent,
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, data_component_impl::EquipmentSlot, item::Item, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    ClientPacket, ConnectionState, MultiVersionJavaPacket,
    bedrock::client::set_actor_data::{MetadataValue, entity_data_key},
    java::client::play::CWorldEvent,
    ser::WritingError,
};
use sculith_util::{
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion::{self, V_26_3, V_26_4, V_26_4_1},
};
use sculith_world::{cylindrical_chunk_iterator::Cylindrical, world::BlockFlags};
use std::{
    num::NonZeroU8,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type Actor = Arc<dyn EntityBase>;
const FEET: BlockPos = BlockPos::new(4, 100, 4);
const POS: Vector3<f64> = Vector3::new(4.5, 100.0, 4.5);

fn actor(world: &Arc<World>, kind: &'static EntityType) -> Actor {
    from_type(kind, POS, world, Uuid::new_v4())
}

fn only(world: &World, kind: &EntityType) -> Result<Actor> {
    let live = world.entities.load();
    let mut matches = live.iter().filter(|a| {
        let base = a.get_entity();
        !base.is_removed() && base.entity_type == kind
    });
    let found = matches.next().ok_or("missing conversion result")?.clone();
    assert!(matches.next().is_none(), "duplicate replacement");
    Ok(found)
}

fn assert_conversion_flags(actor: &Actor, active: bool) {
    let flags = actor.get_entity().bedrock_metadata();
    let transform = (1i64 << 55) | (1i64 << 40);
    let mask = transform | (1i64 << entity_data_flag::CONVERTING);
    let expected = if active { transform } else { 0 };
    assert!(
        matches!(flags.0.get(&entity_data_key::FLAGS), Some(MetadataValue::Int64(bits)) if bits & mask == expected)
    );
}

fn snapshot(actor: &Actor) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    actor.write_nbt(&mut nbt);
    nbt
}

fn advance(actor: &Actor, ticks: usize) -> Result {
    let mob = actor.get_mob().ok_or("expected mob")?;
    for _ in 0..ticks {
        mob.post_tick();
    }
    Ok(())
}

fn arm(mob: &dyn Mob, timer: &str, remaining: i32) {
    let mut nbt = NbtCompound::new();
    nbt.put_int(timer, remaining);
    mob.mob_read_nbt(&nbt);
}

fn hand(mob: &dyn Mob) -> ItemStack {
    mob.get_mob_entity()
        .living_entity
        .entity_equipment
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&EquipmentSlot::MAIN_HAND)
}

#[test]
fn freezing_metadata_is_scoped_to_its_layout_for_dirty_and_late_viewers() -> Result {
    let data = SynchedEntityData::new();
    assert!(data.set(DATA_FROSTBITE_CONVERSION_ID, true));
    let (packet, touched) = data.take_dirty(37, DATA_FROSTBITE_CONVERSION_ID);
    assert!(touched);
    let packet = packet.ok_or("missing current-only publication")?;
    let mut old = Vec::new();
    assert!(matches!(
        packet.write_packet_data(&mut old, &V_26_3),
        Err(WritingError::UnsupportedVersion(V_26_3))
    ));
    assert!(old.is_empty());
    assert!(data.get_non_default_values_for_version(&V_26_3).is_none());
    for version in [V_26_4, V_26_4_1] {
        let mut wire = Vec::new();
        packet.write_packet_data(&mut wire, &version)?;
        assert_eq!(wire, [37, 19, 8, 1, 255]);
        let late = data
            .get_non_default_values_for_version(&version)
            .ok_or("late join")?;
        assert_eq!(&*late, &wire[1..]);
    }

    assert!(data.set(DATA_FROSTBITE_CONVERSION_ID, false));
    assert!(data.set(DATA_DROWNED_CONVERSION_ID, true));
    let (packet, _) = data.take_dirty(37, DATA_FROSTBITE_CONVERSION_ID);
    let packet = packet.ok_or("missing mixed publication")?;
    packet.write_packet_data(&mut old, &V_26_3)?;
    assert_eq!(old, [37, 18, 8, 1, 255]);
    let mut current = Vec::new();
    packet.write_packet_data(&mut current, &V_26_4_1)?;
    assert!(current == [37, 18, 8, 1, 19, 8, 0, 255] || current == [37, 19, 8, 0, 18, 8, 1, 255]);
    Ok(())
}

#[derive(Default)]
struct LevelEvents(Mutex<Vec<i32>>);

impl LevelEvents {
    fn take(&self) -> Vec<i32> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl EventHandler<PacketSentEvent> for LevelEvents {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PacketSentEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(client) = event.player.client.java()
                && event.packet_id == CWorldEvent::to_id(client.version.load())
                && let Some(raw) = event.payload.get(..4).and_then(|b| b.try_into().ok())
            {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(i32::from_be_bytes(raw));
            }
        })
    }
}

fn observe<'a>(
    server: &Server,
    java: &'a Arc<Player>,
    version: JavaMinecraftVersion,
) -> Result<(&'a JavaClient, Arc<LevelEvents>)> {
    let connection = java.client.java().ok_or("Java client")?;
    connection.version.store(version);
    connection.connection_state.store(ConnectionState::Play);
    connection.set_player(java.clone());
    // A radius of one represents an empty view, even at its center.
    let chunk = FEET.chunk_position();
    let view = Cylindrical::new(chunk, NonZeroU8::new(2).ok_or("invalid view distance")?);
    assert!(view.is_within_distance(chunk.x, chunk.y));
    java.watched_section.store(view);
    let events = Arc::new(LevelEvents::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        events.clone(),
        EventPriority::Normal,
        true,
    );
    Ok((connection, events))
}

fn save_during_conversion(world: &Arc<World>) -> Result<(NbtCompound, ItemStack)> {
    world.set_block_state(
        &FEET,
        Block::POWDER_SNOW.default_state.id,
        BlockFlags::empty(),
    );
    let original = actor(world, &EntityType::ZOMBIE);
    assert!(world.spawn_entity(original.clone()));
    let base = original.get_entity();
    base.tick_block_collisions(original.as_ref());
    assert!(base.is_in_powder_snow() && base.is_freeze_immune());
    let zombie = original.get_mob().ok_or("zombie")?.get_mob_entity();
    let mut arrows = ItemStack::new(7, &Item::ARROW);
    arrows.set_custom_name("Winter".to_owned());
    zombie.set_item_slot_and_drop_when_killed(&EquipmentSlot::MAIN_HAND, arrows.clone());
    advance(&original, 139)?;
    assert_conversion_flags(&original, false);
    assert_eq!(
        snapshot(&original).get_int("FrostbiteConversionTime"),
        Some(-1)
    );
    advance(&original, 1)?;
    assert_conversion_flags(&original, true);
    zombie.set_no_ai(true);
    advance(&original, 10)?;
    assert_eq!(
        snapshot(&original).get_int("FrostbiteConversionTime"),
        Some(300)
    );
    zombie.set_no_ai(false);
    advance(&original, 293)?;
    let nbt = snapshot(&original);
    assert_eq!(nbt.get_int("FreezingTime"), Some(140));
    assert_eq!(nbt.get_int("FrostbiteConversionTime"), Some(7));
    base.remove();

    Ok((nbt, arrows))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_pack_powder_snow_reload_and_thaw_preserve_equipment_and_timing() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_block_session(&dir).await;
    let (connection, events) = observe(&server, &java, V_26_4_1)?;
    let (nbt, arrows) = save_during_conversion(&world)?;
    let restored = actor(&world, &EntityType::ZOMBIE);
    restored.read_nbt_non_mut(&nbt);
    assert!(world.spawn_entity(restored.clone()));
    assert_conversion_flags(&restored, true);
    restored
        .get_entity()
        .tick_block_collisions(restored.as_ref());
    let source = restored.get_mob().ok_or("restored zombie")?;
    let chance = source
        .get_mob_entity()
        .drop_chance(&EquipmentSlot::MAIN_HAND);
    let before = hand(source);
    assert!(before.are_items_and_components_equal(&arrows));
    restored.get_entity().on_ground.store(false, Relaxed);
    restored.get_entity().portal_cooldown.store(91, Relaxed);
    advance(&restored, 7)?;
    assert_eq!(
        snapshot(&restored).get_int("FrostbiteConversionTime"),
        Some(0)
    );
    assert!(!restored.get_entity().is_removed());
    advance(&restored, 1)?;
    let cold = only(&world, &EntityType::FROSTBITE)?;
    assert!(restored.get_entity().is_removed() && hand(source).is_empty());
    assert!(!cold.get_entity().on_ground.load(Relaxed));
    assert_eq!(cold.get_entity().portal_cooldown.load(Relaxed), 91);
    assert_conversion_flags(&cold, false);
    let frozen = cold.get_mob().ok_or("frostbite")?;
    let after = hand(frozen);
    assert_eq!((after.uid, after.item_count), (before.uid, 7));
    assert!(after.are_items_and_components_equal(&arrows));
    assert_eq!(
        frozen
            .get_mob_entity()
            .drop_chance(&EquipmentSlot::MAIN_HAND),
        chance
    );
    world.packets_seen().await;
    assert_eq!(events.take(), [1056]);

    // Feet in water alone do not count. An interrupted tracker starts at -1.
    world.set_block_state(&FEET, Block::WATER.default_state.id, BlockFlags::empty());
    advance(&cold, 1)?;
    assert_eq!(snapshot(&cold).get_int("InWaterTime"), Some(-1));
    world.set_block_state(
        &FEET.up(),
        Block::WATER.default_state.id,
        BlockFlags::empty(),
    );
    cold.get_entity().on_ground.store(true, Relaxed);
    advance(&cold, 600)?;
    assert_eq!(snapshot(&cold).get_int("InWaterTime"), Some(599));
    advance(&cold, 301)?;
    assert_conversion_flags(&cold, true);
    assert_eq!(snapshot(&cold).get_int("DrownedConversionTime"), Some(0));
    advance(&cold, 1)?;
    let thawed = only(&world, &EntityType::ZOMBIE)?;
    assert!(thawed.get_entity().on_ground.load(Relaxed));
    assert_conversion_flags(&thawed, false);
    assert_eq!(
        hand(thawed.get_mob().ok_or("thawed zombie")?).uid,
        before.uid
    );
    world.packets_seen().await;
    assert_eq!(events.take(), [1057]);
    connection.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drowned_and_husk_require_powder_contact_without_leather_armor() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_block_session(&dir).await;
    let (connection, events) = observe(&server, &java, V_26_4)?;

    for (kind, sound) in [(&EntityType::DROWNED, 1058), (&EntityType::HUSK, 1041)] {
        let old = actor(&world, kind);
        assert!(world.spawn_entity(old.clone()));
        let mob = old.get_mob().ok_or("mob")?;
        let base = mob.get_mob_entity();
        let entity = old.get_entity();
        entity.set_frozen_ticks(140);
        arm(mob, "FrostbiteConversionTime", 0);
        advance(&old, 1)?;
        assert!(!entity.is_removed());
        assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), Some(-1));

        entity.is_in_powder_snow.store(true, Relaxed);
        for (slot, item) in [
            (EquipmentSlot::HEAD, &Item::LEATHER_HELMET),
            (EquipmentSlot::CHEST, &Item::LEATHER_CHESTPLATE),
            (EquipmentSlot::LEGS, &Item::LEATHER_LEGGINGS),
            (EquipmentSlot::FEET, &Item::LEATHER_BOOTS),
            (EquipmentSlot::BODY, &Item::LEATHER_HORSE_ARMOR),
        ] {
            arm(mob, "FrostbiteConversionTime", 0);
            base.set_item_slot(&slot, ItemStack::new(1, item));
            advance(&old, 1)?;
            assert!(!entity.is_removed());
            assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), Some(-1));
            base.set_item_slot(&slot, ItemStack::EMPTY.clone());
        }

        arm(mob, "FrostbiteConversionTime", 0);
        base.set_item_slot(
            &EquipmentSlot::MAIN_HAND,
            ItemStack::new(1, &Item::LEATHER_BOOTS),
        );
        base.set_can_pick_up_loot(true);
        assert!(mob.spawn_as_baby());
        let held_equipment = base
            .living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        advance(&old, 1)?;
        drop(held_equipment);
        assert!(!entity.is_removed());
        assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), Some(0));
        advance(&old, 1)?;
        let warm = only(&world, &EntityType::ZOMBIE)?;
        assert!(entity.is_removed());
        let replacement = warm.get_mob().ok_or("new zombie")?;
        assert!(replacement.get_mob_entity().can_pick_up_loot());
        assert!(replacement.as_zombie().ok_or("zombie state")?.is_baby());
        assert_eq!(hand(replacement).item, &Item::LEATHER_BOOTS);
        world.packets_seen().await;
        assert_eq!(events.take(), [sound]);
        warm.get_entity().remove();
    }
    connection.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

struct Gate {
    source: i32,
    transforms: AtomicUsize,
    attempts: AtomicUsize,
}

impl EventHandler<EntityTransformEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityTransformEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.entity_id, self.source);
            assert_ne!(event.new_entity_id, self.source);
            assert_eq!(event.transform_reason, "frozen");
            event.cancelled = self.transforms.fetch_add(1, Relaxed) == 0;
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
            if event.entity_type != EntityType::FROSTBITE.id.to_string() {
                return;
            }
            match self.attempts.fetch_add(1, Relaxed) {
                0 => event.cancelled = true,
                1 => {
                    if let Some(old) = event.world.get_entity_by_id(self.source) {
                        old.get_entity().is_in_powder_snow.store(false, Relaxed);
                    }
                }
                _ => {}
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn veto_and_exposure_change_do_not_move_items_or_retry_every_tick() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_block_session(&dir).await;
    let (connection, events) = observe(&server, &java, V_26_4_1)?;
    let old = actor(&world, &EntityType::ZOMBIE);
    assert!(world.spawn_entity(old.clone()));
    let mob = old.get_mob().ok_or("zombie")?;
    let base = old.get_entity();
    let gate = Arc::new(Gate {
        source: base.entity_id,
        transforms: AtomicUsize::new(0),
        attempts: AtomicUsize::new(0),
    });
    server.plugin_manager.register::<EntityTransformEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let stack = ItemStack::new(3, &Item::IRON_INGOT);
    mob.get_mob_entity()
        .set_item_slot(&EquipmentSlot::MAIN_HAND, stack.clone());
    for attempt in 0..=2 {
        base.is_in_powder_snow.store(true, Relaxed);
        arm(mob, "FrostbiteConversionTime", 0);
        advance(&old, 20)?;
        assert_eq!(gate.transforms.load(Relaxed), attempt + 1);
        assert_eq!(gate.attempts.load(Relaxed), attempt);
        world.packets_seen().await;
        assert!(events.take().is_empty());
        assert_conversion_flags(&old, false);
        assert!(!base.is_removed());
        assert_eq!(hand(mob).uid, stack.uid);
        assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), Some(-1));
        assert!(
            !world
                .entities
                .load()
                .iter()
                .any(|e| e.get_entity().entity_type == &EntityType::FROSTBITE)
        );
    }

    base.is_in_powder_snow.store(true, Relaxed);
    arm(mob, "FrostbiteConversionTime", 0);
    advance(&old, 1)?;
    assert!(base.is_removed());
    assert_eq!(gate.transforms.load(Relaxed), 4);
    assert_eq!(gate.attempts.load(Relaxed), 3);
    world.packets_seen().await;
    assert_eq!(events.take(), [1056]);
    let replacement = only(&world, &EntityType::FROSTBITE)?;
    let kept = hand(replacement.get_mob().ok_or("frostbite")?);
    assert_eq!((kept.item_count, kept.uid), (3, stack.uid));
    assert!(hand(mob).is_empty());
    connection.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn base_pack_ignores_saved_vanilla_conversion_countdowns() -> Result {
    let dir = tempfile::tempdir()?;
    let (server, world, _, client) = mixed_block_session(&dir).await;
    assert!(!server.content.entity(&EntityType::FROSTBITE));
    assert!(!server.content.entity(&EntityType::DROWNED));
    world.set_block_state(
        &FEET.up(),
        Block::WATER.default_state.id,
        BlockFlags::empty(),
    );
    let old = actor(&world, &EntityType::ZOMBIE);
    let mut saved = NbtCompound::new();
    saved.put_int("FrostbiteConversionTime", 0);
    saved.put_int("DrownedConversionTime", 0);
    old.get_mob().ok_or("zombie")?.mob_read_nbt(&saved);
    assert!(world.spawn_entity(old.clone()));
    old.get_entity().is_in_powder_snow.store(true, Relaxed);
    assert!(old.get_entity().is_submerged_in_water());
    advance(&old, 905)?;
    assert!(Arc::ptr_eq(&old, &only(&world, &EntityType::ZOMBIE)?));
    assert!(!old.get_entity().is_removed());
    assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), None);
    assert_eq!(snapshot(&old).get_int("DrownedConversionTime"), None);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn winter_module_restores_partial_snow_progress_without_enabling_drowned() -> Result {
    use crate::{entity::r#type::load_entity, net::bedrock::mixed_content_session};

    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "winter").await;
    assert!(server.content.entity(&EntityType::FROSTBITE));
    assert!(!server.content.entity(&EntityType::DROWNED));
    let old = actor(&world, &EntityType::ZOMBIE);
    assert!(world.spawn_entity(old.clone()));
    // After one dry tick, the next contact starts at zero.
    advance(&old, 1)?;
    world.set_block_state(
        &FEET,
        Block::POWDER_SNOW.default_state.id,
        BlockFlags::empty(),
    );
    old.get_entity().tick_block_collisions(old.as_ref());
    advance(&old, 140)?;
    let mut saved = snapshot(&old);
    assert_eq!(saved.get_int("FreezingTime"), Some(139));
    assert_eq!(saved.get_int("FrostbiteConversionTime"), Some(-1));
    old.get_entity().remove();
    saved.put_int("DrownedConversionTime", 0);
    world.set_block_state(
        &FEET.up(),
        Block::WATER.default_state.id,
        BlockFlags::empty(),
    );
    let restored = load_entity(&EntityType::ZOMBIE, POS, &saved, &world);
    assert!(world.spawn_entity(restored.clone()));
    restored
        .get_entity()
        .tick_block_collisions(restored.as_ref());
    assert!(restored.get_entity().is_submerged_in_water());
    advance(&restored, 1)?;
    let pending = snapshot(&restored);
    assert_eq!(pending.get_int("FrostbiteConversionTime"), Some(300));
    assert_eq!(pending.get_int("DrownedConversionTime"), None);
    advance(&restored, 301)?;
    assert!(restored.get_entity().is_removed());
    let cold = only(&world, &EntityType::FROSTBITE)?;
    assert_eq!(snapshot(&cold).get_int("FrostbiteConversionTime"), None);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_exposures_share_bedrock_flags_and_water_wins_a_tie() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_block_session(&dir).await;
    let (connection, events) = observe(&server, &java, V_26_4_1)?;
    let old = actor(&world, &EntityType::ZOMBIE);
    assert!(world.spawn_entity(old.clone()));
    let mob = old.get_mob().ok_or("zombie")?;
    let mut saved = NbtCompound::new();
    saved.put_int("FrostbiteConversionTime", 1);
    saved.put_int("DrownedConversionTime", 0);
    mob.mob_read_nbt(&saved);
    old.get_entity().is_in_powder_snow.store(true, Relaxed);
    advance(&old, 1)?;
    assert_eq!(snapshot(&old).get_int("DrownedConversionTime"), Some(-1));
    assert_eq!(snapshot(&old).get_int("FrostbiteConversionTime"), Some(0));
    assert_conversion_flags(&old, true);
    world.set_block_state(
        &FEET.up(),
        Block::WATER.default_state.id,
        BlockFlags::empty(),
    );
    saved.put_int("FrostbiteConversionTime", 0);
    mob.mob_read_nbt(&saved);
    advance(&old, 1)?;
    assert!(old.get_entity().is_removed());
    let drowned = only(&world, &EntityType::DROWNED)?;
    world.packets_seen().await;
    assert_eq!(events.take(), [1040]);
    assert_eq!(snapshot(&drowned).get_int("DrownedConversionTime"), None);
    assert_conversion_flags(&drowned, false);
    assert!(
        !world
            .entities
            .load()
            .iter()
            .any(|actor| actor.get_entity().entity_type == &EntityType::FROSTBITE)
    );

    let husk = actor(&world, &EntityType::HUSK);
    for current in [false, true] {
        let spawn = crate::entity::bedrock_actor_spawn_packet(husk.as_ref(), current);
        assert!(matches!(
            spawn.actor_data.0.get(&entity_data_key::VARIANT),
            Some(MetadataValue::Int(2))
        ));
    }
    assert!(world.spawn_entity(husk.clone()));
    husk.get_entity().set_silent(true);
    arm(husk.get_mob().ok_or("husk")?, "DrownedConversionTime", 0);
    advance(&husk, 1)?;
    assert!(husk.get_entity().is_removed());
    assert!(only(&world, &EntityType::ZOMBIE)?.get_entity().is_silent());
    world.packets_seen().await;
    assert!(events.take().is_empty());
    connection.clear_player();
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

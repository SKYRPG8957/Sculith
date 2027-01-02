use super::*;
use crate::{
    net::bedrock::mixed_content_session,
    plugin::{
        EventHandler,
        api::events::{EventPriority, entity::spawner_spawn::SpawnerSpawnEvent},
    },
    server::Server,
};
use futures::future::BoxFuture;
use sculith_data::Block;
use sculith_nbt::tag::NbtTag;
use uuid::Uuid;

fn data(kind: &str, mut entity: NbtCompound) -> NbtCompound {
    entity.put_string("id", format!("minecraft:{kind}"));
    let mut data = NbtCompound::new();
    data.put_compound("entity", entity);
    data
}

fn weighted(weight: i32, data: NbtCompound) -> NbtTag {
    let mut entry = NbtCompound::new();
    entry.put_int("weight", weight);
    entry.put_compound("data", data);
    NbtTag::Compound(entry)
}

fn template(nbt: &NbtCompound) -> Option<&NbtCompound> {
    nbt.get_compound("SpawnData")?.get_compound("entity")
}

fn saved(spawner: &MobSpawnerBlockEntity) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    spawner.write_nbt(&mut nbt);
    nbt
}

#[test]
fn configured_spawner_round_trips_safe_data_and_egg_resets_the_table() -> Result<(), &'static str> {
    let pos = BlockPos::new(5, 96, 5);
    let mut sheep = NbtCompound::new();
    sheep.put_int("Age", -24000);
    sheep.put_byte("Color", 14);
    sheep.put_bool("Sheared", true);
    sheep.put_uuid("UUID", Uuid::nil());
    sheep.put_list("Passengers", vec![NbtTag::Compound(NbtCompound::new())]);
    sheep.put_list("Pos", vec![NbtTag::Double(50.0); 3]);
    let mut zombie = NbtCompound::new();
    zombie.put_bool("IsBaby", true);
    let mut input = NbtCompound::new();
    input.put_compound("SpawnData", data("sheep", sheep));
    input.put_list("SpawnPotentials", vec![weighted(7, data("zombie", zombie))]);
    let first = MobSpawnerBlockEntity::from_nbt(&input, pos);
    let disk = saved(&first);
    let entity = template(&disk).ok_or("missing sheep")?;
    assert_eq!(entity.get_string("id"), Some("minecraft:sheep"));
    assert_eq!(entity.get_int("Age"), Some(-24000));
    assert_eq!(entity.get_byte("Color"), Some(14));
    assert_eq!(entity.get_bool("Sheared"), Some(true));
    let pos_tag = entity.get_list("Pos").ok_or("missing placement")?;
    assert_eq!(pos_tag, vec![NbtTag::Double(50.0); 3].as_slice());
    for key in ["UUID", "Passengers"] {
        assert!(!entity.has(key));
    }
    let restored = MobSpawnerBlockEntity::from_nbt(&disk, pos);
    assert_eq!(saved(&restored), disk);
    let choices = disk.get_list("SpawnPotentials").ok_or("missing choices")?;
    assert_eq!(choices.len(), 1);
    let choice = choices[0].extract_compound().ok_or("missing choice")?;
    assert_eq!(choice.get_int("weight"), Some(7));
    let next = choice
        .get_compound("data")
        .and_then(|d| d.get_compound("entity"))
        .ok_or("missing zombie")?;
    assert_eq!(next.get_bool("IsBaby"), Some(true));

    // Replacing with an egg of the same type also clears the previous settings.
    restored.set_entity_type(&EntityType::SHEEP);
    let reset = saved(&restored);
    assert!(!reset.has("SpawnPotentials"));
    assert_eq!(template(&reset).ok_or("missing egg")?.child_tags.len(), 1);
    restored.set_entity_type(&EntityType::PIG);
    let bedrock = restored
        .bedrock_block_actor_data(Block::SPAWNER.default_state.id)
        .ok_or("missing actor")?;
    assert_eq!(
        bedrock.get_string("EntityIdentifier"),
        Some("minecraft:pig")
    );
    assert_eq!(
        template(&saved(&restored)).and_then(|e| e.get_string("id")),
        Some("minecraft:pig")
    );
    Ok(())
}

struct CancelSpawn(Arc<AtomicI32>);

#[test]
fn configured_spawner_bounds_choices_and_ignores_invalid_weights() -> Result<(), &'static str> {
    let pos = BlockPos::new(5, 96, 5);
    let mut input = NbtCompound::new();
    let invalid = weighted(0, data("zombie", NbtCompound::new()));
    let valid = weighted(i32::MAX, data("magma_cube", NbtCompound::new()));
    let mut choices = vec![invalid];
    choices.extend(vec![valid; 80]);
    input.put_list("SpawnPotentials", choices);
    let disk = saved(&MobSpawnerBlockEntity::from_nbt(&input, pos));
    assert_eq!(
        template(&disk).and_then(|e| e.get_string("id")),
        Some("minecraft:magma_cube")
    );
    let choices = disk
        .get_list("SpawnPotentials")
        .ok_or("no weighted choices")?;
    assert!(!choices.is_empty() && choices.len() <= 64);
    Ok(())
}

impl EventHandler<SpawnerSpawnEvent> for CancelSpawn {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut SpawnerSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            event.cancelled = true;
        })
    }
}

fn villagers() -> NbtCompound {
    let mut villager = NbtCompound::new();
    villager.put_uuid("UUID", Uuid::nil());
    villager.put_int("Age", -321);
    let mut job = NbtCompound::new();
    job.put_string("type", "minecraft:swamp".into());
    job.put_string("profession", "minecraft:cleric".into());
    job.put_int("level", 3);
    villager.put_compound("VillagerData", job);
    let mut equipment = NbtCompound::new();
    let mut stack = NbtCompound::new();
    stack.put_string("id", "minecraft:stick".into());
    stack.put_int("count", 2);
    equipment.put_compound("mainhand", stack);
    let mut helmet = NbtCompound::new();
    helmet.put_string("id", "minecraft:diamond_helmet".into());
    equipment.put_compound("head", helmet);
    villager.put_compound("equipment", equipment);
    let mut input = NbtCompound::new();
    input.put_short("Delay", 0);
    input.put_short("SpawnRange", 0);
    input.put_short("SpawnCount", 1);
    input.put_compound("SpawnData", data("villager", villager));
    input
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_spawner_restores_traits_without_identity_or_disabled_gear()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_bedrock, java], client) =
        mixed_content_session(&directory, "villagers").await;
    let pos = BlockPos::new(5, 96, 5);
    let disk = saved(&MobSpawnerBlockEntity::from_nbt(&villagers(), pos));
    let spawner = MobSpawnerBlockEntity::from_nbt(&disk, pos);
    for _ in 0..2 {
        spawner.delay.store(0, Ordering::Relaxed);
        spawner.tick(&world);
    }
    {
        let entities = world.entities.load();
        assert_eq!(entities.len(), 2);
        assert_ne!(
            entities[0].get_entity().entity_uuid,
            entities[1].get_entity().entity_uuid
        );
        for entity in entities.iter() {
            assert_ne!(entity.get_entity().entity_uuid, Uuid::nil());
            let mut nbt = NbtCompound::new();
            entity.write_nbt(&mut nbt);
            assert_eq!(nbt.get_int("Age"), Some(-321));
            let job = nbt.get_compound("VillagerData").ok_or("missing job")?;
            assert_eq!(job.get_string("profession"), Some("minecraft:cleric"));
            assert_eq!(job.get_string("type"), Some("minecraft:swamp"));
            assert_eq!(job.get_int("level"), Some(3));
            let slots = nbt.get_compound("equipment").ok_or("missing equipment")?;
            assert!(!slots.has("head"));
            let hand = slots.get_compound("mainhand").ok_or("missing mainhand")?;
            assert_eq!(hand.get_string("id"), Some("minecraft:stick"));
            assert_eq!(hand.get_int("count"), Some(2));
        }
    }

    let calls = Arc::new(AtomicI32::new(0));
    server.plugin_manager.register::<SpawnerSpawnEvent, _>(
        Arc::new(CancelSpawn(calls.clone())),
        EventPriority::Normal,
        true,
    );
    spawner.delay.store(0, Ordering::Relaxed);
    spawner.tick(&world);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(spawner.delay.load(Ordering::Relaxed) > 0);
    assert_eq!(world.entities.load().len(), 2);
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_spawner_rotates_to_active_potential_and_restores_cube_size()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (_server, world, [_bedrock, java], client) =
        mixed_content_session(&directory, "villagers,magma_cube").await;
    let pos = BlockPos::new(5, 96, 5);
    let mut input = villagers();
    let mut cube = NbtCompound::new();
    cube.put_int("Size", 3);
    input.put_list(
        "SpawnPotentials",
        vec![
            weighted(i32::MAX, data("hoglin", NbtCompound::new())),
            weighted(1, data("magma_cube", cube)),
        ],
    );
    let spawner = MobSpawnerBlockEntity::from_nbt(&input, pos);
    spawner.tick(&world);
    assert_eq!(world.entities.load().len(), 1);
    assert_eq!(
        world.entities.load()[0].get_entity().entity_type,
        &EntityType::VILLAGER
    );
    let actor = spawner
        .bedrock_block_actor_data(Block::SPAWNER.default_state.id)
        .ok_or("missing actor")?;
    assert_eq!(
        actor.get_string("EntityIdentifier"),
        Some("minecraft:magma_cube")
    );
    let disk = saved(&spawner);
    assert_eq!(template(&disk).and_then(|e| e.get_int("Size")), Some(3));
    let second = MobSpawnerBlockEntity::from_nbt(&disk, pos);
    second.delay.store(0, Ordering::Relaxed);
    second.tick(&world);
    let mut actual = NbtCompound::new();
    assert_eq!(world.entities.load().len(), 2);
    world.entities.load()[1].write_nbt(&mut actual);
    assert_eq!(actual.get_int("Size"), Some(3));
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_spawner_does_not_announce_baby_traits_when_vetoed()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::plugin::api::events::{
        entity::entity_spawn::EntitySpawnEvent, server::packet::PacketSentEvent,
    };
    use sculith_protocol::{
        bedrock::client::set_actor_data::{
            CSetActorData, MetadataValue, entity_data_flag, entity_data_key,
        },
        serial::PacketRead,
    };
    use sculith_util::math::vector2::Vector2;
    use sculith_world::cylindrical_chunk_iterator::Cylindrical;
    use std::num::NonZero;

    #[derive(Default)]
    struct BabyUpdates(AtomicI32);
    impl EventHandler<PacketSentEvent> for BabyUpdates {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.player.client.bedrock().is_some()
                    && event.packet_id == sculith_data::bedrock_packet::SET_ACTOR_DATA
                    && let Ok(update) = CSetActorData::read(&mut event.payload.as_ref())
                    && let Some(MetadataValue::Int64(flags)) =
                        update.actor_data.0.get(&entity_data_key::FLAGS)
                    && *flags & (1i64 << entity_data_flag::BABY) != 0
                {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            })
        }
    }
    #[derive(Default)]
    struct Veto(AtomicI32);
    impl EventHandler<EntitySpawnEvent> for Veto {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntitySpawnEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            })
        }
    }

    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        mixed_content_session(&directory, "villagers").await;
    let radius = NonZero::new(4).ok_or("missing radius")?;
    bedrock
        .watched_section
        .store(Cylindrical::new(Vector2::new(0, 0), radius));
    client.set_player(bedrock);
    let updates = Arc::new(BabyUpdates::default());
    server.plugin_manager.register::<PacketSentEvent, _>(
        updates.clone(),
        EventPriority::Normal,
        true,
    );
    let spawner = MobSpawnerBlockEntity::from_nbt(&villagers(), BlockPos::new(5, 96, 5));
    spawner.tick(&world);
    assert_eq!(world.entities.load().len(), 1);
    client.packets_seen().await;
    let baseline = updates.0.load(Ordering::Relaxed);
    assert!(baseline > 0, "missing positive control for baby metadata");

    let veto = Arc::new(Veto::default());
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    spawner.delay.store(0, Ordering::Relaxed);
    spawner.tick(&world);
    assert_eq!(veto.0.load(Ordering::Relaxed), 1);
    assert_eq!(world.entities.load().len(), 1);
    client.packets_seen().await;
    assert_eq!(updates.0.load(Ordering::Relaxed), baseline);
    world.players.store(Arc::default());
    client.clear_player();
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[test]
fn light_limits_follow_the_selected_spawn_data_and_each_weighted_choice() -> Result<(), &'static str>
{
    let mut input = NbtCompound::new();
    let mut pig = data("pig", NbtCompound::new());
    let mut daylight = NbtCompound::new();
    daylight.put_int("sky_light_limit", 15);
    pig.put_compound("custom_spawn_rules", daylight);
    input.put_compound("SpawnData", pig);
    let mut zombie = data("zombie", NbtCompound::new());
    let mut dark = NbtCompound::new();
    dark.put_list("block_light_limit", vec![NbtTag::Int(0), NbtTag::Int(4)]);
    zombie.put_compound("custom_spawn_rules", dark);
    input.put_list("SpawnPotentials", vec![weighted(2, zombie)]);
    let pos = BlockPos::new(1, 64, -1);
    let first = MobSpawnerBlockEntity::from_nbt(&input, pos);
    let second = MobSpawnerBlockEntity::from_nbt(&saved(&first), pos);
    let restored = saved(&second);
    let current = restored
        .get_compound("SpawnData")
        .and_then(|entry| entry.get_compound("custom_spawn_rules"))
        .ok_or("missing sky limit")?;
    assert_eq!(current.get_int("sky_light_limit"), Some(15));
    let other = restored
        .get_list("SpawnPotentials")
        .and_then(|entries| entries.first())
        .and_then(NbtTag::extract_compound)
        .and_then(|entry| entry.get_compound("data"))
        .and_then(|entry| entry.get_compound("custom_spawn_rules"))
        .ok_or("missing block limit")?;
    assert_eq!(
        other.get_list("block_light_limit").map(|values| values
            .iter()
            .filter_map(NbtTag::extract_int)
            .collect::<Vec<_>>()),
        Some(vec![0, 4])
    );
    second.set_entity_type(&EntityType::COW);
    let after_egg = saved(&second);
    assert!(!after_egg.has("SpawnPotentials"));
    assert!(
        after_egg
            .get_compound("SpawnData")
            .is_some_and(|entry| !entry.has("custom_spawn_rules"))
    );
    Ok(())
}

#[test]
fn spawner_does_not_fall_back_to_random_placement_for_invalid_coordinates() {
    for coords in [
        vec![NbtTag::Double(f64::NAN); 3],
        vec![NbtTag::Double(f64::INFINITY); 3],
    ] {
        let mut pig = NbtCompound::new();
        pig.put_list("Pos", coords);
        let mut input = NbtCompound::new();
        input.put_compound("SpawnData", data("pig", pig));
        let cycle = MobileSpawner::from_data(&input, ());
        assert_eq!(cycle.entity_type.load(), None);
    }
}

#[test]
fn three_numeric_coordinates_are_required_for_a_fixed_spawn() -> Result<(), &'static str> {
    for (coords, expected) in [
        (vec![], None),
        (vec![NbtTag::Double(2.5); 2], None),
        (
            vec![NbtTag::Int(-5), NbtTag::Int(64), NbtTag::Int(0)],
            Some(Vector3::new(-5.0, 64.0, 0.0)),
        ),
    ] {
        let mut pig = NbtCompound::new();
        pig.put_list("Pos", coords);
        let mut input = NbtCompound::new();
        input.put_compound("SpawnData", data("pig", pig));
        let current = Templates::from_nbt(&input).current.ok_or("no spawn data")?;
        assert_eq!(current.position, expected);
    }
    Ok(())
}

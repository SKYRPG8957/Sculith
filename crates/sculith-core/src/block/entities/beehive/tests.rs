use super::{BeehiveBlockEntity, BlockEntity};
use crate::{
    entity::{Entity, EntityBase, passive::bee::BeeEntity},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_change_block::EntityChangeBlockEvent, entity_enter_block::EntityEnterBlockEvent,
            entity_spawn::EntitySpawnEvent,
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, block_properties::BeeNestLikeProperties, entity::EntityType};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU8, Ordering::Relaxed},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const HOME: BlockPos = BlockPos::new(6, 96, 6);
const FLOWER: BlockPos = BlockPos::new(6, 96, 5);

fn put_hive(
    world: &Arc<World>,
    block: &'static Block,
    honey: u8,
    bees: Vec<NbtTag>,
) -> Arc<BeehiveBlockEntity> {
    world.set_time_of_day(6000);
    let mut props = BeeNestLikeProperties::default(block);
    props.honey_level = honey;
    world.set_block_state(&HOME, props.to_state_id(block), BlockFlags::NOTIFY_ALL);
    let mut data = NbtCompound::new();
    data.put_list("bees", bees);
    let hive = Arc::new(BeehiveBlockEntity::from_nbt(&data, HOME));
    world.add_block_entity(hive.clone());
    hive
}

fn honey(world: &World) -> u8 {
    BeeNestLikeProperties::from_state_id(world.get_block_state_id(&HOME)).honey_level
}

fn saved(hive: &BeehiveBlockEntity) -> NbtCompound {
    let mut data = NbtCompound::new();
    hive.write_nbt(&mut data);
    data
}

fn count(hive: &BeehiveBlockEntity) -> usize {
    saved(hive).get_list("bees").map_or(0, <[_]>::len)
}

fn ready(nectar: bool) -> NbtTag {
    let mut data = NbtCompound::new();
    data.put_string("id", "minecraft:bee".into());
    data.put_bool("HasNectar", nectar);
    data.put_int("Age", -100);
    data.put_uuid("UUID", uuid::Uuid::nil());
    let mut occupant = NbtCompound::new();
    occupant.put_compound("entity_data", data);
    let minimum = if nectar { 2400 } else { 600 };
    occupant.put_int("ticks_in_hive", minimum + 1);
    occupant.put_int("min_ticks_in_hive", minimum);
    NbtTag::Compound(occupant)
}

fn worker(world: &Arc<World>, carrying: bool) -> Arc<BeeEntity> {
    let pos = FLOWER.to_centered_f64().add_raw(0.0, 0.1, 0.0);
    let bee = BeeEntity::new(Entity::new(world.clone(), pos, &EntityType::BEE));
    bee.set_has_nectar(carrying);
    assert!(world.spawn_entity(bee.clone()));
    bee
}

fn work(bee: &BeeEntity, ticks: usize) {
    for _ in 0..ticks {
        if bee.get_entity().is_removed() {
            return;
        }
        bee.get_entity().tick_count.fetch_add(1, Relaxed);
        bee.mob_entity.server_ai_step(bee, bee);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flower_to_hive_survives_save_and_delivers_once() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let hive = put_hive(&world, &Block::BEE_NEST, 0, vec![]);
    assert!(!world.bees_stay_in_hive(&HOME));
    world.set_block_state(
        &FLOWER.down(),
        Block::DIRT.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    world.set_block_state(
        &FLOWER,
        Block::DANDELION.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let bee = worker(&world, false);
    bee.cannot_enter_hive_ticks.store(500, Relaxed);
    work(&bee, 400);
    assert!(!bee.has_nectar());
    work(&bee, 30);
    assert!(bee.has_nectar());
    assert_eq!(count(&hive), 0);
    work(&bee, 120);
    assert!(bee.get_entity().is_removed());
    assert!(world.entities.load().is_empty());
    assert_eq!(count(&hive), 1);
    assert_eq!(honey(&world), 0);

    let nbt = saved(&hive);
    let occupant = nbt
        .get_list("bees")
        .and_then(|entries| entries.first())
        .and_then(NbtTag::extract_compound)
        .ok_or("missing hive resident")?;
    assert_eq!(occupant.get_int("min_ticks_in_hive"), Some(2400));
    let data = occupant
        .get_compound("entity_data")
        .ok_or("missing bee data")?;
    assert_eq!(data.get_bool("HasNectar"), Some(true));
    assert!(!data.has("Pos") && !data.has("UUID"));
    assert_eq!(nbt.get_int_array("flower_pos"), Some([6, 96, 5].as_slice()));
    let reloaded = Arc::new(BeehiveBlockEntity::from_nbt(&nbt, HOME));
    world.add_block_entity(reloaded.clone());
    for _ in 0..=2400 {
        reloaded.tick(&world);
    }
    assert!(world.entities.load().is_empty());
    assert_eq!(honey(&world), 0);
    reloaded.tick(&world);
    let level = honey(&world);
    assert!((1..=2).contains(&level));
    assert_eq!(count(&reloaded), 0);
    reloaded.tick(&world);
    assert_eq!(honey(&world), level);
    assert_eq!(world.entities.load().len(), 1);
    let released = world.entities.load()[0].clone();
    assert_eq!(released.get_entity().entity_type, &EntityType::BEE);
    let mut released_nbt = NbtCompound::new();
    released.write_nbt(&mut released_nbt);
    assert_eq!(released_nbt.get_bool("HasNectar"), Some(false));
    assert_eq!(
        released_nbt.get_int_array("hive_pos"),
        Some([6, 96, 6].as_slice())
    );
    assert_eq!(
        released_nbt.get_int_array("flower_pos"),
        Some([6, 96, 5].as_slice())
    );
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dormant_blocked_and_full_hives_keep_their_residents() -> TestResult {
    for modules in ["none", "entity.bee"] {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _, client) = mixed_content_session(&dir, modules).await;
        let hive = put_hive(
            &world,
            &Block::BEEHIVE,
            4,
            vec![ready(true), ready(true), ready(false)],
        );
        let before = saved(&hive);
        let exit = HOME.offset(
            BeeNestLikeProperties::from_state_id(world.get_block_state_id(&HOME))
                .facing
                .to_offset(),
        );
        world.set_block_state(&exit, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);
        for _ in 0..25 {
            hive.tick(&world);
        }
        assert_eq!(count(&hive), 3);
        assert_eq!(honey(&world), 4);
        assert!(world.entities.load().is_empty());
        world.set_block_state(&exit, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        if modules == "none" {
            hive.tick(&world);
            assert_eq!(saved(&hive), before);
            assert!(world.entities.load().is_empty());
            assert_eq!(honey(&world), 4);
        } else {
            let extra = worker(&world, true);
            work(&extra, 12);
            assert!(!extra.get_entity().is_removed());
            assert_eq!(count(&hive), 3);
            world.remove_entity(extra.as_ref());
            for _ in 0..32 {
                hive.tick(&world);
            }
            assert_eq!(count(&hive), 0);
            assert_eq!(honey(&world), 5);
            assert_eq!(world.entities.load().len(), 3);
            for bee in world.entities.load().iter() {
                assert_ne!(bee.get_entity().entity_uuid, uuid::Uuid::nil());
                assert_eq!(bee.get_entity().age.load(Relaxed), 0);
            }
        }
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

struct Veto {
    phase: AtomicU8,
    called: AtomicU8,
    world: Weak<World>,
}

impl EventHandler<EntityEnterBlockEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityEnterBlockEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(event.block_pos, HOME);
            self.called.fetch_or(1, Relaxed);
            match self.phase.load(Relaxed) {
                1 => event.cancelled = true,
                2 => {
                    if let Some(world) = self.world.upgrade()
                        && let Some(bee) = world.get_entity_by_id(event.entity_id)
                    {
                        world.remove_entity(bee.as_ref());
                    }
                }
                _ => {}
            }
        })
    }
}

impl EventHandler<EntityChangeBlockEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityChangeBlockEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.called.fetch_or(2, Relaxed);
            event.cancelled = self.phase.load(Relaxed) == 3;
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Veto {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.called.fetch_or(4, Relaxed);
            if let Some(hive) = event.world.get_block_entity(&HOME)
                && let Some(hive) = hive.as_any().downcast_ref::<BeehiveBlockEntity>()
            {
                assert!(hive.bees.try_lock().is_ok());
            }
            match self.phase.load(Relaxed) {
                4 => event.cancelled = true,
                5 => event
                    .world
                    .add_block_entity(Arc::new(BeehiveBlockEntity::new(HOME))),
                _ => {}
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hive_hooks_cannot_duplicate_bees_or_credit_rejected_honey() -> TestResult {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let hive = put_hive(&world, &Block::BEEHIVE, 0, vec![]);
    let veto = Arc::new(Veto {
        phase: AtomicU8::new(1),
        called: AtomicU8::new(0),
        world: Arc::downgrade(&world),
    });
    server.plugin_manager.register::<EntityEnterBlockEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    for phase in [1, 2] {
        veto.phase.store(phase, Relaxed);
        let bee = worker(&world, true);
        work(&bee, 20);
        assert_eq!(veto.called.swap(0, Relaxed), 1);
        assert_eq!(bee.get_entity().is_removed(), phase == 2);
        assert_eq!(count(&hive), 0);
        assert!(bee.has_nectar());
        world.remove_entity(bee.as_ref());
    }
    server.plugin_manager.register::<EntityChangeBlockEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        veto.clone(),
        EventPriority::Normal,
        true,
    );
    for phase in [3, 4, 5, 0] {
        veto.phase.store(phase, Relaxed);
        let owner = put_hive(&world, &Block::BEEHIVE, 4, vec![ready(true)]);
        owner.tick(&world);
        let calls = veto.called.swap(0, Relaxed);
        assert_eq!(calls & 2, 2);
        if phase != 3 {
            assert_eq!(calls & 4, 4);
        }
        assert_eq!(count(&owner), usize::from(phase != 0));
        assert_eq!(world.entities.load().len(), usize::from(phase == 0));
        assert_eq!(honey(&world), if phase == 0 { 5 } else { 4 });
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

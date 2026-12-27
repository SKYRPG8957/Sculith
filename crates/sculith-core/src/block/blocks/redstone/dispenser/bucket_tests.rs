use super::*;
use crate::{
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::{
            block::{block_break::BlockBreakEvent, block_dispense::BlockDispenseEvent},
            entity::{creature_spawn::CreatureSpawnEvent, entity_spawn::EntitySpawnEvent},
        },
    },
    server::Server,
};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

type Check = Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(8, 99, 9);
const SLOT: usize = 4;

struct Swap {
    source: Arc<DispenserBlockEntity>,
    stage: AtomicU8,
}

impl Swap {
    fn set(&self, item: &'static Item) {
        self.source.set_stack(SLOT, ItemStack::new(1, item));
    }
}

impl EventHandler<BlockDispenseEvent> for Swap {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockDispenseEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.stage.load(Relaxed) {
                1 => {
                    self.set(&Item::EMERALD);
                    event.cancelled = true;
                }
                2 => self.set(&Item::COD_BUCKET),
                _ => (),
            }
        })
    }
}

impl EventHandler<CreatureSpawnEvent> for Swap {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CreatureSpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.spawn_reason == "bucket" && self.stage.load(Relaxed) == 3 {
                self.set(&Item::EMERALD);
            }
        })
    }
}

impl EventHandler<EntitySpawnEvent> for Swap {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match self.stage.load(Relaxed) {
                4 if event.entity_type == EntityType::COD.id.to_string() => {
                    self.set(&Item::EMERALD);
                }
                5 if event.entity_type == EntityType::ITEM.id.to_string() => {
                    self.set(&Item::EMERALD);
                }
                6 if event.entity_type == EntityType::COD.id.to_string() => {
                    let replacement = Arc::new(DispenserBlockEntity::new(POS));
                    replacement.set_stack(SLOT, self.source.get_stack(SLOT));
                    event.world.add_block_entity(replacement);
                }
                _ => (),
            }
        })
    }
}

impl EventHandler<BlockBreakEvent> for Swap {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockBreakEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.block_position == POS.up() && self.stage.load(Relaxed) == 7 {
                self.set(&Item::EMERALD);
            }
        })
    }
}

fn pulse(world: &Arc<World>) {
    DispenserBlock.on_scheduled_tick(OnScheduledTickArgs {
        world,
        position: &POS,
        block: &Block::DISPENSER,
    });
}

fn exercise(server: &Server, world: &Arc<World>) -> Check {
    let gate = Arc::new(Swap {
        source: Arc::new(DispenserBlockEntity::new(POS)),
        stage: AtomicU8::new(0),
    });
    let props = DispenserLikeProperties {
        facing: Facing::Up,
        triggered: true,
    };
    world.set_block_state(
        &POS,
        props.to_state_id(&Block::DISPENSER),
        BlockFlags::NOTIFY_ALL,
    );
    world.add_block_entity(gate.source.clone());
    server.plugin_manager.register::<BlockDispenseEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<CreatureSpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server
        .plugin_manager
        .register::<BlockBreakEvent, _>(gate.clone(), EventPriority::Normal, true);
    for stage in [1, 2, 3, 4, 5, 7, 6] {
        gate.stage.store(stage, Relaxed);
        let target = match stage {
            5 => &Block::STONE,
            7 => &Block::SNOW,
            _ => &Block::AIR,
        };
        world.set_block_state(
            &POS.up(),
            target.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        gate.set(&Item::COD_BUCKET);
        let initial = gate.source.get_stack(SLOT);
        pulse(world);
        let owner = world.get_block_entity(&POS).ok_or("missing dispenser")?;
        let source = owner
            .as_any()
            .downcast_ref::<DispenserBlockEntity>()
            .ok_or("replaced dispenser")?;
        let after = source.get_stack(SLOT);
        if stage == 6 {
            assert!(!std::ptr::eq(source, gate.source.as_ref()));
            assert_eq!(after.uid, initial.uid);
        } else if stage == 2 {
            assert_ne!(after.uid, initial.uid);
            assert!(after.are_equal(&initial));
        } else {
            assert_eq!(after.item.id, Item::EMERALD.id, "hook stage {stage}");
        }
        assert_eq!(
            world.get_block(&POS.up()).id,
            target.id,
            "hook stage {stage}"
        );
        assert!(
            world.entities.load().iter().all(|entity| {
                let kind = entity.get_entity().entity_type;
                kind != &EntityType::COD && kind != &EntityType::ITEM
            }),
            "hook stage {stage}"
        );
    }
    gate.stage.store(0, Relaxed);
    pulse(world);
    let owner = world.get_block_entity(&POS).ok_or("missing dispenser")?;
    let source = owner
        .as_any()
        .downcast_ref::<DispenserBlockEntity>()
        .ok_or("no dispenser")?;
    assert_eq!(source.get_stack(SLOT).item.id, Item::BUCKET.id);
    assert_eq!(world.get_block(&POS.up()).id, Block::WATER.id);
    assert_eq!(
        world
            .entities
            .load()
            .iter()
            .filter(|entity| entity.get_entity().entity_type == &EntityType::COD)
            .count(),
        1
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_bucket_release_never_overwrites_a_replaced_slot_or_container() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [_, java], client) = mixed_content_session(&dir, "all").await;
    let result = exercise(&server, &world);
    world.players.store(Arc::default());
    java.client.java().ok_or("Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

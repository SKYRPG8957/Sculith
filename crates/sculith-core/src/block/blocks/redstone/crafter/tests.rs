use super::*;
use crate::{
    block::entities::{BlockEntity, barrel::BarrelBlockEntity},
    net::bedrock::mixed_content_session,
    plugin::{
        EventHandler,
        api::events::{
            EventPriority, block::crafter_craft::CrafterCraftEvent,
            entity::entity_spawn::EntitySpawnEvent,
        },
    },
    server::Server,
};
use futures::future::BoxFuture;
use sculith_data::block_properties::FacingHopper;
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use std::sync::atomic::{AtomicUsize, Ordering};

type Check = Result<(), Box<dyn std::error::Error>>;

const POS: BlockPos = BlockPos::new(4, 100, 4);

fn place(world: &Arc<World>, pos: BlockPos, state: BlockStateId) {
    world.set_block_state(
        &pos,
        state,
        BlockFlags::FORCE_STATE
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn place_crafter(world: &Arc<World>, pos: BlockPos) -> Arc<CrafterBlockEntity> {
    let mut props = CrafterLikeProperties::default(&Block::CRAFTER);
    props.orientation = Orientation::EastUp;
    place(world, pos, props.to_state_id(&Block::CRAFTER));
    let crafter = Arc::new(CrafterBlockEntity::new(pos));
    world.add_block_entity(crafter.clone());
    crafter
}

fn barrel(world: &Arc<World>) -> Arc<BarrelBlockEntity> {
    place(world, POS.east(), Block::BARREL.default_state.id);
    let barrel = Arc::new(BarrelBlockEntity::new(POS.east()));
    world.add_block_entity(barrel.clone());
    barrel
}

async fn machine(
    modules: &str,
    run: impl FnOnce(&Arc<Server>, &Arc<World>, &CrafterBlockEntity) -> Check,
) -> Check {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [_bedrock, java], client) =
        mixed_content_session(&directory, modules).await;
    world.level.save_enabled.store(false, Ordering::Relaxed);
    let source = place_crafter(&world, POS);
    let result = run(&server, &world, &source);
    world.players.store(Arc::default());
    java.client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn cake(crafter: &CrafterBlockEntity) {
    for (slot, item) in [
        &Item::MILK_BUCKET,
        &Item::MILK_BUCKET,
        &Item::MILK_BUCKET,
        &Item::SUGAR,
        &Item::EGG,
        &Item::SUGAR,
        &Item::WHEAT,
        &Item::WHEAT,
        &Item::WHEAT,
    ]
    .into_iter()
    .enumerate()
    {
        crafter.set_stack(slot, ItemStack::new(1, item));
    }
}

#[test]
fn crafter_pulse_disabled_mask_excludes_occupied_slots_after_load() {
    let source = CrafterBlockEntity::new(POS);
    source.set_stack(0, ItemStack::new(2, &Item::STICK));
    let mut nbt = NbtCompound::new();
    source.write_nbt(&mut nbt);
    nbt.put("disabled_slots", NbtTag::IntArray(vec![0, 1, 1, -1, 9]));
    let restored = CrafterBlockEntity::from_nbt(&nbt, POS);
    assert_eq!(restored.count(&Item::STICK), 2);
    assert!(!restored.is_slot_disabled(0));
    assert!(restored.is_slot_disabled(1));
    assert_eq!(restored.get_redstone_signal(), 2);
    assert_eq!(
        restored
            .bedrock_block_actor_data(Block::CRAFTER.default_state.id)
            .and_then(|data| data.get_short("disabled_slots")),
        Some(2)
    );
}

fn two_slots(crafter: &CrafterBlockEntity) {
    for i in 0..9 {
        if i != 0 && i != 2 {
            crafter.set_slot_state(i, false);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_hopper_balances_every_eight_ticks() -> Check {
    machine("all", |_, world, source| {
        two_slots(source);
        place(world, POS.up(), Block::HOPPER.default_state.id);
        let hopper = Arc::new(HopperBlockEntity::new(POS.up(), FacingHopper::Down));
        world.add_block_entity(hopper.clone());
        hopper.set_stack(0, ItemStack::new(4, &Item::OAK_LOG));
        for tick in 0u8..=24 {
            hopper.tick(world);
            let count = 1 + tick / 8;
            assert_eq!(source.count(&Item::OAK_LOG), count, "tick {tick}");
            assert_eq!(source.get_stack(0).item_count, count.div_ceil(2));
            assert_eq!(source.get_stack(2).item_count, count / 2);
            assert_eq!(hopper.count(&Item::OAK_LOG), 4 - count);
        }
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_chain_balances_four_planks() -> Check {
    machine("all", |_, world, source| {
        source.set_stack(0, ItemStack::new(1, &Item::OAK_LOG));
        let target = place_crafter(world, POS.east());
        two_slots(&target);
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert!(source.is_empty());
        assert_eq!(target.count(&Item::OAK_PLANKS), 4);
        assert_eq!(target.get_stack(0).item_count, 2);
        assert_eq!(target.get_stack(2).item_count, 2);
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_one_craft_per_rising_edge_and_returns_buckets() -> Check {
    machine("all", |_, world, source| {
        let target = barrel(world);
        let chunk = world
            .level
            .loaded_chunks
            .get(&POS.chunk_position())
            .ok_or("missing chunk")?
            .value()
            .clone();
        let update = || {
            CrafterBlock.on_neighbor_update(OnNeighborUpdateArgs {
                world,
                position: &POS,
                block: &Block::CRAFTER,
                source_block: &Block::REDSTONE_BLOCK,
                notify: true,
            });
        };
        cake(source);
        for pulse in 1..=2 {
            place(world, POS.west(), Block::REDSTONE_BLOCK.default_state.id);
            update();
            assert!(source.is_triggered());
            assert_eq!(source.count(&Item::MILK_BUCKET), 3);
            assert_eq!(target.count(&Item::CAKE), pulse - 1);
            assert_eq!(target.count(&Item::BUCKET), 3 * (pulse - 1));
            // Power is applied at tick zero. The first step_tick completes tick one.
            for elapsed in 1..=13 {
                update();
                for tick in chunk.block_ticks.step_tick() {
                    if tick.position == POS && tick.value == &Block::CRAFTER {
                        CrafterBlock.on_scheduled_tick(OnScheduledTickArgs {
                            world,
                            position: &POS,
                            block: &Block::CRAFTER,
                        });
                    }
                }
                let made = pulse - u8::from(elapsed < 4);
                assert_eq!(
                    target.count(&Item::CAKE),
                    made,
                    "pulse {pulse}, tick {elapsed}"
                );
                assert_eq!(target.count(&Item::BUCKET), 3 * made);
                if elapsed == 4 {
                    assert!(source.is_empty());
                    // Reload while powered. Only the next rising edge may use this recipe.
                    cake(source);
                } else {
                    assert_eq!(source.count(&Item::MILK_BUCKET), 3);
                }
                source.tick(world);
            }
            assert_eq!(source.count(&Item::MILK_BUCKET), 3);
            assert_eq!(source.crafting_ticks_remaining.load(Ordering::Relaxed), 0);
            assert!(world.entities.load().is_empty());
            place(world, POS.west(), Block::AIR.default_state.id);
            update();
            assert!(!source.is_triggered());
        }
        Ok(())
    })
    .await
}

struct EditCraft(AtomicUsize);

impl EventHandler<CrafterCraftEvent> for EditCraft {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CrafterCraftEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                event.cancelled = true;
            } else if let Some(owner) = event.world.get_block_entity(&POS)
                && let Some(source) = owner.as_any().downcast_ref::<CrafterBlockEntity>()
            {
                source.set_stack(0, ItemStack::new(7, &Item::STICK));
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_cancel_or_replaced_input_does_not_consume() -> Check {
    machine("all", |server, world, source| {
        let target = barrel(world);
        source.set_stack(0, ItemStack::new(1, &Item::OAK_LOG));
        let edit = Arc::new(EditCraft(AtomicUsize::new(0)));
        server.plugin_manager.register::<CrafterCraftEvent, _>(
            edit.clone(),
            EventPriority::Normal,
            true,
        );
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(source.count(&Item::OAK_LOG), 1);
        assert_eq!(source.crafting_ticks_remaining.load(Ordering::Relaxed), 0);
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(edit.0.load(Ordering::Relaxed), 2);
        assert_eq!(source.count(&Item::STICK), 7);
        assert!(target.is_empty());
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

struct DenyDrop {
    seen: AtomicUsize,
    deny: usize,
}

impl EventHandler<EntitySpawnEvent> for DenyDrop {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.cancelled = self.seen.fetch_add(1, Ordering::Relaxed) == self.deny;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_late_bucket_veto_prevents_partial_spill() -> Check {
    machine("all", |server, world, source| {
        cake(source);
        let guard = Arc::new(DenyDrop {
            seen: AtomicUsize::new(0),
            deny: 1,
        });
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            guard.clone(),
            EventPriority::Normal,
            true,
        );
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(guard.seen.load(Ordering::Relaxed), 2);
        assert!(world.entities.load().is_empty());
        assert_eq!(source.count(&Item::MILK_BUCKET), 3);
        assert_eq!(source.count(&Item::SUGAR), 2);
        assert_eq!(source.count(&Item::WHEAT), 3);
        assert_eq!(source.count(&Item::EGG), 1);
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert!(source.is_empty());
        let drops = world.entities.load();
        let mut items = Vec::new();
        for entity in drops.iter() {
            let drop = entity
                .cast_any()
                .downcast_ref::<ItemEntity>()
                .ok_or("missing item drop")?;
            let stack = drop
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            items.push((stack.item.id, stack.item_count));
        }
        assert_eq!(
            items,
            [
                (Item::CAKE.id, 1),
                (Item::BUCKET.id, 1),
                (Item::BUCKET.id, 1),
                (Item::BUCKET.id, 1)
            ]
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_denied_overflow_keeps_partial_destination_and_input() -> Check {
    machine("all", |server, world, source| {
        source.set_stack(0, ItemStack::new(1, &Item::OAK_LOG));
        let target = barrel(world);
        target.set_stack(0, ItemStack::new(63, &Item::OAK_PLANKS));
        for slot in 1..target.size() {
            target.set_stack(slot, ItemStack::new(64, &Item::STONE));
        }
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            Arc::new(DenyDrop {
                seen: AtomicUsize::new(0),
                deny: 0,
            }),
            EventPriority::Normal,
            true,
        );
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(target.count(&Item::OAK_PLANKS), 63);
        assert_eq!(source.count(&Item::OAK_LOG), 1);
        assert!(world.entities.load().is_empty());
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(target.count(&Item::OAK_PLANKS), 64);
        assert!(source.is_empty());
        let drops = world.entities.load();
        assert_eq!(drops.len(), 1);
        let drop = drops[0]
            .cast_any()
            .downcast_ref::<ItemEntity>()
            .ok_or("missing item drop")?;
        let stack = drop
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!((stack.item.id, stack.item_count), (Item::OAK_PLANKS.id, 3));
        Ok(())
    })
    .await
}

struct OverrideResult(AtomicUsize);

impl EventHandler<CrafterCraftEvent> for OverrideResult {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut CrafterCraftEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            event.result = if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                ItemStack::new(1, &Item::DIAMOND_HELMET)
            } else {
                ItemStack::new(5, &Item::STICK)
            };
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_partial_pack_rejects_inactive_override_and_supplies_hopper() -> Check {
    machine("item.crafter,item.hopper", |server, world, source| {
        assert!(!server.content.item(&Item::DIAMOND_HELMET));
        place(world, POS.east(), Block::HOPPER.default_state.id);
        let receiver = Arc::new(HopperBlockEntity::new(POS.east(), FacingHopper::Down));
        world.add_block_entity(receiver.clone());
        source.set_stack(0, ItemStack::new(1, &Item::OAK_LOG));
        let edit = Arc::new(OverrideResult(AtomicUsize::new(0)));
        server.plugin_manager.register::<CrafterCraftEvent, _>(
            edit.clone(),
            EventPriority::Normal,
            true,
        );
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert_eq!(edit.0.load(Ordering::Relaxed), 1);
        assert!(receiver.is_empty());
        assert_eq!(source.count(&Item::OAK_LOG), 1);
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        assert!(source.is_empty());
        assert_eq!(receiver.count(&Item::STICK), 5);
        assert_eq!(receiver.cooldown_time.load(Ordering::Relaxed), 8);
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

struct ChangeFront;

impl EventHandler<EntitySpawnEvent> for ChangeFront {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // Replacing a barrel can retain its exact block state.
            event
                .world
                .add_block_entity(Arc::new(BarrelBlockEntity::new(POS.east())));
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crafter_pulse_replaced_destination_cannot_receive_returned_items() -> Check {
    machine("all", |server, world, source| {
        let old = barrel(world);
        for slot in 1..old.size() {
            old.set_stack(slot, ItemStack::new(64, &Item::STONE));
        }
        cake(source);
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            Arc::new(ChangeFront),
            EventPriority::Normal,
            true,
        );
        CrafterBlock::dispense_from(world, &POS, &Block::CRAFTER);
        let owner = world
            .get_block_entity(&POS.east())
            .ok_or("missing barrel")?;
        let live = owner
            .as_any()
            .downcast_ref::<BarrelBlockEntity>()
            .ok_or("changed block type")?;
        assert!(!std::ptr::eq(live, old.as_ref()));
        assert!(live.is_empty());
        assert!(old.get_stack(0).is_empty());
        assert_eq!(source.count(&Item::MILK_BUCKET), 3);
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

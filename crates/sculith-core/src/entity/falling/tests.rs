use crate::{
    block::{
        OnScheduledTickArgs,
        entities::{BlockEntity, brushable_block::BrushableBlockBlockEntity},
    },
    entity::{EntityBase, r#type::load_entity_from_nbt},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::position::BlockPos;
use sculith_world::{block::BlockStateCodec, world::BlockFlags};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const SOURCE: BlockPos = BlockPos::new(10, 99, 10);

struct Intervene(AtomicU8);
impl EventHandler<EntitySpawnEvent> for Intervene {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::FALLING_BLOCK.id.to_string() {
                match self.0.load(Relaxed) {
                    1 => event.cancelled = true,
                    2 => {
                        event.world.set_block_state(
                            &SOURCE.down(),
                            Block::STONE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    3 => treasure(&event.world, &Item::DIAMOND),
                    _ => {}
                }
            }
        })
    }
}

fn treasure(world: &World, item: &'static Item) {
    let mut stack = NbtCompound::new();
    ItemStack::new(1, item).write_item_stack(&mut stack);
    let mut tag = NbtCompound::new();
    tag.put_compound("item", stack);
    world.add_block_entity(Arc::new(BrushableBlockBlockEntity::from_nbt(&tag, SOURCE)));
}

fn check_fall(world: &Arc<World>, block: &Block) -> Result {
    world
        .block_registry
        .block_behaviour(block.id)
        .ok_or("missing falling behaviour")?
        .on_scheduled_tick(OnScheduledTickArgs {
            world,
            block,
            position: &SOURCE,
        });
    Ok(())
}

fn falling(world: &World) -> Option<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .find(|actor| {
            actor.get_entity().entity_type == &EntityType::FALLING_BLOCK
                && !actor.get_entity().is_removed()
        })
        .cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_or_changed_brushable_fall_keeps_the_current_actor() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let plugin = Arc::new(Intervene(AtomicU8::new(1)));
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        plugin.clone(),
        EventPriority::Normal,
        true,
    );
    let block = &Block::SUSPICIOUS_SAND;
    world.set_block_state(&SOURCE, block.default_state.id, BlockFlags::NOTIFY_ALL);
    treasure(&world, &Item::EMERALD);
    for (mode, item) in [
        (1, &Item::EMERALD),
        (2, &Item::EMERALD),
        (3, &Item::DIAMOND),
    ] {
        plugin.0.store(mode, Relaxed);
        world.set_block_state(
            &SOURCE.down(),
            Block::AIR.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        check_fall(&world, block)?;
        assert_eq!(world.get_block(&SOURCE), block);
        let saved = world
            .get_block_entity_nbt(&SOURCE)
            .ok_or("lost buried actor")?;
        assert_eq!(
            saved
                .get_compound("item")
                .and_then(ItemStack::read_item_stack)
                .ok_or("lost buried item")?
                .item,
            item
        );
        assert!(falling(&world).is_none());
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspicious_material_shatters_without_loot_while_ordinary_sand_lands() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let landing = SOURCE.down().down();
    world.set_block_state(
        &landing.down(),
        Block::STONE.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    for block in [
        &Block::SUSPICIOUS_SAND,
        &Block::SUSPICIOUS_GRAVEL,
        &Block::SAND,
    ] {
        let suspicious = block != &Block::SAND;
        world.set_block_state(&SOURCE, block.default_state.id, BlockFlags::NOTIFY_ALL);
        if suspicious {
            treasure(&world, &Item::EMERALD);
        }
        check_fall(&world, block)?;
        assert_eq!(world.get_block(&SOURCE), &Block::AIR);
        assert!(world.get_block_entity(&SOURCE).is_none());
        let actor = falling(&world).ok_or("falling entity not spawned")?;
        if suspicious {
            let mut saved = NbtCompound::new();
            actor.write_nbt(&mut saved);
            let loaded = load_entity_from_nbt(&saved, actor.get_entity().pos.load(), &world)
                .ok_or("cannot restore falling entity")?;
            let mut restored = NbtCompound::new();
            loaded.write_nbt(&mut restored);
            assert_eq!(
                restored
                    .get_compound("BlockState")
                    .and_then(BlockStateCodec::state_from_nbt),
                Some(block.default_state.id)
            );
            assert_eq!(
                loaded.get_entity().data.load(Relaxed),
                i32::from(block.default_state.id.as_u16())
            );
            assert!(restored.get_compound("TileEntityData").is_none());
        }
        for _ in 0..40 {
            if actor.get_entity().is_removed() {
                break;
            }
            actor.tick(actor.as_ref(), &server);
        }
        assert!(actor.get_entity().is_removed());
        let expected = if suspicious {
            &Block::AIR
        } else {
            &Block::SAND
        };
        assert_eq!(world.get_block(&landing), expected);
        assert!(world.get_block_entity(&landing).is_none());
        assert!(
            world
                .entities
                .load()
                .iter()
                .all(|entity| entity.get_item_entity().is_none())
        );
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

mod speleothems {
    use super::{Result, SOURCE, check_fall, falling};
    use crate::{
        block::{OnScheduledTickArgs, RandomTickArgs},
        entity::{
            EntityBase,
            r#type::{from_type, load_entity_from_nbt},
        },
        net::bedrock::mixed_content_session,
        plugin::{
            BoxFuture, EventHandler, EventPriority,
            api::events::{
                block::block_break::BlockBreakEvent,
                entity::{
                    entity_damage::EntityDamageEvent, entity_spawn::EntitySpawnEvent,
                    item_spawn::ItemSpawnEvent,
                },
            },
        },
        server::Server,
        world::World,
    };
    use sculith_data::{
        Block, BlockStateId,
        block_properties::{IcicleLikeProperties, SpeleothemThickness, VerticalDirection},
        damage::DamageType,
        data_component_impl::EquipmentSlot,
        entity::EntityType,
        item::Item,
        item_stack::ItemStack,
    };
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::position::BlockPos;
    use sculith_world::{block::BlockStateCodec, world::BlockFlags};
    use std::sync::{
        Arc, PoisonError,
        atomic::{AtomicU8, Ordering::Relaxed},
    };
    use uuid::Uuid;

    fn ice(tip: VerticalDirection, thickness: SpeleothemThickness, wet: bool) -> BlockStateId {
        IcicleLikeProperties {
            attached: true,
            thickness,
            vertical_direction: tip,
            waterlogged: wet,
        }
        .to_state_id(&Block::ICICLE)
    }

    fn put(world: &Arc<World>, pos: BlockPos, state: BlockStateId) {
        world.set_block_state(&pos, state, BlockFlags::UPDATE_KNOWN_SHAPE);
    }

    fn icicle_due_next_tick(world: &World) -> bool {
        world
            .level
            .get_tick_data(&rustc_hash::FxHashSet::default(), 0)
            .block_ticks
            .iter()
            .any(|tick| tick.position == SOURCE && tick.value == &Block::ICICLE)
    }

    fn drops(world: &World) -> usize {
        world
            .entities
            .load()
            .iter()
            .filter(|entity| !entity.get_entity().is_removed())
            .filter_map(|entity| entity.get_item_entity())
            .map(|item| {
                let stack = item
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                assert_eq!(stack.item, &Item::ICICLE);
                usize::from(stack.item_count)
            })
            .sum()
    }

    fn land(server: &Server, actor: &dyn EntityBase) {
        for _ in 0..60 {
            if actor.get_entity().is_removed() {
                break;
            }
            actor.tick(actor, server);
        }
        assert!(actor.get_entity().is_removed());
        actor.tick(actor, server);
    }

    struct Gates(AtomicU8);

    impl EventHandler<EntitySpawnEvent> for Gates {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntitySpawnEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.entity_type == EntityType::FALLING_BLOCK.id.to_string() {
                    match self.0.load(Relaxed) {
                        1 => event.cancelled = true,
                        2 => put(&event.world, SOURCE, Block::STONE.default_state.id),
                        3 => put(&event.world, SOURCE.up(), Block::STONE.default_state.id),
                        _ => {}
                    }
                } else if event.entity_type == EntityType::ITEM.id.to_string()
                    && self.0.load(Relaxed) == 4
                {
                    event.cancelled = true;
                }
            })
        }
    }

    impl EventHandler<ItemSpawnEvent> for Gates {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut ItemSpawnEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if self.0.load(Relaxed) == 5 {
                    event.cancelled = true;
                }
            })
        }
    }

    impl EventHandler<EntityDamageEvent> for Gates {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut EntityDamageEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if self.0.load(Relaxed) == 6 && event.damage_type == DamageType::FALLING_STALACTITE
                {
                    event.cancelled = true;
                }
            })
        }
    }

    impl EventHandler<BlockBreakEvent> for Gates {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut BlockBreakEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if self.0.load(Relaxed) == 7 && event.block == &Block::ICICLE {
                    event.cancelled = true;
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn support_loss_rechecks_hooks_and_keeps_water_out_of_the_actor() -> Result {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _, client) = mixed_content_session(&dir, "all").await;
        let plugin = Arc::new(Gates(AtomicU8::new(0)));
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            plugin.clone(),
            EventPriority::Normal,
            true,
        );
        let wet = ice(VerticalDirection::Down, SpeleothemThickness::Tip, true);
        let dry = ice(VerticalDirection::Down, SpeleothemThickness::Tip, false);
        let stone = Block::STONE.default_state.id;
        put(&world, SOURCE.up(), stone);
        put(&world, SOURCE, wet);
        world.set_block_state(&SOURCE.up(), BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
        assert_eq!(world.get_block_state_id(&SOURCE), wet);
        assert!(world.is_block_tick_scheduled(&SOURCE, &Block::ICICLE));
        assert!(!icicle_due_next_tick(&world));
        assert!(icicle_due_next_tick(&world));
        assert!(falling(&world).is_none());
        for mode in 1..=3 {
            put(&world, SOURCE, wet);
            plugin.0.store(mode, Relaxed);
            check_fall(&world, &Block::ICICLE)?;
            assert_eq!(
                world.get_block_state_id(&SOURCE),
                if mode == 2 { stone } else { wet }
            );
            assert!(falling(&world).is_none());
            assert_eq!(drops(&world), 0);
        }
        // The restored ceiling was present before this tick. A pending fall still runs.
        plugin.0.store(0, Relaxed);
        check_fall(&world, &Block::ICICLE)?;
        assert_eq!(world.get_block(&SOURCE), &Block::WATER);
        let actor = falling(&world).ok_or("missing wet-source falling icicle")?;
        assert_eq!(
            actor.get_entity().data.load(Relaxed),
            i32::from(dry.as_u16())
        );
        actor.tick(actor.as_ref(), &server);
        let mut saved = NbtCompound::new();
        actor.write_nbt(&mut saved);
        assert_eq!(saved.get_int("Time"), Some(1));
        assert_eq!(saved.get_bool("HurtEntities"), Some(true));
        assert_eq!(saved.get_float("FallHurtAmount"), Some(6.0));
        let loaded = load_entity_from_nbt(&saved, actor.get_entity().pos.load(), &world)
            .ok_or("cannot restore falling ice")?;
        let mut restored = NbtCompound::new();
        loaded.write_nbt(&mut restored);
        assert_eq!(
            restored
                .get_compound("BlockState")
                .and_then(BlockStateCodec::state_from_nbt),
            Some(dry)
        );
        assert_eq!(restored.get_int("Time"), Some(1));
        assert_eq!(
            restored.get_double("fall_distance"),
            saved.get_double("fall_distance")
        );
        assert_eq!(restored.get_bool("HurtEntities"), Some(true));
        assert_eq!(restored.get_int("FallHurtMax"), Some(40));
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn spike_impact_matches_bedrock_1_26_71_level_events() {
        use crate::entity::falling::FallingEntity;
        use sculith_util::math::vector3::Vector3;

        for (block, expected) in [
            (&Block::ICICLE, -1_905_243_028),
            (&Block::POINTED_DRIPSTONE, 1_659_726_445),
            (&Block::SULFUR_SPIKE, -1_334_289_858),
        ] {
            let pos = BlockPos::new(-34, 200, 10);
            let events = FallingEntity::bedrock_impact(block, pos);
            for (event, id) in events.into_iter().zip([2021, 1064]) {
                assert_eq!(event.event_id.0, id);
                assert_eq!(event.data.0, expected);
                assert_eq!(event.position, Vector3::new(-34.0, 200.0, 10.0));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chain_hurts_only_at_the_tip_and_drops_once_per_section() -> Result {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _, client) = mixed_content_session(&dir, "all").await;
        let base = SOURCE.up_height(2);
        let landing = SOURCE.down_height(4);
        put(&world, landing.down(), Block::STONE.default_state.id);
        let golem = from_type(
            &EntityType::IRON_GOLEM,
            landing.to_f64(),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(golem.clone()));
        let living = golem.get_living_entity().ok_or("golem has no health")?;
        let initial = living.health.load();
        for (pos, part) in [
            (base, SpeleothemThickness::Base),
            (SOURCE.up(), SpeleothemThickness::Frustum),
            (SOURCE, SpeleothemThickness::Tip),
        ] {
            put(&world, pos, ice(VerticalDirection::Down, part, false));
        }
        let block = &Block::ICICLE;
        world
            .block_registry
            .block_behaviour(block.id)
            .ok_or("missing icicle")?
            .on_scheduled_tick(OnScheduledTickArgs {
                world: &world,
                block,
                position: &base,
            });
        let actors: Vec<_> = world
            .entities
            .load()
            .iter()
            .filter(|actor| actor.get_entity().entity_type == &EntityType::FALLING_BLOCK)
            .cloned()
            .collect();
        assert_eq!(actors.len(), 3);
        for actor in actors {
            let mut tag = NbtCompound::new();
            actor.write_nbt(&mut tag);
            assert_eq!(
                tag.get_bool("HurtEntities"),
                Some(actor.get_entity().block_pos.load() == SOURCE)
            );
            land(&server, actor.as_ref());
        }
        assert_eq!(initial - living.health.load(), 18.0);
        assert_eq!(drops(&world), 3);
        assert_eq!(world.get_block(&landing), &Block::AIR);
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    fn check_drop_flags(server: &Server, world: &Arc<World>, expected: usize) -> Result {
        for (rule, drop_item, cancel_drop) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            world.level_info.rcu(|info| {
                let mut next = (**info).clone();
                next.game_rules.entity_drops = rule;
                next
            });
            put(
                world,
                SOURCE,
                ice(VerticalDirection::Down, SpeleothemThickness::Tip, false),
            );
            check_fall(world, &Block::ICICLE)?;
            let actor = falling(world).ok_or("missing tip for drop flags")?;
            let mut saved = NbtCompound::new();
            actor.write_nbt(&mut saved);
            saved.put_bool("DropItem", drop_item);
            saved.put_bool("CancelDrop", cancel_drop);
            actor.read_custom_nbt(&saved);
            land(server, actor.as_ref());
            assert_eq!(drops(world), expected);
        }
        let below = BlockPos::new(SOURCE.0.x, world.get_bottom_y() - 1, SOURCE.0.z);
        assert!(!super::super::FallingEntity::fall_speleothem(
            world,
            below,
            ice(VerticalDirection::Down, SpeleothemThickness::Tip, false),
            6.0,
        ));
        assert!(falling(world).is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn impact_respects_armor_damage_and_both_drop_vetoes() -> Result {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _, client) = mixed_content_session(&dir, "all").await;
        let plugin = Arc::new(Gates(AtomicU8::new(0)));
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            plugin.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<EntityDamageEvent, _>(
            plugin.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<ItemSpawnEvent, _>(
            plugin.clone(),
            EventPriority::Normal,
            true,
        );
        let landing = SOURCE.down_height(11);
        put(&world, landing.down(), Block::STONE.default_state.id);
        let mut expected_drops = 0;
        for mode in [4, 5, 6, 0] {
            plugin.0.store(mode, Relaxed);
            let golem = from_type(
                &EntityType::IRON_GOLEM,
                landing.to_f64(),
                &world,
                Uuid::new_v4(),
            );
            assert!(world.spawn_entity(golem.clone()));
            if mode == 0 {
                golem
                    .get_mob()
                    .ok_or("missing golem mob")?
                    .get_mob_entity()
                    .set_item_slot_and_drop_when_killed(
                        &EquipmentSlot::HEAD,
                        ItemStack::new(1, &Item::IRON_HELMET),
                    );
            }
            let living = golem.get_living_entity().ok_or("golem has no health")?;
            let initial = living.health.load();
            put(
                &world,
                SOURCE,
                ice(VerticalDirection::Down, SpeleothemThickness::Tip, false),
            );
            check_fall(&world, &Block::ICICLE)?;
            let actor = falling(&world).ok_or("missing falling tip")?;
            land(&server, actor.as_ref());
            let damage = initial - living.health.load();
            match mode {
                6 => assert_eq!(damage, 0.0),
                0 => assert!(damage > 0.0 && damage <= 30.0),
                _ => assert_eq!(damage, 40.0),
            }
            expected_drops += usize::from(!matches!(mode, 4 | 5));
            assert_eq!(drops(&world), expected_drops);
            golem.get_entity().remove();
        }
        check_drop_flags(&server, &world, expected_drops)?;
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standing_and_melting_icicles_use_the_break_hook() -> Result {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, _, client) = mixed_content_session(&dir, "all").await;
        let plugin = Arc::new(Gates(AtomicU8::new(7)));
        server.plugin_manager.register::<BlockBreakEvent, _>(
            plugin.clone(),
            EventPriority::Normal,
            true,
        );
        let block = &Block::ICICLE;
        let behaviour = world
            .block_registry
            .block_behaviour(block.id)
            .ok_or("missing icicle")?;
        let up = ice(VerticalDirection::Up, SpeleothemThickness::Tip, false);
        put(&world, SOURCE.down(), Block::STONE.default_state.id);
        put(&world, SOURCE, up);
        world.set_block_state(&SOURCE.down(), BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
        assert!(world.is_block_tick_scheduled(&SOURCE, block));
        assert!(icicle_due_next_tick(&world));
        check_fall(&world, block)?;
        assert_eq!(world.get_block_state_id(&SOURCE), up);
        plugin.0.store(0, Relaxed);
        check_fall(&world, block)?;
        assert_eq!(world.get_block(&SOURCE), &Block::AIR);
        assert!(falling(&world).is_none());
        let down = ice(VerticalDirection::Down, SpeleothemThickness::Tip, false);
        put(&world, SOURCE.down(), Block::MAGMA_BLOCK.default_state.id);
        put(&world, SOURCE, down);
        put(&world, SOURCE.up(), Block::PACKED_ICE.default_state.id);
        let tick = || {
            behaviour.random_tick(RandomTickArgs {
                world: &world,
                block,
                position: &SOURCE,
            });
        };
        tick();
        assert_eq!(world.get_block_state_id(&SOURCE), down);
        put(
            &world,
            SOURCE.up(),
            ice(VerticalDirection::Down, SpeleothemThickness::Frustum, false),
        );
        plugin.0.store(7, Relaxed);
        tick();
        assert_eq!(world.get_block_state_id(&SOURCE), down);
        plugin.0.store(0, Relaxed);
        tick();
        assert_eq!(world.get_block(&SOURCE), &Block::AIR);
        assert!(falling(&world).is_none());
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
        Ok(())
    }
}

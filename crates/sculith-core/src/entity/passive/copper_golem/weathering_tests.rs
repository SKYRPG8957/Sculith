use super::{
    CopperGolemEntity, EntityBase, EntityType, EquipmentSlot, Item, ItemStack, Mob, WeatherState,
    antenna_tests::run,
};
use crate::{
    block::{
        BlockHitResult, entities::copper_golem_statue::CopperGolemStatueBlockEntity,
        registry::BlockActionResult,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
};
use sculith_data::{
    Block, BlockDirection,
    block_properties::{CopperGolemStatueLikeProperties, HorizontalFacing},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicU8, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const STAND: BlockPos = BlockPos::new(10, 100, 10);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_weathering_preserves_wax_and_absolute_world_deadlines() -> Result {
    run("mob_copper_golem", |_, world, _, golem| {
        let now = world.get_world_age();
        let deadline = || golem.next_weathering_tick.load(Relaxed);
        golem.post_tick();
        let first = deadline();
        assert!((504_000..=552_000).contains(&(first - now)));
        let mut nbt = NbtCompound::new();
        golem.mob_write_nbt(&mut nbt);
        golem.next_weathering_tick.store(-2, Relaxed);
        let clock = |age| {
            world
                .level_time
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .world_age = age;
        };
        clock(first + 1);
        golem.post_tick();
        assert_eq!(deadline(), -2);
        assert_eq!(golem.get_weather_state(), WeatherState::Unaffected);
        golem.mob_read_nbt(&nbt);
        assert_eq!(deadline(), first);
        clock(first - 1);
        golem.post_tick();
        assert_eq!(golem.get_weather_state(), WeatherState::Unaffected);
        clock(first);
        golem.post_tick();
        assert_eq!(golem.get_weather_state(), WeatherState::Exposed);
        let next = deadline();
        assert!((504_000..=552_000).contains(&(next - first)));
        clock(next + 10);
        golem.post_tick();
        assert_eq!(golem.get_weather_state(), WeatherState::Weathered);
        let last = deadline();
        assert!((504_000..=552_000).contains(&(last - next)));
        let pos = golem.get_entity().block_pos.load();
        world.set_block_state(&pos, Block::STONE.default_state.id, BlockFlags::NOTIFY_ALL);
        clock(last);
        golem.post_tick();
        assert_eq!(deadline(), 0);
        assert_eq!(golem.get_weather_state(), WeatherState::Oxidized);
        assert_eq!(world.get_block(&pos), &Block::STONE);
        assert!(!golem.get_entity().is_removed());
        Ok(())
    })
    .await
}

#[derive(Default)]
struct Gate(AtomicU8);

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::ITEM.id.to_string() {
                match self.0.load(Relaxed) {
                    3 => event.cancelled = true,
                    4 => {
                        event.world.set_block_state(
                            &BlockPos::new(9, 100, 10),
                            Block::STONE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    _ => (),
                }
            }
            if event.entity_type == EntityType::COPPER_GOLEM.id.to_string() {
                match self.0.load(Relaxed) {
                    1 => event.cancelled = true,
                    2 => {
                        event.world.set_block_state(
                            &STAND,
                            Block::STONE.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                    _ => (),
                }
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_statue_revive_needs_a_matching_block_and_an_approved_spawn() -> Result {
    for (index, modules) in ["item.iron_axe,item.copper_golem_statue", "mob_copper_golem"]
        .iter()
        .enumerate()
    {
        let root = tempfile::tempdir()?;
        crate::content::install_for_test(&root)?;
        let (server, world, players, client) = mixed_content_session(&root, modules).await;
        let player = &players[index];
        player.gamemode.store(GameMode::Survival);
        player
            .inventory
            .set_stack_in_hand(Hand::Right, ItemStack::new(1, &Item::IRON_AXE));
        let block = &Block::COPPER_GOLEM_STATUE;
        let mut props = CopperGolemStatueLikeProperties::default(block);
        props.facing = HorizontalFacing::West;
        props.waterlogged = true;
        let state = props.to_state_id(block);
        let place = || {
            world.set_block_state(&STAND, state, BlockFlags::NOTIFY_ALL);
            let statue = CopperGolemStatueBlockEntity::new(STAND);
            *statue
                .custom_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some("주석".into());
            world.add_block_entity(Arc::new(statue));
        };
        let use_axe = || {
            let mut tool = player.inventory.get_stack_in_hand(Hand::Right);
            let result = world.block_registry.use_with_item(
                block,
                player,
                &STAND,
                &BlockHitResult {
                    face: &BlockDirection::West,
                    cursor_pos: &Vector3::new(0.0, 0.5, 0.5),
                },
                &mut tool,
                &EquipmentSlot::MAIN_HAND,
                &server,
                &world,
            );
            (result, tool.get_damage())
        };
        let gate = Arc::new(Gate::default());
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            gate.clone(),
            EventPriority::Normal,
            true,
        );
        place();
        gate.0.store(1, Relaxed);
        let (result, damage) = use_axe();
        assert!(result == BlockActionResult::Fail);
        assert_eq!(damage, 0);
        assert_eq!(world.get_block_state_id(&STAND), state);
        assert!(world.entities.load().is_empty());
        if index != 0 {
            gate.0.store(2, Relaxed);
            let (result, damage) = use_axe();
            assert!(result == BlockActionResult::Fail);
            assert_eq!(damage, 0);
            assert_eq!(world.get_block(&STAND), &Block::STONE);
            assert!(world.entities.load().is_empty());
            gate.0.store(0, Relaxed);
            place();
            let (result, damage) = use_axe();
            assert!(result == BlockActionResult::Success);
            assert_eq!(damage, 1);
            assert_eq!(world.get_block(&STAND), &Block::WATER);
            let actors = world.entities.load_full();
            assert_eq!(actors.len(), 1);
            let golem = actors.first().ok_or("no golem")?;
            let actor = golem.get_entity();
            assert_eq!(actor.entity_type, &EntityType::COPPER_GOLEM);
            assert!(golem.cast_any().is::<CopperGolemEntity>());
            assert_eq!(actor.get_horizontal_facing(), HorizontalFacing::West);
            assert_eq!(
                actor
                    .custom_name
                    .load_full()
                    .as_ref()
                    .clone()
                    .map(sculith_util::text::TextComponent::get_text),
                Some("주석".into())
            );
        }
        world.players.store(Arc::default());
        players[1]
            .client
            .java()
            .ok_or("missing second client")?
            .close();
        client.close().await;
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_statue_settles_name_flower_and_cargo_only_when_all_drops_are_approved() -> Result {
    use crate::block::entities::BlockEntity;
    use sculith_util::text::TextComponent;
    run("mob_copper_golem", |server, world, _, golem| {
        let actor = golem.get_entity();
        let pos = actor.block_pos.load();
        actor.set_rotation(90.0, 0.0);
        actor.set_custom_name(TextComponent::text("Honey"));
        world.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
        world.set_block_state(
            &BlockPos::new(pos.0.x, pos.0.y - 1, pos.0.z),
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        golem.set_weather_state(WeatherState::Oxidized);
        golem.next_weathering_tick.store(-2, Relaxed);
        golem.mob_entity.set_item_slot(
            &EquipmentSlot::MAIN_HAND,
            ItemStack::new(7, &Item::HONEYCOMB),
        );
        golem.mob_entity.set_item_slot(
            &super::EQUIPMENT_SLOT_ANTENNA,
            ItemStack::new(1, &Item::POPPY),
        );
        let deny = Arc::new(Gate::default());
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            deny.clone(),
            EventPriority::Normal,
            true,
        );
        assert!(!golem.try_statue(world));
        golem.next_weathering_tick.store(0, Relaxed);
        for mode in [3, 4] {
            deny.0.store(mode, Relaxed);
            assert!(!golem.try_statue(world));
            assert!(!actor.is_removed());
            assert!(golem.ready_for_shearing());
            assert_eq!(world.entities.load().len(), 1);
            assert_eq!(
                golem
                    .mob_entity
                    .living_entity
                    .entity_equipment
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&EquipmentSlot::MAIN_HAND)
                    .item
                    .id,
                Item::HONEYCOMB.id
            );
            if mode == 4 {
                assert_eq!(world.get_block(&pos), &Block::STONE);
                world.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
            }
        }
        deny.0.store(0, Relaxed);
        assert!(golem.try_statue(world));
        assert!(actor.is_removed());
        assert!(!golem.try_statue(world));
        assert_eq!(world.get_block(&pos), &Block::OXIDIZED_COPPER_GOLEM_STATUE);
        assert_eq!(
            CopperGolemStatueLikeProperties::from_state_id(world.get_block_state_id(&pos)).facing,
            HorizontalFacing::West
        );
        let stored = world.get_block_entity(&pos).ok_or("missing named statue")?;
        let mut tag = NbtCompound::new();
        stored.write_nbt(&mut tag);
        let reloaded = CopperGolemStatueBlockEntity::from_nbt(&tag, pos);
        assert_eq!(
            reloaded
                .custom_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_deref(),
            Some("Honey")
        );
        let mut drops = world
            .entities
            .load()
            .iter()
            .filter_map(|actor| actor.get_item_entity())
            .map(|drop| {
                let stack = drop
                    .get_item_stack()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                (stack.item.id, stack.item_count)
            })
            .collect::<Vec<_>>();
        drops.sort_unstable();
        let mut wanted = [(Item::HONEYCOMB.id, 7), (Item::POPPY.id, 1)];
        wanted.sort_unstable();
        assert_eq!(drops, wanted);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copper_weathering_removes_one_layer_per_distinct_bolt() -> Result {
    use crate::entity::{Entity, lightning::LightningBoltEntity};
    run("mob_copper_golem", |_, world, _, golem| {
        let strike = || {
            LightningBoltEntity::new(Entity::new(
                world.clone(),
                golem.get_entity().pos.load(),
                &EntityType::LIGHTNING_BOLT,
            ))
        };
        let first = strike();
        golem.set_weather_state(WeatherState::Oxidized);
        golem.next_weathering_tick.store(0, Relaxed);
        golem.mob_on_lightning_strike(golem.as_ref(), &first);
        assert_eq!(golem.get_weather_state(), WeatherState::Weathered);
        assert_eq!(golem.next_weathering_tick.load(Relaxed), -1);
        golem.mob_on_lightning_strike(golem.as_ref(), &first);
        assert_eq!(golem.get_weather_state(), WeatherState::Weathered);
        golem.mob_on_lightning_strike(golem.as_ref(), &strike());
        assert_eq!(golem.get_weather_state(), WeatherState::Exposed);
        Ok(())
    })
    .await
}

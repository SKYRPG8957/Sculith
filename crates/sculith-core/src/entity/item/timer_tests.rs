use super::{ItemEntity, ItemTimerStep, RegionalItemStep};
use crate::{
    command::CommandSender,
    entity::{
        EntityBase, ai::test_support::world, mob::pick_up_nearby_items, player::Player,
        r#type::load_entity,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{item_despawn::ItemDespawnEvent, item_merge::ItemMergeEvent},
    },
    server::{Server, TickDeadline},
    world::{World, chunker::get_view_distance},
};
use sculith_data::{
    Block, data_component_impl::EquipmentSlot, entity::EntityType, item::Item,
    item_stack::ItemStack,
};
use sculith_inventory::{Clearable, Inventory};
use sculith_nbt::compound::NbtCompound;
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::{cylindrical_chunk_iterator::Cylindrical, world::BlockFlags};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

type Check = Result<(), Box<dyn std::error::Error>>;

/// `Age:-32768s`
const NEVER_DESPAWNS: i16 = i16::MIN;
/// `PickupDelay:32767s`
const NEVER_COLLECTED: i16 = i16::MAX;

fn timers(age: i16, pickup_delay: i16) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    nbt.put_short("Age", age);
    nbt.put_short("PickupDelay", pickup_delay);
    nbt
}

/// Loads a live stone item the way `/summon` and a saved chunk do.
fn load(world: &Arc<World>, mut nbt: NbtCompound) -> Arc<dyn EntityBase> {
    let mut stack = NbtCompound::new();
    ItemStack::new(1, &Item::STONE).write_item_stack(&mut stack);
    nbt.put_compound("Item", stack);
    let entity = load_entity(
        &EntityType::ITEM,
        Vector3::new(8.5, 100.0, 8.5),
        &nbt,
        world,
    );
    world.add_entity_silent(entity.clone());
    entity
}

fn item(entity: &Arc<dyn EntityBase>) -> &ItemEntity {
    entity.get_item_entity().unwrap()
}

fn saved(entity: &Arc<dyn EntityBase>) -> [Option<i16>; 2] {
    let mut nbt = NbtCompound::new();
    entity.write_nbt(&mut nbt);
    ["Age", "PickupDelay"].map(|key| nbt.get_short(key))
}

fn count(entity: &Arc<dyn EntityBase>) -> u8 {
    item(entity).get_item_stack().lock().unwrap().item_count
}

/// Advances item timers on the world tick or on a region step.
struct Clock {
    on_region: bool,
    deadline: TickDeadline,
}

impl Clock {
    fn both() -> [Self; 2] {
        [false, true].map(|on_region| Self {
            on_region,
            deadline: TickDeadline {
                at: Instant::now(),
                period: Duration::from_millis(50),
            },
        })
    }

    /// Returns whether the lifetime is over.
    fn step(&mut self, entity: &Arc<dyn EntityBase>) -> bool {
        let item = item(entity);
        self.deadline.at += self.deadline.period;
        if self.on_region {
            let step = item.advance_regional_timers(0, self.deadline, || true);
            assert!(!matches!(step, RegionalItemStep::Skipped));
            return matches!(step, RegionalItemStep::Expired);
        }
        let advance_time = item.tick_timers(ItemTimerStep::World(Some(self.deadline)));
        assert!(advance_time);
        !item.process_age_and_merge(advance_time)
    }
}

#[tokio::test]
async fn special_values_hold_on_every_tick_path() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    for mut clock in Clock::both() {
        let display = load(&world, timers(NEVER_DESPAWNS, NEVER_COLLECTED));
        // Longer than any delay that fits in a byte.
        for _ in 0..300 {
            assert!(!clock.step(&display));
            assert!(!item(&display).can_be_picked_up());
        }
        assert!(!display.get_entity().is_removed());
        assert!(!item(&display).has_expired());
        assert_eq!(
            saved(&display),
            [Some(NEVER_DESPAWNS), Some(NEVER_COLLECTED)]
        );
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_negative_age_extends_the_lifetime_by_its_magnitude() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    for mut clock in Clock::both() {
        let entity = load(&world, timers(-2, 0));
        assert!(!item(&entity).has_expired());
        assert!(item(&entity).can_be_picked_up_on_region());
        assert_eq!((1..=7_000).find(|_| clock.step(&entity)), Some(6_002));
        assert!(item(&entity).has_expired());
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_delay_above_a_byte_counts_down_in_full() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    for mut clock in Clock::both() {
        let entity = load(&world, timers(0, 300));
        for left in (0..300).rev() {
            assert!(!item(&entity).can_be_picked_up());
            clock.step(&entity);
            assert_eq!(saved(&entity)[1], Some(left));
        }
        assert!(item(&entity).can_be_picked_up());
        clock.step(&entity);
        assert_eq!(saved(&entity), [Some(301), Some(0)]);
        entity.get_entity().remove();
    }
    world.level.shutdown().await;
    Ok(())
}

/// Vanilla players need a delay of exactly 0, mobs only one that is not positive.
#[tokio::test]
async fn a_negative_delay_stops_players_but_not_mobs() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    for mut clock in Clock::both() {
        let entity = load(&world, timers(0, -1));
        clock.step(&entity);
        assert_eq!(saved(&entity)[1], Some(-1));
        assert!(!item(&entity).can_be_picked_up());
        entity.get_entity().remove();
    }

    let entity = load(&world, timers(0, 0));
    let mut nbt = NbtCompound::new();
    nbt.put_bool("CanPickUpLoot", true);
    let pos = entity.get_entity().pos.load();
    let zombie = load_entity(&EntityType::ZOMBIE, pos, &nbt, &world);
    let living = zombie.get_living_entity().ok_or("not a living mob")?;
    let mut sword = NbtCompound::new();
    ItemStack::new(1, &Item::IRON_SWORD).write_item_stack(&mut sword);
    for (delay, taken) in [(NEVER_COLLECTED, false), (1, false), (-1, true)] {
        let mut nbt = timers(0, delay);
        nbt.put_compound("Item", sword.clone());
        entity.read_custom_nbt(&nbt);
        pick_up_nearby_items(zombie.get_mob().ok_or("not a mob")?);
        let hand = living
            .entity_equipment
            .lock()
            .unwrap()
            .get(&EquipmentSlot::MAIN_HAND);
        assert_eq!(hand.item.id == Item::IRON_SWORD.id, taken, "delay {delay}");
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn special_items_never_merge() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    for special in [timers(NEVER_DESPAWNS, 0), timers(0, NEVER_COLLECTED)] {
        let pair = [special, timers(0, 0)].map(|nbt| load(&world, nbt));
        for entity in &pair {
            item(entity).merge_with_neighbours();
        }
        assert_eq!(pair.each_ref().map(count), [1, 1]);
        for entity in &pair {
            assert!(!entity.get_entity().is_removed());
            entity.get_entity().remove();
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_merge_keeps_the_longest_life_and_delay() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let pair = [timers(-6_000, 10), timers(100, 300)].map(|nbt| load(&world, nbt));
    item(&pair[0]).merge_with_neighbours();
    let left = world.entities.load_full();
    let [merged] = left.as_slice() else {
        return Err("the items did not merge".into());
    };
    assert_eq!(count(merged), 2);
    assert_eq!(saved(merged), [Some(-6_000), Some(300)]);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn timers_load_like_vanilla_shorts() -> Check {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let mut ints = NbtCompound::new();
    ints.put_int("Age", NEVER_DESPAWNS.into());
    ints.put_int("PickupDelay", NEVER_COLLECTED.into());
    let entity = load(&world, ints);
    assert_eq!(
        saved(&entity),
        [Some(NEVER_DESPAWNS), Some(NEVER_COLLECTED)]
    );
    // `/data remove` reloads the entity from a record without the key.
    entity.read_custom_nbt(&NbtCompound::new());
    assert_eq!(saved(&entity), [Some(0), Some(0)]);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn special_values_survive_a_save_and_restart() -> Check {
    let folder = tempfile::tempdir()?;
    let chunk = Vector2::new(0, 0);
    let expected = [
        [Some(NEVER_DESPAWNS), Some(NEVER_COLLECTED)],
        [Some(-5_999), Some(299)],
    ];
    let activate = async |world: &Arc<World>| {
        let loaded = world.level.get_entity_chunk(chunk).await;
        world.level.mark_chunks_as_newly_watched(&[chunk]);
        world.queue_entity_chunk_changes([chunk]);
        world.apply_entity_chunk_changes();
        loaded.map(drop)
    };

    let origin = world(&folder);
    activate(&origin).await?;
    let uuids = [timers(NEVER_DESPAWNS, NEVER_COLLECTED), timers(-6_000, 300)].map(|nbt| {
        let entity = load(&origin, nbt);
        // A region step advances the timers without merging the pair.
        Clock::both()[1].step(&entity);
        entity.get_entity().entity_uuid
    });
    origin.save().await?;
    origin.shutdown().await;
    drop(origin);

    let reopened = world(&folder);
    activate(&reopened).await?;
    for (uuid, expected) in uuids.into_iter().zip(expected) {
        let entity = reopened
            .get_entity_by_uuid(uuid)
            .ok_or("the item was not saved")?;
        assert_eq!(saved(&entity), expected);
    }
    reopened.shutdown().await;
    Ok(())
}

async fn session(
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check,
) -> Check {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, players, client) = mixed_content_session(&folder, "all").await;
    let result = check(&server, &world, &players);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

struct KeepExpired;

impl EventHandler<ItemDespawnEvent> for KeepExpired {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ItemDespawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move { event.cancelled = true })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_despawn_never_wraps_to_the_infinite_age() -> Check {
    session(|server, world, _| {
        server.plugin_manager.register::<ItemDespawnEvent, _>(
            Arc::new(KeepExpired),
            EventPriority::Normal,
            true,
        );
        let entity = load(world, timers(i16::MAX, 0));
        let [mut clock, _] = Clock::both();
        for _ in 0..3 {
            assert!(clock.step(&entity));
        }
        assert!(!entity.get_entity().is_removed());
        assert!(saved(&entity)[0].is_some_and(|age| age >= 6_000));
        Ok(())
    })
    .await
}

/// Makes one of the merging items uncollectable while the event is pending.
struct FreezeMerging {
    source: bool,
}

impl EventHandler<ItemMergeEvent> for FreezeMerging {
    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut ItemMergeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let id = if self.source {
                event.target_id
            } else {
                event.entity_id
            };
            let entity = server.worlds.load()[0].get_entity_by_id(id).unwrap();
            entity.read_custom_nbt(&timers(0, NEVER_COLLECTED));
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_frozen_by_a_merge_handler_keeps_its_stack() -> Check {
    for source in [false, true] {
        session(|server, world, _| {
            server.plugin_manager.register::<ItemMergeEvent, _>(
                Arc::new(FreezeMerging { source }),
                EventPriority::Normal,
                true,
            );
            let pair = [(); 2].map(|()| load(world, timers(0, 0)));
            item(&pair[0]).merge_with_neighbours();
            assert_eq!(pair.each_ref().map(count), [1, 1]);
            let mut delays = pair.each_ref().map(|entity| saved(entity)[1]);
            delays.sort_unstable();
            assert_eq!(delays, [Some(0), Some(NEVER_COLLECTED)]);
            Ok(())
        })
        .await?;
    }
    Ok(())
}

fn summon_at_feet(server: &Arc<Server>, player: &Player, timers: &str) -> Check {
    player.inventory.clear();
    let pos = player.position();
    server
        .command_dispatcher
        .load()
        .execute_input(
            &format!(
                r#"summon item {} {} {} {{Item:{{id:"minecraft:stone",count:1}},{timers}}}"#,
                pos.x, pos.y, pos.z
            ),
            &CommandSender::Console.into_source(server),
        )
        .map_err(|error| format!("{error:?}"))?;
    Ok(())
}

fn holds_stone(player: &Player) -> bool {
    (0..player.inventory.size())
        .any(|slot| player.inventory.get_stack(slot).item.id == Item::STONE.id)
}

/// Keeps items next to the players of the empty fixture chunk.
fn place_floor(world: &Arc<World>) {
    for x in 8..=13 {
        world.set_block_state(
            &BlockPos::new(x, 99, 10),
            Block::STONE.default_state.id,
            BlockFlags::FORCE_STATE,
        );
    }
}

fn remove_items(world: &World) {
    for entity in world.entities.load().iter() {
        if entity.get_item_entity().is_some() {
            entity.get_entity().remove();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_editions_wait_for_the_same_pickup_delay() -> Check {
    session(|server, world, players| {
        place_floor(world);
        for (timers, expected) in [
            // Players look for items before the same tick advances the delay.
            ("PickupDelay:300s", Some(301)),
            ("Age:-32768s,PickupDelay:32767s", None),
            ("Age:-32768s", Some(1)),
        ] {
            for player in players {
                summon_at_feet(server, player, timers)?;
            }
            let mut collected = [None; 2];
            for tick in 1..=320 {
                world.tick(server);
                for (player, collected) in players.iter().zip(&mut collected) {
                    if collected.is_none() && holds_stone(player) {
                        *collected = Some(tick);
                    }
                }
            }
            assert_eq!(collected, [expected; 2], "{timers}");
            remove_items(world);
        }
        Ok(())
    })
    .await
}

/// Regions collect for Bedrock players on their own, between world ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_region_waits_for_the_whole_pickup_delay() -> Check {
    session(|server, world, [bedrock, _]| {
        place_floor(world);
        // A region serves clients that already see the item, and leaves the held slot alone.
        let home = Vector2::new(0, 0);
        bedrock.inventory.set_selected_slot(8);
        bedrock
            .watched_section
            .store(Cylindrical::new(home, get_view_distance(bedrock)));
        bedrock
            .chunk_sender
            .lock()
            .unwrap()
            .mark_sent_out_of_band(home);
        let viewer: Arc<dyn EntityBase> = bedrock.clone();
        world.entity_tracker.add_entity(&viewer, world);
        let mut deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        for (timers, expected) in [
            ("PickupDelay:300s", Some(300)),
            ("Age:-32768s,PickupDelay:32767s", None),
        ] {
            summon_at_feet(server, bedrock, timers)?;
            // Hands the item to its region without advancing the timers.
            world.tick_simulation(server, Some(deadline), None);
            let layout = world.region_layout.load_full();
            let owner = layout.owner(home).ok_or("no region owner")?;
            let chunks = layout.chunks(owner).ok_or("no region extent")?;
            let collected = (1..=320).find(|_| {
                deadline.at += deadline.period;
                world.advance_region_time(owner, chunks, deadline);
                holds_stone(bedrock)
            });
            assert_eq!(collected, expected, "{timers}");
            remove_items(world);
            deadline.at += deadline.period;
        }
        Ok(())
    })
    .await
}

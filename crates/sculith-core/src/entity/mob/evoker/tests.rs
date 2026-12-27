use super::{EvokerAttackSpellGoal, EvokerEntity, EvokerSummonSpellGoal};
use crate::{
    entity::{
        Entity, EntityBase,
        ai::{
            brain::memory::codec::block_pos_from_tag,
            goal::{Goal, goal_selector::GoalSelector, to_goal_ticks},
        },
        bedrock_actor_spawn_packet,
        r#type::{from_type, load_entity},
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_spawn::EntitySpawnEvent,
            entity_target::{EntityTargetEvent, TargetReason},
        },
    },
    server::Server,
    world::World,
};
use sculith_data::{Block, data_component_impl::EquipmentSlot, entity::EntityType, item::Item};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::client::{
        CAddActor,
        set_actor_data::{MetadataValue, entity_data_flag, entity_data_key},
    },
    serial::{PacketRead, PacketWrite},
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use uuid::Uuid;

type Actor = Arc<dyn EntityBase>;
type Check = Result<(), Box<dyn std::error::Error>>;

fn flags(actor: &dyn EntityBase, name: &str, flag: u32, expected: bool) -> Check {
    for current in [false, true] {
        let mut bytes = Vec::new();
        bedrock_actor_spawn_packet(actor, current).write(&mut bytes)?;
        let mut body = bytes.as_slice();
        let add = CAddActor::read(&mut body)?;
        assert!(body.is_empty());
        assert_eq!(add.actor_type, name);
        assert!(
            matches!(add.actor_data.0.get(&entity_data_key::FLAGS), Some(MetadataValue::Int64(bits)) if (*bits & (1i64<<flag)!=0)==expected)
        );
    }
    Ok(())
}

const fn at(x: f64) -> Vector3<f64> {
    Vector3::new(x, 100.0, 8.5)
}
fn mob(world: &Arc<World>, kind: &'static EntityType, x: f64) -> Actor {
    let actor = from_type(kind, at(x), world, Uuid::new_v4());
    world.add_entity_silent(actor.clone());
    actor
}

fn evoker(world: &Arc<World>, enemy: &Actor) -> Arc<EvokerEntity> {
    let caster = EvokerEntity::new(Entity::new(world.clone(), at(3.5), &EntityType::EVOKER));
    world.add_entity_silent(caster.clone());
    caster.mob_entity.set_target(Some(enemy.clone()));
    caster
}

fn cast(caster: &Arc<EvokerEntity>, goal: &mut dyn Goal) {
    assert!(goal.can_start(caster.as_ref()));
    goal.start(caster.as_ref());
    // These goals run on alternate server ticks.
    for _ in 0..to_goal_ticks(20) {
        assert!(goal.should_continue(caster.as_ref()));
        goal.tick(caster.as_ref());
    }
}

fn actors(world: &World, kind: &'static EntityType) -> Vec<Actor> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| actor.get_entity().entity_type == kind && !actor.get_entity().is_removed())
        .cloned()
        .collect()
}

fn save(actor: &dyn EntityBase) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    actor.write_nbt(&mut nbt);
    nbt
}

fn cell(world: &Arc<World>, x: i32, y: i32, z: i32, block: &'static Block) {
    world.set_block_state(
        &BlockPos::new(x, y, z),
        block.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summoned_vexes_save_life_equipment_and_owner_across_entity_reload() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let enemy = mob(&world, &EntityType::VILLAGER, 11.5);
    let caster = evoker(&world, &enemy);
    cast(
        &caster,
        &mut EvokerSummonSpellGoal::new(Arc::downgrade(&caster)),
    );
    flags(
        caster.as_ref(),
        "minecraft:evocation_illager",
        entity_data_flag::CASTING,
        true,
    )?;
    let summoned = actors(&world, &EntityType::VEX);
    assert_eq!(summoned.len(), 3);
    for actor in &summoned {
        let pos = actor.get_entity().block_pos.load();
        assert!((1..=5).contains(&pos.0.x) && (6..=10).contains(&pos.0.z));
        assert_eq!(pos.0.y, 101);
        assert_eq!(actor.get_entity().pos.load(), pos.to_f64());
        let data = save(actor.as_ref());
        assert_eq!(
            data.get_uuid("owner"),
            Some(caster.get_entity().entity_uuid)
        );
        assert_eq!(
            data.get("bound_pos").and_then(block_pos_from_tag),
            Some(pos)
        );
        let life = data.get_int("life_ticks").ok_or("missing lifespan")?;
        assert!((600..=2380).contains(&life) && life % 20 == 0);
    }
    let original = summoned.first().ok_or("missing summoned vex")?;
    let mut saved = save(original.as_ref());
    saved.put_int("life_ticks", 1);
    let saved_owner = save(caster.as_ref());
    world.remove_entity(original.as_ref());
    world.remove_entity(caster.as_ref());
    // Load the minion first. A numeric runtime ID or a cached Weak owner is insufficient.
    let restored = load_entity(
        &EntityType::VEX,
        original.get_entity().pos.load(),
        &saved,
        &world,
    );
    assert!(world.spawn_entity(restored.clone()));
    let master = load_entity(&EntityType::EVOKER, at(3.5), &saved_owner, &world);
    assert_ne!(master.get_entity().entity_id, caster.get_entity().entity_id);
    assert!(world.spawn_entity(master.clone()));
    master
        .get_mob()
        .ok_or("missing caster")?
        .get_mob_entity()
        .set_target(Some(enemy.clone()));
    let vex = restored.get_mob().ok_or("missing vex")?;
    let body = vex.get_mob_entity();
    assert_eq!(
        body.living_entity.held_item_from_equipment().item.id,
        Item::IRON_SWORD.id
    );
    assert_eq!(body.drop_chance(&EquipmentSlot::MAIN_HAND), 0.0);
    GoalSelector::tick(&body.target_selector, vex);
    assert!(
        body.get_target()
            .is_some_and(|target| Arc::ptr_eq(&target, &enemy))
    );
    let health = body.living_entity.health.load();
    vex.mob_tick(restored.as_ref());
    assert_eq!(body.living_entity.health.load(), health - 1.0);
    let after = save(restored.as_ref());
    assert_eq!(after.get_int("life_ticks"), Some(20));
    assert_eq!(
        after.get("bound_pos").and_then(block_pos_from_tag),
        Some(original.get_entity().block_pos.load())
    );
    restored.remove_nbt(&["owner".into(), "life_ticks".into(), "bound_pos".into()]);
    let cleared = save(restored.as_ref());
    assert!(!cleared.has("owner") && !cleared.has("bound_pos") && !cleared.has("life_ticks"));
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherited_target_outranks_nearer_player_and_can_be_charged_through_a_wall() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "all").await;
    player.get_entity().set_pos(at(2.5));
    let enemy = mob(&world, &EntityType::VILLAGER, 11.5);
    let caster = evoker(&world, &enemy);
    let actor = mob(&world, &EntityType::VEX, 4.5);
    actor.get_entity().set_pos(Vector3::new(4.5, 101.0, 8.5));
    let mut data = NbtCompound::new();
    data.put_uuid("owner", caster.get_entity().entity_uuid);
    actor.read_custom_nbt(&data);
    let vex = actor.get_mob().ok_or("missing vex")?;
    let body = vex.get_mob_entity();
    for y in 99..=104 {
        cell(&world, 7, y, 8, &Block::STONE);
    }
    assert!(!actor.get_entity().has_line_of_sight(enemy.get_entity()));
    GoalSelector::tick(&body.target_selector, vex);
    assert!(
        body.get_target()
            .is_some_and(|target| Arc::ptr_eq(&target, &enemy))
    );
    let victim = enemy.get_living_entity().ok_or("missing villager")?;
    let before = victim.health.load();
    let own = body.living_entity.health.load();
    let mut charging = false;
    for _ in 0..200 {
        actor.tick(actor.as_ref(), &server);
        if !charging
            && actor.get_entity().bedrock_flags.load(Relaxed) & (1i64 << entity_data_flag::CHARGING)
                != 0
        {
            flags(
                actor.as_ref(),
                "minecraft:vex",
                entity_data_flag::CHARGING,
                true,
            )?;
            charging = true;
        }
        if victim.health.load() < before {
            break;
        }
    }
    assert!(charging);
    flags(
        actor.as_ref(),
        "minecraft:vex",
        entity_data_flag::CHARGING,
        false,
    )?;
    assert!(actor.get_entity().pos.load().x > 8.0);
    assert!(victim.health.load() < before);
    assert_eq!(body.living_entity.health.load(), own);
    assert_eq!(
        world.get_block_state(&BlockPos::new(7, 101, 8)).id,
        Block::STONE.default_state.id
    );
    assert!(actor.get_entity().has_no_gravity());
    assert!(!actor.get_entity().no_physics.load(Relaxed));
    assert!(!vex.can_attack(caster.as_ref()));
    world.remove_entity(enemy.as_ref());
    GoalSelector::tick(&body.target_selector, vex);
    assert!(
        body.get_target()
            .is_none_or(|target| !Arc::ptr_eq(&target, &enemy))
    );
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fangs_find_support_match_range_and_spare_illagers_and_summoned_vexes() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let enemy = mob(&world, &EntityType::VILLAGER, 8.5);
    let caster = evoker(&world, &enemy);
    let friend = mob(&world, &EntityType::PILLAGER, 8.5);
    let child = mob(&world, &EntityType::VEX, 8.5);
    let mut owner = NbtCompound::new();
    owner.put_uuid("owner", caster.get_entity().entity_uuid);
    child.read_custom_nbt(&owner);
    let victim = enemy.get_living_entity().ok_or("target")?;
    let pillager = friend.get_living_entity().ok_or("pillager")?;
    let vex = child.get_living_entity().ok_or("vex")?;
    let (hp, ally_hp, vex_hp) = (
        victim.health.load(),
        pillager.health.load(),
        vex.health.load(),
    );
    for x in [4, 7, 8] {
        cell(&world, x, 99, 8, &Block::STONE);
    }
    cell(&world, 7, 100, 8, &Block::STONE_SLAB);
    cast(
        &caster,
        &mut EvokerAttackSpellGoal::new(Arc::downgrade(&caster)),
    );
    let mut line = actors(&world, &EntityType::EVOKER_FANGS);
    line.sort_by(|a, b| {
        a.get_entity()
            .pos
            .load()
            .x
            .total_cmp(&b.get_entity().pos.load().x)
    });
    assert_eq!(line.len(), 3);
    for (fang, (x, y, delay)) in
        line.iter()
            .zip([(4.75, 100.0, 0), (7.25, 100.5, 2), (8.5, 100.0, 3)])
    {
        let data = save(fang.as_ref());
        assert_eq!(data.get_int("Warmup"), Some(delay));
        assert_eq!(
            data.get_uuid("Owner"),
            Some(caster.get_entity().entity_uuid)
        );
        assert_eq!(fang.get_entity().pos.load(), Vector3::new(x, y, 8.5));
        for _ in 0..delay + 7 {
            fang.tick(fang.as_ref(), &server);
        }
        assert_eq!(victim.health.load(), hp);
        // Saving one tick before the hit must not replay the spike or reset its lifetime.
        let pending = save(fang.as_ref());
        world.remove_entity(fang.as_ref());
        let restored = load_entity(
            &EntityType::EVOKER_FANGS,
            fang.get_entity().pos.load(),
            &pending,
            &world,
        );
        assert!(world.spawn_entity(restored.clone()));
        let fangs = restored
            .cast_any()
            .downcast_ref::<crate::entity::projectile::evoker_fangs::EvokerFangsEntity>()
            .ok_or("restored fangs")?;
        assert_eq!(fangs.life_ticks.load(Relaxed), 15);
        assert!(fangs.sent_spike_event.load(Relaxed));
        restored.tick(restored.as_ref(), &server);
        world.remove_entity(restored.as_ref());
    }
    assert_eq!(victim.health.load(), hp - 6.0);
    assert_eq!(
        (pillager.health.load(), vex.health.load()),
        (ally_hp, vex_hp)
    );
    // At two blocks a fresh cast uses staggered rings, not the 16-point line.
    enemy.get_entity().set_pos(at(5.5));
    caster.set_spell_casting_time(0);
    for x in 0..=6 {
        for z in 5..=11 {
            cell(&world, x, 99, z, &Block::STONE);
        }
    }
    cast(
        &caster,
        &mut EvokerAttackSpellGoal::new(Arc::downgrade(&caster)),
    );
    let rings = actors(&world, &EntityType::EVOKER_FANGS);
    assert_eq!(rings.len(), 13);
    let mut delays = rings
        .iter()
        .filter_map(|actor| save(actor.as_ref()).get_int("Warmup"))
        .collect::<Vec<_>>();
    delays.sort_unstable();
    assert_eq!(delays, [0, 0, 0, 0, 0, 3, 3, 3, 3, 3, 3, 3, 3]);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

struct Gate {
    caster: Weak<EvokerEntity>,
    summons: AtomicUsize,
    inherited: AtomicUsize,
    fangs: AtomicUsize,
}

impl EventHandler<EntitySpawnEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type == EntityType::VEX.id.to_string() {
                event.cancelled = self.summons.fetch_add(1, Relaxed) == 0;
            } else if event.entity_type == EntityType::EVOKER_FANGS.id.to_string() {
                self.fangs.fetch_add(1, Relaxed);
                if let Some(caster) = self.caster.upgrade() {
                    caster.mob_entity.set_target(None);
                }
            }
        })
    }
}
impl EventHandler<EntityTargetEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityTargetEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.reason == TargetReason::OwnerAttackedTarget {
                match self.inherited.fetch_add(1, Relaxed) {
                    0 => event.cancelled = true,
                    1 => {
                        event.target_id = self
                            .caster
                            .upgrade()
                            .map(|caster| caster.get_entity().entity_id);
                    }
                    _ => {}
                }
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_and_target_hooks_cannot_publish_stale_or_friendly_attacks() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, client) = mixed_content_session(&dir, "all").await;
    let enemy = mob(&world, &EntityType::IRON_GOLEM, 11.5);
    let caster = evoker(&world, &enemy);
    let gate = Arc::new(Gate {
        caster: Arc::downgrade(&caster),
        summons: AtomicUsize::new(0),
        inherited: AtomicUsize::new(0),
        fangs: AtomicUsize::new(0),
    });
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<EntityTargetEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    cast(
        &caster,
        &mut EvokerSummonSpellGoal::new(Arc::downgrade(&caster)),
    );
    assert_eq!(gate.summons.load(Relaxed), 3);
    let summoned = actors(&world, &EntityType::VEX);
    assert_eq!(summoned.len(), 2);
    let vex = summoned
        .first()
        .and_then(|actor| actor.get_mob())
        .ok_or("vex")?;
    let body = vex.get_mob_entity();
    for attempt in 1..=3 {
        GoalSelector::tick(&body.target_selector, vex);
        assert_eq!(gate.inherited.load(Relaxed), attempt);
        if attempt < 3 {
            assert!(body.get_target().is_none());
        } else {
            assert!(
                body.get_target()
                    .is_some_and(|target| Arc::ptr_eq(&target, &enemy))
            );
        }
    }
    caster.set_spell_casting_time(0);
    cell(&world, 4, 99, 8, &Block::STONE);
    cell(&world, 6, 99, 8, &Block::STONE);
    cast(
        &caster,
        &mut EvokerAttackSpellGoal::new(Arc::downgrade(&caster)),
    );
    assert_eq!(gate.fangs.load(Relaxed), 1);
    assert!(actors(&world, &EntityType::EVOKER_FANGS).is_empty());
    caster.set_spell_casting_time(0);
    caster.mob_entity.set_target(Some(enemy.clone()));
    let mut late = EvokerAttackSpellGoal::new(Arc::downgrade(&caster));
    assert!(late.can_start(caster.as_ref()));
    late.start(caster.as_ref());
    world.remove_entity(enemy.as_ref());
    assert!(!late.should_continue(caster.as_ref()));
    for _ in 0..to_goal_ticks(20) {
        late.tick(caster.as_ref());
    }
    assert_eq!(gate.fangs.load(Relaxed), 1);
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_evoker_only_module_never_begins_disabled_combat_spells() -> Check {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [player, _], client) = mixed_content_session(&dir, "entity.evoker").await;
    player.get_entity().set_pos(at(9.5));
    let enemy: Actor = player;
    let caster = evoker(&world, &enemy);
    assert!(caster.mob_entity.get_target().is_some());
    assert!(world.allows_entity(&EntityType::EVOKER));
    assert!(!world.allows_entity(&EntityType::VEX));
    assert!(!world.allows_entity(&EntityType::EVOKER_FANGS));
    assert!(!EvokerSummonSpellGoal::new(Arc::downgrade(&caster)).can_start(caster.as_ref()));
    assert!(!EvokerAttackSpellGoal::new(Arc::downgrade(&caster)).can_start(caster.as_ref()));
    assert!(!caster.is_casting_spell());
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

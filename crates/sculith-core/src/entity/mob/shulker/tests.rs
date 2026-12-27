use super::{Axis, ShulkerAttackGoal, ShulkerBulletEntity, ShulkerEntity};
use crate::entity::{
    Entity, EntityBase,
    ai::{goal::Goal, test_support::world},
    bedrock_actor_spawn_packet,
    mob::Mob,
    projectile::ProjectileHit,
    r#type::{from_type, load_entity},
};
use crate::plugin::{
    BoxFuture, EventHandler,
    api::events::{
        EventPriority,
        entity::{projectile_hit::ProjectileHitEvent, projectile_launch::ProjectileLaunchEvent},
    },
};
use crate::{server::Server, world::World};
use sculith_data::{
    Block, BlockDirection, damage::DamageType, effect::StatusEffect, entity::EntityType,
};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{MetadataValue, entity_data_key};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::{chunk::ChunkData, world::BlockFlags};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};
use uuid::Uuid;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const HOME: BlockPos = BlockPos::new(8, 100, 4);

fn block(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(
        &pos,
        block.default_state.id,
        BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn sentry(world: &Arc<World>) -> Arc<ShulkerEntity> {
    world
        .level
        .loaded_chunks
        .entry(HOME.chunk_position())
        .or_insert_with(|| ChunkData::empty_sync(0, 0));
    block(world, HOME.down(), &Block::STONE);
    let shell = ShulkerEntity::new(Entity::new(
        world.clone(),
        Vector3::new(8.5, 100.0, 4.5),
        &EntityType::SHULKER,
    ));
    assert!(world.spawn_entity(shell.clone()));
    shell
}

fn victim(world: &Arc<World>) -> Arc<dyn EntityBase> {
    let target = from_type(
        &EntityType::ZOMBIE,
        Vector3::new(8.5, 100.0, 9.5),
        world,
        Uuid::new_v4(),
    );
    assert!(world.spawn_entity(target.clone()));
    target
}

fn bullets(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| actor.get_entity().entity_type == &EntityType::SHULKER_BULLET)
        .cloned()
        .collect()
}

fn aim(shell: &Arc<ShulkerEntity>, target: &Arc<dyn EntityBase>) -> ShulkerAttackGoal {
    shell.mob_entity.set_target(Some(target.clone()));
    ShulkerAttackGoal::new(Arc::downgrade(shell))
}

#[tokio::test]
async fn shulker_checks_lid_clearance_and_moves_the_hitbox_out_from_each_face() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    assert!(shell.can_stay_at(&HOME, BlockDirection::Down));
    block(&world, HOME.up(), &Block::STONE);
    assert!(!shell.can_stay_at(&HOME, BlockDirection::Down));
    block(&world, HOME.up(), &Block::AIR);
    let base = shell.get_entity().bounding_box.load();
    for face in BlockDirection::all() {
        block(&world, HOME.down(), &Block::AIR);
        let side = face.to_offset();
        let support = BlockPos::new(HOME.0.x + side.x, HOME.0.y + side.y, HOME.0.z + side.z);
        block(&world, support, &Block::STONE);
        shell.set_attach_face(face);
        shell.set_raw_peek(100);
        for _ in 0..20 {
            shell.mob_tick(shell.as_ref());
        }
        let open = shell.get_entity().bounding_box.load();
        let expected =
            base.expand_towards(-f64::from(side.x), -f64::from(side.y), -f64::from(side.z));
        assert_eq!(open.min, expected.min);
        assert_eq!(open.max, expected.max);
        shell.set_raw_peek(0);
        for _ in 0..20 {
            shell.mob_tick(shell.as_ref());
        }
        assert_eq!(shell.get_entity().bounding_box.load().min, base.min);
        assert_eq!(shell.get_entity().bounding_box.load().max, base.max);
        block(&world, support, &Block::AIR);
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shulker_closed_shell_blocks_arrows_and_tridents_before_damage() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    let trident = from_type(
        &EntityType::TRIDENT,
        shell.get_entity().pos.load(),
        &world,
        Uuid::new_v4(),
    );
    assert!(!shell.pre_damage(DamageType::ARROW, None));
    assert!(!shell.pre_damage(DamageType::TRIDENT, Some(trident.as_ref())));
    assert!(shell.pre_damage(DamageType::MOB_PROJECTILE, None));
    shell.set_raw_peek(100);
    assert!(shell.pre_damage(DamageType::TRIDENT, Some(trident.as_ref())));
    assert!(shell.pre_damage(DamageType::ARROW, None));
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shulker_restores_old_and_java_shell_data_for_both_bedrock_protocols() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    let mut old = NbtCompound::new();
    old.put_byte("PeekAmount", 30);
    shell.mob_read_nbt(&old);
    assert_eq!(shell.get_raw_peek(), 30);
    old.put_byte("Peek", 100);
    old.put_byte("Color", 5);
    old.put_byte("AttachFace", BlockDirection::West as i8);
    shell.mob_read_nbt(&old);
    assert_eq!(shell.get_raw_peek(), 100);
    let mut saved = NbtCompound::new();
    shell.write_nbt(&mut saved);
    assert_eq!(saved.get_byte("Peek"), Some(100));
    let restored = load_entity(
        &EntityType::SHULKER,
        shell.get_entity().pos.load(),
        &saved,
        &world,
    );
    for actor in [shell.as_ref() as &dyn EntityBase, restored.as_ref()] {
        for current in [false, true] {
            let data = bedrock_actor_spawn_packet(actor, current).actor_data;
            assert!(matches!(
                data.0.get(&entity_data_key::ATTACH_FACE),
                Some(MetadataValue::Byte(4))
            ));
            assert!(matches!(
                data.0.get(&entity_data_key::ATTACHED),
                Some(MetadataValue::Short(1))
            ));
            assert!(
                matches!(data.0.get(&entity_data_key::ATTACHED_POSITION),Some(MetadataValue::ItemPos(pos)) if *pos == HOME)
            );
            for (key, expected) in [
                (entity_data_key::VARIANT, 10),
                (entity_data_key::PEEK_ID, 100),
            ] {
                assert!(
                    matches!(data.0.get(&key),Some(MetadataValue::Int(value)) if *value == expected)
                );
            }
        }
    }
    shell.remove_nbt(&["Peek".into(), "Color".into(), "AttachFace".into()]);
    assert!(shell.is_closed());
    assert_eq!(shell.get_color(), None);
    assert_eq!(shell.get_attach_face(), BlockDirection::Down);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shulker_fires_once_after_twenty_ticks_and_persists_the_homing_segment() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    let target = victim(&world);
    let mut attack = aim(&shell, &target);
    assert!(attack.can_start(shell.as_ref()));
    attack.start(shell.as_ref());
    assert_eq!(shell.get_raw_peek(), 100);
    for _ in 0..19 {
        attack.tick(shell.as_ref());
    }
    assert!(bullets(&world).is_empty());
    attack.tick(shell.as_ref());
    let fired = bullets(&world);
    assert_eq!(fired.len(), 1);
    let shot = fired.first().ok_or("no projectile")?;
    let mut nbt = NbtCompound::new();
    shot.write_nbt(&mut nbt);
    for current in [false, true] {
        let data = bedrock_actor_spawn_packet(shot.as_ref(), current).actor_data;
        assert!(
            matches!(data.0.get(&entity_data_key::OWNER),Some(MetadataValue::Int64(id)) if *id==i64::from(shell.get_entity().entity_id))
        );
    }
    assert_eq!(nbt.get_uuid("Owner"), Some(shell.get_entity().entity_uuid));
    assert_eq!(
        nbt.get_uuid("Target"),
        Some(target.get_entity().entity_uuid)
    );
    assert_eq!(nbt.get_byte("Dir"), Some(3));
    assert!(matches!(nbt.get_int("Steps"), Some(10 | 20 | 30 | 40 | 50)));
    assert!(
        nbt.get_double("TZD")
            .is_some_and(|speed| (speed - 0.15).abs() < 1e-9)
    );
    let restored = load_entity(
        &EntityType::SHULKER_BULLET,
        shot.get_entity().pos.load(),
        &nbt,
        &world,
    );
    let mut after = NbtCompound::new();
    restored.write_nbt(&mut after);
    for key in ["Owner", "Target"] {
        assert_eq!(after.get_uuid(key), nbt.get_uuid(key));
    }
    assert_eq!(after.get_byte("Dir"), nbt.get_byte("Dir"));
    assert_eq!(after.get_int("Steps"), nbt.get_int("Steps"));
    for key in ["TXD", "TYD", "TZD"] {
        assert_eq!(after.get_double(key), nbt.get_double(key));
    }
    restored.remove_nbt(&["Target".into(), "Dir".into()]);
    let mut cleared = NbtCompound::new();
    restored.write_nbt(&mut cleared);
    assert!(!cleared.has("Target") && !cleared.has("Dir"));
    attack.stop(shell.as_ref());
    assert!(shell.is_closed());
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shulker_without_its_bullet_module_cannot_start_a_shot() -> TestResult {
    use crate::content::{Content, install_for_test};
    let folder = tempfile::tempdir()?;
    install_for_test(&folder)?;
    for (selection, shell, shot) in [
        ("none", false, false),
        ("entity.shulker", true, false),
        ("entity.shulker_bullet", false, true),
        ("all", true, true),
    ] {
        let content = Content::load(&folder.path().join("packs"), selection)?;
        assert_eq!(content.entity(&EntityType::SHULKER), shell);
        assert_eq!(content.entity(&EntityType::SHULKER_BULLET), shot);
    }
    let (_server, world, [player, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "entity.shulker").await;
    let shell = sentry(&world);
    let target: Arc<dyn EntityBase> = player;
    let mut attack = aim(&shell, &target);
    assert!(shell.mob_entity.get_target().is_some());
    assert!(!attack.can_start(shell.as_ref()));
    assert!(shell.is_closed());
    assert!(bullets(&world).is_empty());
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[derive(Default)]
struct FlightGate {
    cancel_launch: AtomicBool,
    shooter: AtomicI32,
    hit: AtomicI32,
    cancel_hit: AtomicBool,
}

impl EventHandler<ProjectileLaunchEvent> for FlightGate {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut ProjectileLaunchEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.shooter.store(event.shooter_id.unwrap_or(-1), Relaxed);
            event.cancelled = self.cancel_launch.load(Relaxed);
        })
    }
}

impl EventHandler<ProjectileHitEvent> for FlightGate {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut ProjectileHitEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.hit.store(event.hit_entity_id.unwrap_or(-1), Relaxed);
            event.cancelled = self.cancel_hit.load(Relaxed);
        })
    }
}

fn fire(shell: &Arc<ShulkerEntity>, target: &Arc<dyn EntityBase>) {
    let mut attack = aim(shell, target);
    assert!(attack.can_start(shell.as_ref()));
    attack.start(shell.as_ref());
    for _ in 0..20 {
        attack.tick(shell.as_ref());
    }
    attack.stop(shell.as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shulker_launch_and_impact_can_be_cancelled_before_side_effects() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [_bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "all").await;
    let shell = sentry(&world);
    let target = victim(&world);
    let living = target.get_living_entity().ok_or("no living victim")?;
    let initial = living.health.load();
    let gate = Arc::new(FlightGate::default());
    server.plugin_manager.register::<ProjectileLaunchEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    server.plugin_manager.register::<ProjectileHitEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    gate.cancel_launch.store(true, Relaxed);
    fire(&shell, &target);
    assert_eq!(gate.shooter.load(Relaxed), shell.get_entity().entity_id);
    assert!(bullets(&world).is_empty());
    gate.cancel_launch.store(false, Relaxed);
    gate.cancel_hit.store(true, Relaxed);
    fire(&shell, &target);
    let shot = bullets(&world).pop().ok_or("launch failed")?;
    let impact = || ProjectileHit::Entity {
        entity: target.clone(),
        hit_pos: target.get_entity().pos.load(),
        normal: Vector3::new(0.0, 0.0, -1.0),
    };
    shot.on_hit(impact());
    assert_eq!(gate.hit.load(Relaxed), target.get_entity().entity_id);
    assert!((living.health.load() - initial).abs() < f32::EPSILON);
    assert!(!living.has_effect(&StatusEffect::LEVITATION));
    assert!(!shot.get_entity().is_removed());
    gate.cancel_hit.store(false, Relaxed);
    target.get_entity().set_invulnerable(true);
    shot.on_hit(impact());
    assert!(shot.get_entity().is_removed());
    assert!(!living.has_effect(&StatusEffect::LEVITATION));
    target.get_entity().set_invulnerable(false);
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shulker_bullet_recovers_a_reloaded_target_and_levitates_it_once() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [_bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "all").await;
    let shell = sentry(&world);
    let target = from_type(
        &EntityType::COW,
        Vector3::new(8.5, 100.0, 6.0),
        &world,
        Uuid::new_v4(),
    );
    assert!(world.spawn_entity(target.clone()));
    let original = target.get_entity();
    let shot = ShulkerBulletEntity::new(
        shell.get_entity(),
        original.entity_id,
        original.pos.load(),
        Axis::Y,
    );
    let mut saved_shot = NbtCompound::new();
    shot.write_nbt(&mut saved_shot);
    let mut saved_target = NbtCompound::new();
    target.write_nbt(&mut saved_target);
    world.remove_entity(target.as_ref());
    let restored = load_entity(
        original.entity_type,
        original.pos.load(),
        &saved_target,
        &world,
    );
    assert_eq!(original.entity_uuid, restored.get_entity().entity_uuid);
    assert_ne!(original.entity_id, restored.get_entity().entity_id);
    assert!(world.spawn_entity(restored.clone()));
    let projectile = load_entity(
        &EntityType::SHULKER_BULLET,
        shot.entity.pos.load(),
        &saved_shot,
        &world,
    );
    assert!(world.spawn_entity(projectile.clone()));
    let living = restored.get_living_entity().ok_or("no cow")?;
    let hp = living.health.load();
    for _ in 0..30 {
        projectile.tick(projectile.as_ref(), &server);
        if projectile.get_entity().is_removed() {
            break;
        }
    }
    assert!(projectile.get_entity().is_removed());
    assert!((hp - living.health.load() - 4.0).abs() < 0.001);
    let effect = living
        .get_effect(&StatusEffect::LEVITATION)
        .ok_or("missing levitation")?;
    assert_eq!((effect.duration, effect.amplifier), (200, 0));
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

fn population(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| {
            actor.get_entity().entity_type == &EntityType::SHULKER
                && !actor.get_entity().is_removed()
        })
        .cloned()
        .collect()
}

#[tokio::test]
async fn shulker_reproduction_requires_an_open_survivor_and_a_safe_escape() -> TestResult {
    use sculith_data::attributes::Attributes;
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    let living = &shell.mob_entity.living_entity;
    let armor = || living.get_attribute_value(&Attributes::ARMOR);
    assert!((armor() - 20.0).abs() < f64::EPSILON);
    assert!(!shell.remove_when_far_away(256.0 * 256.0));
    assert!(!shell.is_pushable());
    let destination = HOME.add(4, 0, 0);
    block(&world, destination.down(), &Block::STONE);
    let source = from_type(
        &EntityType::SHULKER_BULLET,
        HOME.to_f64(),
        &world,
        Uuid::new_v4(),
    );
    let hit = || {
        shell.react_to_hit(
            DamageType::MOB_PROJECTILE,
            Some(source.as_ref()),
            [destination],
        );
    };
    hit();
    assert_eq!(shell.get_entity().block_pos.load(), HOME);
    shell.set_raw_peek(100);
    assert!(armor().abs() < f64::EPSILON);
    shell.react_to_hit(DamageType::MOB_PROJECTILE, None, [destination]);
    assert_eq!(shell.get_entity().block_pos.load(), HOME);
    shell.mob_entity.set_no_ai(true);
    hit();
    assert_eq!(shell.get_entity().block_pos.load(), HOME);
    shell.mob_entity.set_no_ai(false);
    block(&world, destination.down(), &Block::BEDROCK);
    hit();
    assert_eq!(shell.get_entity().block_pos.load(), HOME);
    block(&world, destination.down(), &Block::STONE);
    block(&world, destination.up(), &Block::STONE);
    hit();
    assert_eq!(shell.get_entity().block_pos.load(), HOME);
    assert_eq!(population(&world).len(), 1);
    block(&world, destination.up(), &Block::AIR);
    shell.set_color(Some(11));
    let target = victim(&world);
    shell.mob_entity.set_target(Some(target));
    hit();
    assert_eq!(shell.get_entity().block_pos.load(), destination);
    assert!(shell.mob_entity.get_target().is_none());
    assert!(shell.is_closed());
    assert!((armor() - 20.0).abs() < f64::EPSILON);
    let actors = population(&world);
    assert_eq!(actors.len(), 2);
    let other = actors
        .iter()
        .find(|actor| actor.get_entity().entity_uuid != shell.get_entity().entity_uuid)
        .and_then(|actor| actor.cast_any().downcast_ref::<ShulkerEntity>())
        .ok_or("missing child")?;
    assert_eq!(other.get_entity().block_pos.load(), HOME);
    assert_eq!(other.get_color(), Some(11));
    assert!(other.is_closed());
    let mut nbt = NbtCompound::new();
    other.write_nbt(&mut nbt);
    let restored = load_entity(&EntityType::SHULKER, HOME.to_f64(), &nbt, &world);
    assert!(
        (restored
            .get_living_entity()
            .ok_or("no living shell")?
            .get_attribute_value(&Attributes::ARMOR)
            - 20.0)
            .abs()
            < f64::EPSILON
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shulker_six_local_shulkers_prevent_birth_after_the_parent_moves() -> TestResult {
    let folder = tempfile::tempdir()?;
    let world = world(&folder);
    let shell = sentry(&world);
    let destination = HOME.add(4, 0, 0);
    block(&world, destination.down(), &Block::STONE);
    for x in 0..5 {
        let near = HOME.add(-5 + x, 0, 4);
        let other = from_type(&EntityType::SHULKER, near.to_f64(), &world, Uuid::new_v4());
        assert!(world.spawn_entity(other));
    }
    shell.set_raw_peek(100);
    shell.duplicate_after_hit([destination]);
    assert_eq!(shell.get_entity().block_pos.load(), destination);
    assert_eq!(population(&world).len(), 6);
    world.level.shutdown().await;
    Ok(())
}

struct DenyBirth(AtomicBool);
impl EventHandler<crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent>
    for DenyBirth
{
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.store(true, Relaxed);
            event.cancelled = true;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shulker_cancelled_birth_does_not_leave_a_second_registered_actor() -> TestResult {
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [_bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "all").await;
    let shell = sentry(&world);
    let destination = HOME.add(4, 0, 0);
    block(&world, destination.down(), &Block::STONE);
    let deny = Arc::new(DenyBirth(AtomicBool::new(false)));
    server
        .plugin_manager
        .register(deny.clone(), EventPriority::Normal, true);
    shell.set_raw_peek(100);
    shell.duplicate_after_hit([destination]);
    assert!(deny.0.load(Relaxed));
    assert_eq!(shell.get_entity().block_pos.load(), destination);
    assert_eq!(population(&world).len(), 1);
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shulker_seeks_visible_survival_players_across_editions() -> TestResult {
    use crate::entity::ai::{behavior::hunting, goal::goal_selector::GoalSelector};
    use sculith_util::GameMode;
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (_server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "all").await;
    let shell = sentry(&world);
    let selector = &shell.mob_entity.target_selector;
    // Exercise the production selector, skipping only the random wait before a scan.
    let hunt = super::SHULKER_HUNTS
        .first()
        .copied()
        .ok_or("no player hunt")?
        .every(0);
    let scan = || {
        shell
            .mob_entity
            .sensing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tick();
        selector.clear(shell.as_ref());
        shell.mob_entity.set_target(None);
        hunting::apply(selector, &shell.mob_entity, &[hunt]);
        GoalSelector::tick(selector, shell.as_ref());
        shell
            .mob_entity
            .get_target()
            .map(|actor| actor.get_entity().entity_uuid)
    };
    assert_eq!(scan(), Some(bedrock.get_entity().entity_uuid));
    assert!(bedrock.set_gamemode(GameMode::Creative));
    assert_eq!(scan(), Some(java.get_entity().entity_uuid));
    assert!(java.set_gamemode(GameMode::Spectator));
    assert_eq!(scan(), None);
    assert!(java.set_gamemode(GameMode::Survival));
    for x in 7..=13 {
        for y in 100..=103 {
            block(&world, BlockPos::new(x, y, 8), &Block::STONE);
        }
    }
    assert_eq!(scan(), None);
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shulker_cancelled_collision_cannot_power_a_target_or_schedule_its_reset() -> TestResult {
    use sculith_data::block_properties::TargetProperties;
    let folder = tempfile::tempdir()?;
    crate::content::install_for_test(&folder)?;
    let (server, world, [_bedrock, java], client) =
        crate::net::bedrock::mixed_content_session(&folder, "all").await;
    let gate = Arc::new(FlightGate::default());
    server.plugin_manager.register::<ProjectileHitEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let pos = HOME.add(0, 0, 1);
    block(&world, pos, &Block::TARGET);
    for cancelled in [true, false] {
        gate.hit.store(0, Relaxed);
        gate.cancel_hit.store(cancelled, Relaxed);
        let shot = from_type(
            &EntityType::SHULKER_BULLET,
            HOME.to_centered_f64(),
            &world,
            Uuid::new_v4(),
        );
        assert!(world.spawn_entity(shot.clone()));
        let base = shot.get_entity();
        base.set_has_no_gravity(true);
        base.velocity.store(Vector3::new(0.0, 0.0, 0.8));
        shot.tick(shot.as_ref(), &server);
        assert_eq!(gate.hit.load(Relaxed), -1);
        let state = TargetProperties::from_state_id(world.get_block_state_id(&pos));
        assert_eq!(state.r#power, if cancelled { 0 } else { 15 });
        assert_eq!(
            world.is_block_tick_scheduled(&pos, &Block::TARGET),
            !cancelled
        );
        assert_eq!(base.is_removed(), !cancelled);
        if cancelled {
            world.remove_entity(shot.as_ref());
        }
    }
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or("missing Java test client")?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

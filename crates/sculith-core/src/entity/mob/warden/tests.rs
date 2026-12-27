use super::WardenEntity;
use crate::{
    entity::{Entity, EntityBase, ai::goal::goal_selector::GoalSelector, mob::Mob, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority,
        api::events::entity::{
            entity_damage::EntityDamageEvent, entity_target::EntityTargetEvent,
            warden_anger_change::WardenAngerChangeEvent,
        },
    },
    server::Server,
    world::{World, game_event::GameEventContext},
};
use sculith_data::{
    Block,
    damage::DamageType,
    entity::{EntityPose, EntityType},
    game_event::GameEvent,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
};
use std::sync::{
    Arc, PoisonError,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

type Check = Result<(), Box<dyn std::error::Error>>;
const POS: Vector3<f64> = Vector3::new(2.5, 100.0, 10.5);

async fn run(
    check: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2], &WardenEntity) -> Check,
) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    let warden = WardenEntity::new(Entity::new(world.clone(), POS, &EntityType::WARDEN));
    assert!(world.spawn_entity(warden.clone()));
    for player in &players {
        player.gamemode.store(GameMode::Survival);
    }
    let result = check(&server, &world, &players, &warden);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn ticks(w: &WardenEntity, count: i32) {
    for _ in 0..count {
        w.get_entity().tick_count.fetch_add(1, Relaxed);
        w.get_entity()
            .world
            .load()
            .level_time
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .world_age += 1;
        GoalSelector::tick(&w.mob_entity.target_selector, w);
        w.custom_server_ai_step(w);
    }
}

fn emit(world: &World, kind: GameEvent, player: &Player) {
    world.emit_game_event_with_context(
        kind.name(),
        player.get_entity().pos.load(),
        &GameEventContext {
            source_entity: Some(player),
        },
    );
}

fn wall(world: &Arc<World>, material: &Block) {
    for y in 100..104 {
        world.set_block_state(
            &BlockPos::new(6, y, 10),
            material.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
    }
}

fn anger(w: &WardenEntity, target: &Player) -> i32 {
    let mut nbt = NbtCompound::new();
    w.mob_write_nbt(&mut nbt);
    nbt.get_compound("anger")
        .and_then(|anger| anger.get_list("suspects"))
        .and_then(|entries| {
            entries
                .iter()
                .filter_map(NbtTag::extract_compound)
                .find(|suspect| suspect.get_uuid("uuid") == Some(target.get_entity().entity_uuid))
        })
        .and_then(|suspect| suspect.get_int("anger"))
        .unwrap_or_default()
}

fn restore(w: &WardenEntity, target: &Player, level: i32) {
    let mut entry = NbtCompound::new();
    entry.put_uuid("uuid", target.get_entity().entity_uuid);
    entry.put_int("anger", level);
    let mut anger = NbtCompound::new();
    anger.put_list("suspects", vec![NbtTag::Compound(entry)]);
    let mut nbt = NbtCompound::new();
    nbt.put_compound("anger", anger);
    w.mob_read_nbt(&nbt);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_hearing_uses_the_real_source_and_wool_occlusion() -> Check {
    run(|_, world, [bedrock, java], w| {
        wall(world, &Block::WHITE_WOOL);
        emit(world, GameEvent::Step, java);
        ticks(w, 12);
        assert_eq!(anger(w, java), 0);
        wall(world, &Block::STONE);
        java.get_entity().set_sneaking(true);
        emit(world, GameEvent::Step, java);
        ticks(w, 12);
        assert_eq!(anger(w, java), 0);
        emit(world, GameEvent::BlockPlace, java);
        ticks(w, 5);
        assert_eq!(anger(w, java), 0, "vibration still travelling");
        ticks(w, 6);
        assert_eq!(anger(w, java), 35);
        assert_eq!(
            anger(w, bedrock),
            0,
            "a nearer bystander did not make that sound"
        );
        emit(world, GameEvent::Step, bedrock);
        ticks(w, 16);
        assert_eq!(anger(w, bedrock), 0, "vibration cooldown");
        ticks(w, 25);
        emit(world, GameEvent::Step, bedrock);
        ticks(w, 10);
        assert!((34..=35).contains(&anger(w, bedrock)));
        assert!((31..=33).contains(&anger(w, java)));
        assert!(w.mob_entity.get_target().is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_ignores_sight_but_can_sniff_a_close_crouching_player() -> Check {
    run(|_, world, [bedrock, java], w| {
        java.gamemode.store(GameMode::Creative);
        emit(world, GameEvent::Step, java);
        world.emit_game_event(GameEvent::BlockPlace.name(), POS);
        ticks(w, 100);
        assert!(w.mob_entity.get_target().is_none());
        assert_eq!(anger(w, java), 0);
        assert_eq!(
            anger(w, bedrock),
            0,
            "source-less sounds only cause investigation"
        );
        bedrock
            .get_entity()
            .set_pos(POS + Vector3::new(4.0, 0.0, 0.0));
        bedrock.get_entity().set_sneaking(true);
        let mut sniffed = false;
        for _ in 0..400 {
            ticks(w, 1);
            sniffed |= w.get_entity().pose.load() == EntityPose::Sniffing;
            if anger(w, bedrock) != 0 {
                break;
            }
        }
        assert!(sniffed);
        assert_eq!(anger(w, bedrock), 35);
        assert!(w.mob_entity.get_target().is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_restored_anger_roars_before_pursuit_and_boom_through_stone() -> Check {
    run(|_, world, [bedrock, java], w| {
        wall(world, &Block::STONE);
        restore(w, java, i32::MAX);
        assert_eq!(anger(w, java), 150);
        ticks(w, 1);
        assert_eq!(w.get_entity().pose.load(), EntityPose::Roaring);
        ticks(w, 83);
        assert!(w.mob_entity.get_target().is_none());
        ticks(w, 1);
        assert_eq!(
            w.mob_entity
                .get_target()
                .ok_or("no target after roar")?
                .get_entity()
                .entity_uuid,
            java.get_entity().entity_uuid
        );
        assert_eq!(w.get_entity().pose.load(), EntityPose::Standing);
        assert_eq!(anger(w, java), 146);
        let health = java.living_entity.health.load();
        let bystander = bedrock.living_entity.health.load();
        ticks(w, 233);
        assert_eq!(health, java.living_entity.health.load());
        ticks(w, 1);
        assert!(java.living_entity.health.load() < health);
        assert!(java.get_entity().velocity.load().x > 1.0);
        assert_eq!(bedrock.living_entity.health.load(), bystander);
        Ok(())
    })
    .await
}

#[derive(Default)]
struct Gate(AtomicUsize);

impl EventHandler<WardenAngerChangeEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut WardenAngerChangeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.0.fetch_add(1, Relaxed);
            event.cancelled = true;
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
            self.0.fetch_add(1, Relaxed);
            event.cancelled = true;
        })
    }
}

impl EventHandler<EntityDamageEvent> for Gate {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityDamageEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.damage_type.id == DamageType::SONIC_BOOM.id {
                self.0.fetch_add(1, Relaxed);
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_respects_cancelled_anger_and_target_events() -> Check {
    run(|server, world, [bedrock, java], w| {
        let veto = Arc::new(Gate::default());
        server.plugin_manager.register::<WardenAngerChangeEvent, _>(
            veto.clone(),
            EventPriority::Normal,
            true,
        );
        emit(world, GameEvent::Step, bedrock);
        ticks(w, 12);
        assert_eq!(veto.0.load(Relaxed), 1);
        assert_eq!(anger(w, bedrock), 0);
        let target = Arc::new(Gate::default());
        server.plugin_manager.register::<EntityTargetEvent, _>(
            target.clone(),
            EventPriority::Normal,
            true,
        );
        restore(w, java, 120);
        ticks(w, 86);
        assert_eq!(target.0.load(Relaxed), 1);
        assert!(w.mob_entity.get_target().is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_direct_hit_skips_roar_and_cancelled_boom_never_pushes() -> Check {
    run(|server, world, [bedrock, _], w| {
        let veto = Arc::new(Gate::default());
        server.plugin_manager.register::<EntityDamageEvent, _>(
            veto.clone(),
            EventPriority::Normal,
            true,
        );
        wall(world, &Block::STONE);
        assert!(w.damage_with_context(
            w,
            1.0,
            DamageType::PLAYER_ATTACK,
            None,
            Some(bedrock.as_ref()),
            Some(bedrock.as_ref())
        ));
        assert_eq!(anger(w, bedrock), 100);
        assert!(w.mob_entity.get_target().is_some());
        let health = bedrock.living_entity.health.load();
        let velocity = bedrock.get_entity().velocity.load();
        ticks(w, 254);
        assert_eq!(veto.0.load(Relaxed), 1);
        assert_eq!(health, bedrock.living_entity.health.load());
        assert_eq!(velocity, bedrock.get_entity().velocity.load());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_projectiles_resolve_the_owner_not_the_bystander() -> Check {
    use crate::entity::projectile::arrow::ArrowEntity;
    run(|_, world, [bedrock, java], w| {
        let floor = BlockPos::new(9, 99, 10);
        world.set_block_state(
            &floor,
            Block::WHITE_WOOL.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
        emit(world, GameEvent::Step, bedrock);
        ticks(w, 10);
        assert_eq!(anger(w, bedrock), 0, "steps on wool");
        let land = || {
            let pos = POS + Vector3::new(3.0, 0.0, 0.0);
            let arrow = ArrowEntity::new(
                Entity::new(world.clone(), pos, &EntityType::ARROW),
                Some(java.get_entity()),
            );
            world.emit_game_event_with_context(
                GameEvent::ProjectileLand.name(),
                pos,
                &GameEventContext {
                    source_entity: Some(&arrow),
                },
            );
        };
        emit(world, GameEvent::BlockPlace, bedrock);
        land();
        ticks(w, 8);
        assert_eq!(
            anger(w, bedrock),
            0,
            "closer impact wins same-tick selection"
        );
        assert_eq!(anger(w, java), 10);
        ticks(w, 40);
        land();
        ticks(w, 8);
        assert_eq!(
            anger(w, java),
            42,
            "second impact adds 35, three points decayed"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_rechecks_the_victim_at_sonic_release() -> Check {
    run(|_, _, [bedrock, _], w| {
        restore(w, bedrock, 120);
        ticks(w, 85 + 200 + 33);
        assert!(w.mob_entity.get_target().is_some());
        let hp = bedrock.living_entity.health.load();
        let velocity = bedrock.get_entity().velocity.load();
        bedrock
            .get_entity()
            .set_pos(POS + Vector3::new(15.0, 0.0, 0.0));
        ticks(w, 1);
        assert_eq!(bedrock.living_entity.health.load(), hp);
        assert_eq!(bedrock.get_entity().velocity.load(), velocity);
        bedrock.gamemode.store(GameMode::Spectator);
        ticks(w, 1);
        assert!(w.mob_entity.get_target().is_none());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_contact_has_a_cooldown_and_requires_active_ai() -> Check {
    run(|_, _, [bedrock, _], w| {
        let actor: Arc<dyn EntityBase> = bedrock.clone();
        w.mob_entity.set_no_ai(true);
        w.do_push(&actor);
        assert_eq!(anger(w, bedrock), 0);
        w.mob_entity.set_no_ai(false);
        w.do_push(&actor);
        w.do_push(&actor);
        assert_eq!(anger(w, bedrock), 35);
        ticks(w, 20);
        w.do_push(&actor);
        assert_eq!(anger(w, bedrock), 69);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_bedrock_phases_survive_retracking_without_stale_flags() -> Check {
    use crate::entity::{ai::goal::Goal, bedrock_actor_spawn_packet};
    use sculith_protocol::bedrock::client::set_actor_data::{
        MetadataValue, entity_data_flag as flag, entity_data_key,
    };
    const UNRELATED: i64 = 1 << (flag::COLLIDABLE - 64);
    const PHASES: i64 = (1 << (flag::EMERGING - 64))
        | (1 << (flag::ROARING - 64))
        | (1 << (flag::SNIFFING - 64))
        | (1 << (flag::SONIC_BOOM - 64));

    run(|_, _, [_, java], w| {
        w.get_entity()
            .bedrock_flags_two
            .fetch_or(UNRELATED, Relaxed);
        let phase = |active: Option<u32>| -> Check {
            let expected = active.map_or(0, |id| 1i64 << (id - 64));
            for current in [false, true] {
                let packet = bedrock_actor_spawn_packet(w, current);
                let Some(MetadataValue::Int64(word)) =
                    packet.actor_data.0.get(&entity_data_key::FLAGS_TWO)
                else {
                    return Err("missing Bedrock flags".into());
                };
                assert_eq!(*word & (PHASES | UNRELATED), expected | UNRELATED);
            }
            Ok(())
        };
        w.emerge();
        phase(Some(flag::EMERGING))?;
        let mut emerge = super::EmergeGoal {
            emerge_ticks: w.emerge_ticks.clone(),
        };
        for _ in 0..super::EMERGE_DURATION {
            emerge.tick(w);
        }
        emerge.stop(w);
        phase(None)?;
        ticks(w, 20);
        phase(Some(flag::SNIFFING))?;
        ticks(w, 84);
        phase(None)?;
        restore(w, java, 120);
        ticks(w, 1);
        phase(Some(flag::ROARING))?;
        ticks(w, 84);
        phase(None)?;
        ticks(w, 200);
        phase(Some(flag::SONIC_BOOM))?;
        ticks(w, 60);
        phase(None)
    })
    .await
}

use super::{MAX_WARNING_LEVEL, SculkShriekerBlock, WARDEN_SPAWN_RANGE_XZ, WardenSpawnTracker};
use crate::{
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler,
        api::events::{EventPriority, entity::entity_spawn::EntitySpawnEvent},
    },
    server::Server,
};
use sculith_data::{
    Block,
    entity::{EntityPose, EntityType},
};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicI32, AtomicUsize, Ordering::Relaxed},
};

type Check = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct VetoFirst {
    attempts: AtomicUsize,
    last_id: AtomicI32,
}

impl EventHandler<EntitySpawnEvent> for VetoFirst {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.last_id.store(event.entity_id, Relaxed);
            if self.attempts.fetch_add(1, Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

async fn check_summon(modules: &str, enabled: bool) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, modules).await;
    assert_eq!(server.content.entity(&EntityType::WARDEN), enabled);

    // Every random candidate is valid. A denied spawn cannot look like a failed search.
    let origin = BlockPos::new(7, 110, 7);
    for x in -WARDEN_SPAWN_RANGE_XZ..=WARDEN_SPAWN_RANGE_XZ {
        for z in -WARDEN_SPAWN_RANGE_XZ..=WARDEN_SPAWN_RANGE_XZ {
            world.set_block_state(
                &origin.add(x, -1, z),
                Block::STONE.default_state.id,
                BlockFlags::FORCE_STATE,
            );
        }
    }
    let gate = Arc::new(VetoFirst::default());
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        gate.clone(),
        EventPriority::Normal,
        true,
    );
    let warn = || WardenSpawnTracker::try_warn(&world, &origin, &bedrock);
    let cooldown = || {
        for player in [&bedrock, &java] {
            let mut tracker = player
                .warden_spawn_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for _ in 0..200 {
                tracker.tick();
            }
        }
    };
    let summon = |warning| SculkShriekerBlock::try_summon_warden(&world, &origin, warning);
    for level in 1..MAX_WARNING_LEVEL {
        assert_eq!(warn(), Some(level));
        assert!(!summon(level));
        cooldown();
    }
    assert_eq!(gate.attempts.load(Relaxed), 0);
    assert_eq!(warn(), Some(MAX_WARNING_LEVEL));
    assert!(!summon(MAX_WARNING_LEVEL));
    assert_eq!(gate.attempts.load(Relaxed), usize::from(enabled));
    assert_eq!(warn(), None);
    if enabled {
        let denied = gate.last_id.load(Relaxed);
        assert!(world.get_entity_by_id(denied).is_none());
        assert!(!world.entity_tracker.has_entity_with_id(denied));
        cooldown();
        assert_eq!(warn(), Some(MAX_WARNING_LEVEL));
        assert!(summon(MAX_WARNING_LEVEL));
        assert_eq!(gate.attempts.load(Relaxed), 2);
        let accepted = gate.last_id.load(Relaxed);
        let actor = world.get_entity_by_id(accepted).ok_or("missing warden")?;
        assert_eq!(actor.get_entity().entity_type.id, EntityType::WARDEN.id);
        assert_eq!(actor.get_entity().pose.load(), EntityPose::Emerging);
        assert!(world.entity_tracker.has_entity_with_id(accepted));
        cooldown();
        assert_eq!(warn(), None, "nearby warden must block another warning");
    }

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_shrieker_veto_stops_search_until_the_next_warning() -> Check {
    check_summon("all", true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warden_shrieker_respects_partial_content_before_spawn_hooks() -> Check {
    check_summon("pigs", false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_receivers_claim_only_one_warning() -> Check {
    use crate::entity::EntityBase;
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    let pos = BlockPos::new(7, 100, 7);
    for player in [&bedrock, &java] {
        player.get_entity().set_pos(pos.to_centered_f64());
    }
    for round in 1..=12 {
        let (left, right) = rayon::join(
            || WardenSpawnTracker::try_warn(&world, &pos.west(), &bedrock),
            || WardenSpawnTracker::try_warn(&world, &pos.east(), &bedrock),
        );
        assert_ne!(left.is_some(), right.is_some());
        let warning = Some(round.min(MAX_WARNING_LEVEL));
        assert_eq!(left.or(right), warning);
        for player in [&bedrock, &java] {
            let mut tracker = player
                .warden_spawn_tracker
                .try_lock()
                .map_err(|_| "locked tracker")?;
            assert_eq!(tracker.to_nbt().get_int("warning_level"), warning);
            for _ in 0..200 {
                tracker.tick();
            }
        }
    }
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shrieker_ignores_the_cooldown_of_a_dying_player() -> Check {
    use crate::entity::EntityBase;

    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (_server, world, [bedrock, java], client) = mixed_content_session(&root, "all").await;
    let pos = BlockPos::new(7, 100, 7);
    java.get_entity().set_pos(pos.to_centered_f64());
    bedrock
        .get_entity()
        .set_pos(pos.add(24, 0, 0).to_centered_f64());
    assert_eq!(WardenSpawnTracker::try_warn(&world, &pos, &java), Some(1));

    bedrock.get_entity().set_pos(pos.to_centered_f64());
    assert_eq!(WardenSpawnTracker::try_warn(&world, &pos, &bedrock), None);
    java.living_entity.set_health(0.0);
    assert!(!java.get_entity().is_removed());
    assert_eq!(
        WardenSpawnTracker::try_warn(&world, &pos, &bedrock),
        Some(1)
    );

    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java session")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

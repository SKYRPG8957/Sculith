use super::{
    Entity, EntityBase, HitOutcome, ProjectileHit, Server, World, arrow::ArrowEntity,
    hit_target_or_deflect_self, snowball::SnowballEntity, trident::TridentEntity,
};
use crate::{
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, block::block_break::BlockBreakEvent,
        entity::projectile_hit::ProjectileHitEvent,
    },
};
use sculith_data::{Block, BlockDirection, block_properties::TargetProperties, entity::EntityType};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc, Mutex, PoisonError, Weak,
    atomic::{AtomicBool, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const POS: BlockPos = BlockPos::new(11, 101, 10);

fn place(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(
        &pos,
        block.default_state.id,
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn shoot(server: &Server, shot: &dyn EntityBase) {
    let outcome = hit_target_or_deflect_self(
        shot,
        ProjectileHit::Block {
            pos: POS,
            face: BlockDirection::West,
            hit_pos: POS.to_centered_f64(),
            normal: Vector3::new(-1.0, 0.0, 0.0),
            world_border: false,
        },
        server,
    );
    assert_eq!(outcome, HitOutcome::Hit);
}

#[derive(Debug, PartialEq)]
enum Notice {
    Impact(i32, Option<i32>, &'static Block),
    Break,
}

#[derive(Default)]
struct Listener {
    world: Weak<World>,
    cancel: AtomicBool,
    replace: AtomicBool,
    notices: Mutex<Vec<Notice>>,
    detach: std::sync::OnceLock<Weak<ArrowEntity>>,
}

impl Listener {
    fn install(server: &Server, world: &Arc<World>) -> Arc<Self> {
        let handler = Arc::new(Self {
            world: Arc::downgrade(world),
            ..Self::default()
        });
        server.plugin_manager.register::<ProjectileHitEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<BlockBreakEvent, _>(
            handler.clone(),
            EventPriority::Normal,
            true,
        );
        handler
    }

    fn take(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl EventHandler<ProjectileHitEvent> for Listener {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut ProjectileHitEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(world) = self.world.upgrade() {
                let notice =
                    Notice::Impact(event.entity_id, event.hit_entity_id, world.get_block(&POS));
                self.notices
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(notice);
                if self.replace.load(Relaxed) {
                    place(&world, POS, &Block::STONE);
                }
                if let Some(shot) = self.detach.get().and_then(Weak::upgrade)
                    && shot.entity.entity_id == event.entity_id
                {
                    shot.owner.clear();
                }
                event.cancelled = self.cancel.load(Relaxed);
            }
        })
    }
}

impl EventHandler<BlockBreakEvent> for Listener {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut BlockBreakEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.block_position == POS {
                self.notices
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(Notice::Break);
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arrows_notify_before_harvest_and_preserve_physical_contact_on_veto() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, _) = mixed_content_session(&dir, "all").await;
    let listener = Listener::install(&server, &world);
    place(&world, POS.down(), &Block::END_STONE);
    place(&world, POS, &Block::CHORUS_FLOWER);
    listener.cancel.store(true, Relaxed);
    for kind in [&EntityType::ARROW, &EntityType::SPECTRAL_ARROW] {
        let shot = ArrowEntity::new(
            Entity::new(world.clone(), POS.to_centered_f64(), kind),
            None,
        );
        shoot(&server, &shot);
        assert!(shot.flight.is_in_ground());
        assert_eq!(world.get_block(&POS), &Block::CHORUS_FLOWER);
        assert_eq!(
            listener.take(),
            [Notice::Impact(
                shot.entity.entity_id,
                None,
                &Block::CHORUS_FLOWER
            )]
        );
    }
    listener.cancel.store(false, Relaxed);
    let shot = ArrowEntity::new(
        Entity::new(world.clone(), POS.to_centered_f64(), &EntityType::ARROW),
        None,
    );
    shoot(&server, &shot);
    assert!(world.get_block_state(&POS).is_air());
    assert_eq!(
        listener.take(),
        [
            Notice::Impact(shot.entity.entity_id, None, &Block::CHORUS_FLOWER),
            Notice::Break
        ]
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trident_veto_and_replacement_skip_target_effects_without_bypassing_contact() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, _, _) = mixed_content_session(&dir, "all").await;
    let listener = Listener::install(&server, &world);
    for (cancel, replace) in [(true, false), (false, true), (false, false)] {
        place(&world, POS, &Block::TARGET);
        listener.cancel.store(cancel, Relaxed);
        listener.replace.store(replace, Relaxed);
        let shot = TridentEntity::new(
            Entity::new(world.clone(), POS.to_centered_f64(), &EntityType::TRIDENT),
            None,
        );
        shoot(&server, &shot);
        assert!(shot.flight.is_in_ground());
        assert_eq!(
            listener.take(),
            [Notice::Impact(shot.entity.entity_id, None, &Block::TARGET)]
        );
        assert_eq!(
            world.is_block_tick_scheduled(&POS, &Block::TARGET),
            !(cancel || replace)
        );
        if replace {
            assert_eq!(world.get_block(&POS), &Block::STONE);
        } else {
            let props = TargetProperties::from_state_id(world.get_block_state_id(&POS));
            assert_eq!(props.r#power, if cancel { 0 } else { 15 });
        }
    }
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snowball_contact_and_arrow_entity_callbacks_keep_their_original_scope() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [target, _], _) = mixed_content_session(&dir, "all").await;
    let listener = Listener::install(&server, &world);
    listener.cancel.store(true, Relaxed);
    place(&world, POS, &Block::TARGET);
    let snowball = SnowballEntity::new(Entity::new(
        world.clone(),
        POS.to_centered_f64(),
        &EntityType::SNOWBALL,
    ));
    shoot(&server, &snowball);
    assert!(listener.take().is_empty());
    let props = TargetProperties::from_state_id(world.get_block_state_id(&POS));
    assert_eq!(props.r#power, 15);

    listener.cancel.store(false, Relaxed);
    let shot = ArrowEntity::new(
        Entity::new(world.clone(), POS.to_centered_f64(), &EntityType::ARROW),
        None,
    );
    let victim = target.entity_id();
    let outcome = hit_target_or_deflect_self(
        &shot,
        ProjectileHit::Entity {
            entity: target,
            hit_pos: POS.to_centered_f64(),
            normal: Vector3::new(-1.0, 0.0, 0.0),
        },
        &server,
    );
    assert_eq!(outcome, HitOutcome::Hit);
    assert_eq!(
        listener.take(),
        [Notice::Impact(
            shot.entity.entity_id,
            Some(victim),
            &Block::TARGET
        )]
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn severing_the_owner_in_a_hook_does_not_grant_dispenser_privileges() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [owner, _], _) = mixed_content_session(&dir, "all").await;
    owner.gamemode.store(sculith_util::GameMode::Adventure);
    place(&world, POS.down(), &Block::END_STONE);
    place(&world, POS, &Block::CHORUS_FLOWER);
    let shot = Arc::new(ArrowEntity::new(
        Entity::new(world.clone(), POS.to_centered_f64(), &EntityType::ARROW),
        Some(owner.get_entity()),
    ));
    let listener = Listener::install(&server, &world);
    assert!(listener.detach.set(Arc::downgrade(&shot)).is_ok());
    shoot(&server, shot.as_ref());
    assert!(shot.owner.uuid().is_none());
    assert!(shot.flight.is_in_ground());
    assert_eq!(
        listener.take(),
        [Notice::Impact(
            shot.entity.entity_id,
            None,
            &Block::CHORUS_FLOWER
        )]
    );
    assert_eq!(world.get_block(&POS), &Block::CHORUS_FLOWER);
    world.level.shutdown().await;
    Ok(())
}

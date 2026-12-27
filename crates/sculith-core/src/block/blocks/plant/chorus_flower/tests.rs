use super::ChorusFlowerBlock;
use crate::{
    block::{BlockBehaviour, OnScheduledTickArgs, RandomTickArgs},
    entity::{
        Entity, EntityBase,
        item::ItemEntity,
        player::Player,
        projectile::{HitOutcome, ProjectileHit, arrow::ArrowEntity, hit_target_or_deflect_self},
    },
    net::bedrock::mixed_content_session,
    plugin::{BoxFuture, EventHandler, EventPriority, block::block_break::BlockBreakEvent},
    server::Server,
    world::{BUILD_MARKER_BYPASS, World},
};
use sculith_data::{Block, BlockDirection, entity::EntityType, item::Item, item_stack::ItemStack};
use sculith_protocol::{codec::var_int::VarInt, java::server::play::SUseItemOn};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
};
use sculith_world::world::BlockFlags;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const FLOWER: BlockPos = BlockPos::new(11, 100, 10);

fn set(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(
        &pos,
        block.default_state.id,
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn plant(world: &Arc<World>) {
    set(world, FLOWER.down(), &Block::END_STONE);
    set(world, FLOWER, &Block::CHORUS_FLOWER);
}

fn flowers(world: &World) -> usize {
    world
        .entities
        .load()
        .iter()
        .filter(|actor| !actor.get_entity().is_removed())
        .filter_map(|actor| actor.cast_any().downcast_ref::<ItemEntity>())
        .filter_map(ItemEntity::try_spawn_stack)
        .filter(|stack| stack.item.id == Item::CHORUS_FLOWER.id)
        .map(|stack| usize::from(stack.item_count))
        .sum()
}

fn arrow(world: &Arc<World>, shooter: Option<&Player>) -> ArrowEntity {
    let base = Entity::new(world.clone(), FLOWER.to_centered_f64(), &EntityType::ARROW);
    ArrowEntity::new(base, shooter.map(EntityBase::get_entity))
}

fn hit(server: &Server, shot: &ArrowEntity) -> HitOutcome {
    hit_target_or_deflect_self(
        shot,
        ProjectileHit::Block {
            pos: FLOWER,
            face: BlockDirection::West,
            hit_pos: FLOWER.to_centered_f64(),
            normal: Vector3::new(-1.0, 0.0, 0.0),
            world_border: false,
        },
        server,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn java_planted_chorus_grows_and_bedrock_mining_recovers_only_the_harvested_tip() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, java], _) = mixed_content_session(&dir, "all").await;
    set(&world, FLOWER.down(), &Block::END_STONE);
    java.inventory
        .set_held_item(ItemStack::new(1, &Item::CHORUS_FLOWER));
    let input = SUseItemOn {
        hand: VarInt(0),
        position: FLOWER.down(),
        face: VarInt(1),
        cursor_pos: Vector3::new(0.5, 1.0, 0.5),
        inside_block: false,
        is_against_world_border: false,
        sequence: VarInt(1),
    };
    let client = java.client.java().ok_or("missing Java client")?;
    assert!(client.handle_use_item_on(&java, &input, &server).is_ok());
    assert!(java.inventory.held_item().is_empty());
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    assert!(world.get_block_state(&FLOWER).has_random_ticks());
    ChorusFlowerBlock.random_tick(RandomTickArgs {
        world: &world,
        block: &Block::CHORUS_FLOWER,
        position: &FLOWER,
    });
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_PLANT);
    let tip = FLOWER.up();
    assert_eq!(world.get_block(&tip), &Block::CHORUS_FLOWER);
    assert!(bedrock.commit_block_break(
        &world,
        &tip,
        world.get_block_state(&tip),
        GameMode::Survival
    ));
    assert!(world.get_block_state(&tip).is_air());
    assert_eq!(flowers(&world), 1);
    set(&world, tip, &Block::CHORUS_FLOWER);
    set(&world, FLOWER, &Block::AIR);
    ChorusFlowerBlock.on_scheduled_tick(OnScheduledTickArgs {
        world: &world,
        block: &Block::CHORUS_FLOWER,
        position: &tip,
    });
    assert!(world.get_block_state(&tip).is_air());
    assert_eq!(flowers(&world), 1, "support loss has no harvesting entity");
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chorus_projectile_harvest_rolls_the_vanilla_table_once() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, players, _) = mixed_content_session(&dir, "all").await;
    // A dispenser has no owner, but its arrow is still the entity breaking the flower.
    for (index, shooter) in [Some(players[0].as_ref()), Some(players[1].as_ref()), None]
        .into_iter()
        .enumerate()
    {
        plant(&world);
        let shot = arrow(&world, shooter);
        assert_eq!(hit(&server, &shot), HitOutcome::Hit);
        assert!(world.get_block_state(&FLOWER).is_air());
        assert_eq!(flowers(&world), index + 1);
        assert_eq!(hit(&server, &shot), HitOutcome::Ignored);
        assert_eq!(flowers(&world), index + 1);
    }
    world.level.shutdown().await;
    Ok(())
}

#[derive(Default)]
struct HarvestHook {
    player_id: AtomicI32,
    cancel: AtomicBool,
    no_drop: AtomicBool,
    replace: AtomicBool,
    revoke: AtomicBool,
}

impl EventHandler<BlockBreakEvent> for HarvestHook {
    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut BlockBreakEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.block_position != FLOWER {
                return;
            }
            event.cancelled = self.cancel.load(Relaxed);
            if self.no_drop.load(Relaxed) {
                event.drop = false;
            }
            if let Some(player) = &event.player {
                self.player_id.store(player.entity_id(), Relaxed);
                if self.replace.load(Relaxed) {
                    set(&player.world(), FLOWER, &Block::STONE);
                }
                if self.revoke.load(Relaxed) {
                    server.permission_manager.set_permission(
                        player.gameprofile.id,
                        BUILD_MARKER_BYPASS,
                        false,
                    );
                }
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indirect_chorus_harvest_obeys_shooter_permissions_and_rechecks_after_hooks() -> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [bedrock, _], _) = mixed_content_session(&dir, "all").await;
    let hook = Arc::new(HarvestHook::default());
    server
        .plugin_manager
        .register::<BlockBreakEvent, _>(hook.clone(), EventPriority::Normal, true);
    plant(&world);
    let shoot = || hit(&server, &arrow(&world, Some(&bedrock)));
    let stale = arrow(&world, Some(&bedrock));
    let owner = stale
        .get_projectile_owner()
        .ok_or("arrow without an owner reference")?;
    owner.set_uuid(Some(uuid::Uuid::new_v4()));
    hit(&server, &stale);
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    hook.cancel.store(true, Relaxed);
    shoot();
    assert_eq!(hook.player_id.load(Relaxed), bedrock.entity_id());
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    hook.cancel.store(false, Relaxed);
    hook.no_drop.store(true, Relaxed);
    shoot();
    assert!(world.get_block_state(&FLOWER).is_air());
    assert_eq!(flowers(&world), 0);
    plant(&world);
    hook.no_drop.store(false, Relaxed);
    hook.replace.store(true, Relaxed);
    shoot();
    assert_eq!(world.get_block(&FLOWER), &Block::STONE);
    assert_eq!(flowers(&world), 0);
    hook.replace.store(false, Relaxed);
    plant(&world);
    bedrock.gamemode.store(GameMode::Adventure);
    shoot();
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    bedrock.gamemode.store(GameMode::Spectator);
    shoot();
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    bedrock.gamemode.store(GameMode::Survival);
    let marker = FLOWER.down().down();
    set(&world, marker, &Block::DENY);
    server
        .permission_manager
        .set_permission(bedrock.gameprofile.id, BUILD_MARKER_BYPASS, true);
    hook.revoke.store(true, Relaxed);
    hook.player_id.store(-1, Relaxed);
    shoot();
    assert_eq!(hook.player_id.load(Relaxed), bedrock.entity_id());
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    hook.revoke.store(false, Relaxed);
    shoot();
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    hit(&server, &arrow(&world, None));
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    assert_eq!(flowers(&world), 0);
    set(&world, marker, &Block::ALLOW);
    shoot();
    assert!(world.get_block_state(&FLOWER).is_air());
    assert_eq!(flowers(&world), 1);
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn base_arrows_do_not_harvest_disabled_chorus_flowers() -> Result {
    let dir = tempfile::tempdir()?;
    let (server, world, [bedrock, _], _) = mixed_content_session(&dir, "none").await;
    assert!(!server.content.item(&Item::CHORUS_FLOWER));
    plant(&world);
    hit(&server, &arrow(&world, Some(&bedrock)));
    assert_eq!(world.get_block(&FLOWER), &Block::CHORUS_FLOWER);
    assert_eq!(flowers(&world), 0);
    world.level.shutdown().await;
    Ok(())
}

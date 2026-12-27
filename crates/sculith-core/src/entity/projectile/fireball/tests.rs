use super::FireballEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        ai::goal::{Goal, blaze_attack::BlazeShootFireballGoal},
        bedrock_actor_spawn_packet,
        item::ItemEntity,
        mob::{
            blaze::BlazeEntity,
            ghast::{GhastEntity, GhastShootFireballGoal},
        },
        player::Player,
        projectile::{
            HitOutcome, ProjectileHit, hit_target_or_deflect_self,
            small_fireball::SmallFireballEntity,
        },
    },
    net::bedrock::{BedrockClient, mixed_content_session},
    server::Server,
    world::{
        World,
        loot::{LootContextParameters, generate_loot_from_handle},
    },
};
use sculith_data::{
    Block, BlockDirection, attributes::Attributes, damage::DamageType, entity::EntityType,
    item::Item, statistic::StatisticCategory,
};
use sculith_protocol::bedrock::client::set_actor_data::{
    MetadataValue, entity_data_flag, entity_data_key,
};
use sculith_util::math::{position::BlockPos, vector3::Vector3};
use sculith_world::world::BlockFlags;
use std::sync::{Arc, atomic::Ordering::Relaxed};

mod hooks;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Arena {
    _dir: tempfile::TempDir,
    world: Arc<World>,
    server: Arc<Server>,
    client: Arc<BedrockClient>,
    java: Arc<Player>,
    bedrock: Arc<Player>,
}

impl Arena {
    async fn new(modules: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, [bedrock, java], client) = mixed_content_session(&dir, modules).await;
        Ok(Self {
            _dir: dir,
            world,
            server,
            client,
            java,
            bedrock,
        })
    }

    async fn close(self) -> Result {
        self.world.players.store(Arc::default());
        self.java
            .client
            .java()
            .ok_or("missing Java session")?
            .close();
        self.client.close().await;
        self.world.level.shutdown().await;
        Ok(())
    }

    fn ghast(&self) -> Arc<GhastEntity> {
        let ghast = GhastEntity::new(Entity::new(
            self.world.clone(),
            Vector3::new(12.5, 100.0, 2.5),
            &EntityType::GHAST,
        ));
        assert!(self.world.spawn_entity(ghast.clone()));
        ghast.mob_entity.set_target(Some(self.java.clone()));
        ghast
    }

    fn blaze(&self) -> Arc<BlazeEntity> {
        let blaze = BlazeEntity::new(Entity::new(
            self.world.clone(),
            Vector3::new(12.5, 100.0, 2.5),
            &EntityType::BLAZE,
        ));
        assert!(self.world.spawn_entity(blaze.clone()));
        blaze.entity.set_target(Some(self.java.clone()));
        blaze
    }

    fn shots(&self, kind: &EntityType) -> Vec<Arc<dyn EntityBase>> {
        self.world
            .entities
            .load()
            .iter()
            .filter(|e| e.get_entity().entity_type == kind)
            .cloned()
            .collect()
    }

    fn wall(&self, block: &Block) {
        for y in 100..105 {
            place(&self.world, BlockPos::new(12, y, 6), block);
        }
    }
}

fn place(world: &Arc<World>, pos: BlockPos, block: &Block) {
    world.set_block_state(
        &pos,
        block.default_state.id,
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn assert_owner(actor: &dyn EntityBase, expected: &dyn EntityBase) {
    let id = expected.get_entity().entity_id;
    for current in [false, true] {
        let data = bedrock_actor_spawn_packet(actor, current).actor_data;
        assert!(
            matches!(data.0.get(&entity_data_key::OWNER),Some(MetadataValue::Int64(value)) if *value == i64::from(id))
        );
    }
}

fn assert_ghast_charge(mob: &GhastEntity, active: bool) {
    assert_eq!(mob.is_charging(), active);
    for current in [false, true] {
        let data = bedrock_actor_spawn_packet(mob, current).actor_data;
        assert!(
            matches!(data.0.get(&entity_data_key::CHARGE_AMOUNT),Some(MetadataValue::Byte(value)) if *value == i8::from(active))
        );
    }
}

fn assert_blaze_charge(mob: &BlazeEntity, active: bool) {
    assert_eq!(mob.is_charged(), active);
    for current in [false, true] {
        let data = bedrock_actor_spawn_packet(mob, current).actor_data;
        let flags = data.0.get(&entity_data_key::FLAGS);
        assert!(
            matches!(flags,Some(MetadataValue::Int64(value)) if (*value & (1i64 << entity_data_flag::ON_FIRE) != 0) == active)
        );
    }
}

#[tokio::test]
async fn ghast_needs_sight_and_charges_only_inside_sixty_four_blocks() -> Result {
    let a = Arena::new("all").await?;
    let mob = a.ghast();
    let mut goal = GhastShootFireballGoal::new(Arc::downgrade(&mob));
    assert!(goal.can_start(&*mob));
    goal.start(&*mob);
    a.wall(&Block::STONE);
    for _ in 0..21 {
        goal.tick(&*mob);
    }
    assert!(a.shots(&EntityType::FIREBALL).is_empty());
    a.wall(&Block::AIR);
    mob.mob_entity
        .sensing
        .try_lock()
        .map_err(|_| "busy sensing")?
        .tick();
    let near = a.java.position();
    a.java.get_entity().set_pos(Vector3::new(12.5, 100.0, 66.5));
    for _ in 0..21 {
        goal.tick(&*mob);
    }
    assert!(a.shots(&EntityType::FIREBALL).is_empty());
    a.java.get_entity().set_pos(near);
    for _ in 0..11 {
        goal.tick(&*mob);
    }
    assert_ghast_charge(&mob, true);
    a.wall(&Block::STONE);
    mob.mob_entity
        .sensing
        .try_lock()
        .map_err(|_| "busy sensing")?
        .tick();
    goal.tick(&*mob);
    assert_ghast_charge(&mob, false);
    a.wall(&Block::AIR);
    mob.mob_entity
        .sensing
        .try_lock()
        .map_err(|_| "busy sensing")?
        .tick();
    for _ in 0..9 {
        goal.tick(&*mob);
    }
    assert!(a.shots(&EntityType::FIREBALL).is_empty());
    goal.tick(&*mob);
    let shots = a.shots(&EntityType::FIREBALL);
    assert_eq!(shots.len(), 1);
    let shot = shots.first().ok_or("no fireball")?;
    assert_owner(shot.as_ref(), mob.as_ref());
    assert_ghast_charge(&mob, false);
    let point = shot.get_entity().pos.load();
    assert_eq!(point, Vector3::new(12.5, 102.5, 6.5));
    let aim = Vector3::new(0.0, a.java.get_entity().get_y(0.5) - point.y, 4.0).normalize();
    assert!((shot.get_entity().velocity.load().normalize() - aim).length() < 1.0e-6);
    for _ in 0..59 {
        goal.tick(&*mob);
    }
    assert_eq!(a.shots(&EntityType::FIREBALL).len(), 1);
    goal.tick(&*mob);
    assert_eq!(a.shots(&EntityType::FIREBALL).len(), 2);
    a.close().await
}

#[tokio::test]
async fn blaze_uses_its_current_range_then_fires_three_shots_six_ticks_apart() -> Result {
    let a = Arena::new("all").await?;
    let mob = a.blaze();
    let mut goal = BlazeShootFireballGoal::new(Arc::downgrade(&mob));
    goal.start(&*mob);
    mob.entity
        .living_entity
        .set_attribute_base(&Attributes::FOLLOW_RANGE, 8.0);
    for _ in 0..70 {
        goal.tick(&*mob);
    }
    assert!(a.shots(&EntityType::SMALL_FIREBALL).is_empty());
    mob.entity
        .living_entity
        .set_attribute_base(&Attributes::FOLLOW_RANGE, 48.0);
    for tick in 1..=79 {
        goal.tick(&*mob);
        let expected = match tick {
            ..=60 => 0,
            61..=66 => 1,
            67..=72 => 2,
            _ => 3,
        };
        assert_eq!(a.shots(&EntityType::SMALL_FIREBALL).len(), expected);
        if tick == 1 || tick == 79 {
            assert_blaze_charge(&mob, tick == 1);
        }
    }
    for shot in a.shots(&EntityType::SMALL_FIREBALL) {
        assert_owner(shot.as_ref(), mob.as_ref());
        assert!(
            (shot.get_entity().pos.load().y - (mob.get_entity().get_y(0.5) + 0.5)).abs() < 1.0e-6
        );
    }
    a.close().await
}

fn hurt(ghast: &GhastEntity, source: &dyn EntityBase, owner: &dyn EntityBase) -> bool {
    ghast.damage_with_context(
        ghast,
        6.0,
        DamageType::FIREBALL,
        None,
        Some(source),
        Some(owner),
    )
}

fn aimed(a: &Arena, shooter: &Entity) -> Arc<FireballEntity> {
    let actor = Entity::new(
        a.world.clone(),
        a.bedrock.position() + Vector3::new(0.0, 1.5, -1.5),
        &EntityType::FIREBALL,
    );
    Arc::new(FireballEntity::new_shot(
        actor,
        shooter,
        Vector3::new(0.0, 0.0, 1.0),
    ))
}

fn small(a: &Arena, shooter: &Entity) -> SmallFireballEntity {
    let actor = Entity::new(
        a.world.clone(),
        Vector3::new(12.5, 101.0, 5.0),
        &EntityType::SMALL_FIREBALL,
    );
    SmallFireballEntity::new_shot(actor, shooter, Vector3::new(0.0, 0.0, 1.0))
}

#[tokio::test]
async fn reflected_large_fireball_credits_the_player_and_drops_real_ghast_loot() -> Result {
    let a = Arena::new("all").await?;
    let ghast = a.ghast();
    let shot: Arc<dyn EntityBase> = aimed(&a, ghast.get_entity());
    assert!(a.world.spawn_entity(shot.clone()));
    let player = &a.bedrock;
    let living = &ghast.mob_entity.living_entity;
    let health = living.health.load();
    assert!(!hurt(&ghast, shot.as_ref(), ghast.as_ref()));
    assert!(!hurt(
        &ghast,
        &small(&a, player.get_entity()),
        player.as_ref()
    ));
    assert_eq!(living.health.load(), health);

    a.bedrock.get_entity().set_rotation(180.0, 0.0);
    player.attack_from_client(&a.server, &a.world, &shot);
    assert_eq!(
        shot.get_projectile_owner().and_then(|owner| owner.uuid()),
        Some(player.gameprofile.id)
    );
    assert!(shot.get_entity().velocity.load().z < -0.99);
    assert_owner(shot.as_ref(), player.as_ref());
    ghast.get_entity().invulnerable.store(true, Relaxed);
    assert!(!hurt(&ghast, shot.as_ref(), player.as_ref()));
    ghast.get_entity().invulnerable.store(false, Relaxed);

    // Select a non-empty roll from the real pack, then use that exact seed
    // through LivingEntity::on_death, including the real item entity spawn.
    let table = a
        .world
        .get_loot_table("minecraft:entities/ghast")
        .ok_or("missing ghast loot")?;
    let params = LootContextParameters {
        killed_by_player: Some(true),
        ..Default::default()
    };
    let seed = (1..=64)
        .find(|seed| {
            generate_loot_from_handle(&table, *seed, &params)
                .iter()
                .any(|s| s.item.id == Item::GHAST_TEAR.id && !s.is_empty())
        })
        .ok_or("no ghast tear rolls")?;
    ghast.mob_entity.death_loot_table_seed.store(seed, Relaxed);
    let hit = ghast.get_entity().pos.load() + Vector3::new(0.0, 2.0, 2.0);
    shot.get_entity().set_pos(hit);
    let outcome = hit_target_or_deflect_self(
        shot.as_ref(),
        ProjectileHit::Entity {
            entity: ghast.clone(),
            hit_pos: hit,
            normal: Vector3::new(0.0, 0.0, 1.0),
        },
        &a.server,
    );
    assert_eq!(outcome, HitOutcome::Hit);
    assert!(living.is_dead_or_dying());
    assert_eq!(
        player.get_stat(StatisticCategory::Killed, EntityType::GHAST.id as i32),
        1
    );
    assert!(a.shots(&EntityType::ITEM).iter().any(|actor| {
        actor
            .cast_any()
            .downcast_ref::<ItemEntity>()
            .is_some_and(|item| {
                item.get_item_stack()
                    .try_lock()
                    .is_ok_and(|stack| stack.item.id == Item::GHAST_TEAR.id && stack.item_count > 0)
            })
    }));
    a.close().await
}

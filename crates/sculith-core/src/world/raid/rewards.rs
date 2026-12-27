use super::Raid;
use crate::{
    data::advancement_data::AdvancementManager,
    entity::{
        Entity, EntityBase,
        player::{Player, advancement::PlayerAdvancement},
        projectile::{ProjectileHit, arrow::ArrowEntity},
        r#type::from_type,
    },
    net::bedrock::mixed_content_session,
    plugin::{
        BoxFuture, EventHandler, EventPriority, api::events::entity::entity_spawn::EntitySpawnEvent,
    },
    server::Server,
    world::World,
};
use sculith_data::{
    Advancement, damage::DamageType, effect::StatusEffect, entity::EntityType,
    statistic::CustomStatistic,
};
use sculith_util::{
    difficulty::Difficulty,
    math::{position::BlockPos, vector3::Vector3},
};
use std::sync::{
    Arc, PoisonError, Weak,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use uuid::Uuid;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const HOME: BlockPos = BlockPos::new(7, 99, 6);

fn start(world: &Arc<World>) {
    let mut raid = Raid::new(1, HOME, Difficulty::Easy);
    raid.set_raid_omen_level(1);
    raid.raid_cooldown_ticks = 1;
    raid.wave_spawn_pos = Some(HOME);
    let mut active = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
    active.next_id = 1;
    active.raid_map.insert(1, raid);
}

// Skip only the countdown between groups, not spawning, membership, deaths or awards.
fn wave(world: &Arc<World>) -> Vec<Arc<dyn EntityBase>> {
    let mut active =
        std::mem::take(&mut *world.raids.lock().unwrap_or_else(PoisonError::into_inner));
    if let Some(raid) = active.get_mut(1) {
        raid.raid_cooldown_ticks = 1;
        raid.wave_spawn_pos = Some(HOME);
    }
    active.tick(world);
    let members = active.get(1).map(Raid::get_all_raiders).unwrap_or_default();
    *world.raids.lock().unwrap_or_else(PoisonError::into_inner) = active;
    members
        .into_iter()
        .filter_map(|id| world.get_entity_by_uuid(id))
        .collect()
}

fn arrow(world: &Arc<World>, target: &Arc<dyn EntityBase>, owner: Option<&Player>) {
    let pos = target.get_entity().pos.load();
    let arrow = Arc::new(ArrowEntity::new(
        Entity::new(world.clone(), pos, &EntityType::ARROW),
        owner.map(EntityBase::get_entity),
    ));
    arrow.get_entity().set_velocity(Vector3::new(1.0, 0.0, 0.0));
    arrow.set_base_damage(500.0);
    assert!(world.spawn_entity(arrow.clone()));
    arrow.on_hit(ProjectileHit::Entity {
        entity: target.clone(),
        hit_pos: pos,
        normal: Vector3::default(),
    });
}

fn strike(target: &Arc<dyn EntityBase>, player: &Player, damage: f32) {
    assert!(target.damage_with_context(
        target.as_ref(),
        damage,
        DamageType::PLAYER_ATTACK,
        None,
        Some(player),
        Some(player)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_wins_credit_the_final_blow_and_owned_arrows_once_across_editions() -> Result {
    for index in 0..2 {
        let dir = tempfile::tempdir()?;
        crate::content::install_for_test(&dir)?;
        let (server, world, players, client) = mixed_content_session(&dir, "all").await;
        let manager = Arc::new(AdvancementManager::new(dir.path(), true, false));
        for player in &players {
            let mut progress = PlayerAdvancement::new(manager.clone(), player.gameprofile.id);
            progress.set_player(player);
            *player
                .advancements
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = progress;
        }
        let hero = &players[index];
        let bystander = &players[1 - index];
        start(&world);
        for number in 1..=3 {
            let group = wave(&world);
            assert!(group.len() >= 3);
            for target in &group {
                let raider = target
                    .get_mob()
                    .and_then(|m| m.as_raider())
                    .ok_or("not a raider")?;
                assert_eq!(raider.get_raider_data().raid_id.load(), Some(1));
                assert_eq!(raider.get_wave(), number);
            }
            // A previous player hit may count for loot, but not a dispenser's killing shot.
            strike(&group[0], bystander, 1.0);
            arrow(&world, &group[0], None);
            arrow(&world, &group[1], Some(hero));
            {
                let active = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
                let raid = active.get(1).ok_or("lost raid after arrows")?;
                assert_eq!(raid.get_total_raiders_alive(), group.len() - 2);
                assert!(raid.heroes_of_the_village.contains(&hero.gameprofile.id));
                assert!(
                    !raid
                        .heroes_of_the_village
                        .contains(&bystander.gameprofile.id)
                );
            };
            for target in &group[2..] {
                strike(target, hero, 500.0);
            }
            let active = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
            let raid = active.get(1).ok_or("lost raid")?;
            assert_eq!(raid.get_total_raiders_alive(), 0);
            assert_eq!(raid.heroes_of_the_village.len(), 1);
            assert!(raid.heroes_of_the_village.contains(&hero.gameprofile.id));
            assert!(raid.group_to_leader_map.is_empty());
            assert!(!hero.has_effect(&StatusEffect::HERO_OF_THE_VILLAGE));
        }
        let mut active =
            std::mem::take(&mut *world.raids.lock().unwrap_or_else(PoisonError::into_inner));
        for _ in 0..65 {
            active.tick(&world);
        }
        assert!(active.get(1).is_some_and(Raid::is_victory));
        let reward = hero
            .get_effect(&StatusEffect::HERO_OF_THE_VILLAGE)
            .ok_or("missing hero effect")?;
        assert_eq!((reward.duration, reward.amplifier), (48_000, 0));
        assert_eq!(hero.get_custom_stat(CustomStatistic::RaidWin), 1);
        assert!(hero.has_advancement(Advancement::ADVENTURE_HERO_OF_THE_VILLAGE));
        assert!(!bystander.has_effect(&StatusEffect::HERO_OF_THE_VILLAGE));
        assert!(!bystander.has_advancement(Advancement::ADVENTURE_HERO_OF_THE_VILLAGE));
        assert_eq!(bystander.get_custom_stat(CustomStatistic::RaidWin), 0);
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_deaths_exclude_non_members_and_other_worlds() -> Result {
    let dir = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    crate::content::install_for_test(&other)?;
    let (server, world, [local, _], client) = mixed_content_session(&dir, "all").await;
    let (second, other_world, [remote, _], other_client) =
        mixed_content_session(&other, "all").await;
    start(&world);
    let group = wave(&world);
    let unrelated = from_type(&EntityType::PILLAGER, HOME.to_f64(), &world, Uuid::new_v4());
    let raider = unrelated
        .get_mob()
        .and_then(|m| m.as_raider())
        .ok_or("not a raider")?;
    raider.get_raider_data().raid_id.store(Some(1));
    raider.set_wave(1);
    assert!(world.spawn_entity(unrelated.clone()));
    strike(&unrelated, &local, 500.0);
    // An old projectile reference can outlive its owner's departure from this world.
    let dead = group
        .first()
        .ok_or("empty group")?
        .get_living_entity()
        .ok_or("not living")?;
    dead.on_death(DamageType::ARROW, None, Some(remote.as_ref()));
    dead.on_death(
        DamageType::PLAYER_ATTACK,
        Some(local.as_ref()),
        Some(local.as_ref()),
    );
    {
        let raids = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
        let raid = raids.get(1).ok_or("missing raid")?;
        assert!(raid.heroes_of_the_village.is_empty());
        assert_eq!(raid.get_total_raiders_alive(), group.len() - 1);
    };
    for (server, world, client) in [(server, world, client), (second, other_world, other_client)] {
        world.players.store(Arc::default());
        client.close().await;
        server.shutdown().await;
    }
    Ok(())
}

struct DuringWave {
    defender: Weak<Player>,
    fired: AtomicBool,
}

impl EventHandler<EntitySpawnEvent> for DuringWave {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.entity_type != EntityType::PILLAGER.id.to_string() {
                return;
            }
            let Some(victim) = event
                .world
                .entities
                .load()
                .iter()
                .find(|e| e.get_entity().entity_type == &EntityType::PILLAGER)
                .cloned()
            else {
                return;
            };
            if self.fired.swap(true, Relaxed) {
                return;
            }
            event.cancelled = true;
            let also_started = event.world.raids.try_lock().ok().and_then(|mut other| {
                other.create_or_extend_raid(BlockPos::new(512, 99, 512), &event.world)
            });
            assert_eq!(also_started, Some(2));
            if let Some(player) = self.defender.upgrade() {
                strike(&victim, &player, 500.0);
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raid_spawn_hook_can_veto_an_actor_and_kill_another_without_losing_the_active_wave()
-> Result {
    let dir = tempfile::tempdir()?;
    crate::content::install_for_test(&dir)?;
    let (server, world, [actor, _], client) = mixed_content_session(&dir, "all").await;
    start(&world);
    let hook = Arc::new(DuringWave {
        defender: Arc::downgrade(&actor),
        fired: AtomicBool::new(false),
    });
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        hook.clone(),
        EventPriority::Normal,
        true,
    );
    world.tick(&server);
    assert!(hook.fired.load(Relaxed));
    {
        let active = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(active.get(2).is_some());
        let raid = active.get(1).ok_or("lost original raid")?;
        assert_eq!(raid.center, HOME);
        assert!(raid.heroes_of_the_village.contains(&actor.gameprofile.id));
        for id in raid.get_all_raiders() {
            let found = world.get_entity_by_uuid(id).ok_or("phantom wave member")?;
            assert!(
                found
                    .get_living_entity()
                    .is_some_and(crate::entity::living::LivingEntity::is_alive)
            );
        }
    }
    world.players.store(Arc::default());
    client.close().await;
    server.shutdown().await;
    Ok(())
}

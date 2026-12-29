use super::{DragonFight, DragonRespawnStage, EndCrystalEntity, World};
use crate::entity::{
    Entity, EntityBase, ai::test_support::world_in_dimension, living::LivingEntity,
};
use sculith_data::{Block, damage::DamageType, dimension::Dimension, entity::EntityType};
use sculith_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use sculith_world::chunk::ChunkData;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const PORTAL: BlockPos = BlockPos::new(0, 65, 0);
const OPENING: BlockPos = BlockPos::new(1, 65, 0);

fn arena(directory: &tempfile::TempDir) -> Arc<World> {
    let world = world_in_dimension(directory, Dimension::THE_END.clone());
    for x in -1..=0 {
        for z in -1..=0 {
            world
                .level
                .loaded_chunks
                .insert(Vector2::new(x, z), ChunkData::empty_sync(x, z));
        }
    }
    world
}

fn begin(world: &Arc<World>, fight: &Mutex<DragonFight>) -> [Arc<EndCrystalEntity>; 4] {
    let mut state = fight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.needs_state_scanning = false;
    state.dragon_killed = true;
    state.previously_killed = true;
    state.exit_portal_location = Some(PORTAL);
    state.spawn_exit_portal(world, true);
    // Keep the short test inside a single arena-presence interval.
    state.skip_arena_loaded_check();
    state.ticks_since_last_player_scan = 0;
    state.bossbar_players.push(Uuid::new_v4());
    assert_eq!(world.get_block(&OPENING), &Block::END_PORTAL);
    let crystals = [(0, -3), (0, 3), (-3, 0), (3, 0)].map(|(x, z)| {
        let crystal = Arc::new(EndCrystalEntity::new(Entity::new(
            world.clone(),
            Vector3::new(f64::from(x) + 0.5, 66.0, f64::from(z) + 0.5),
            &EntityType::END_CRYSTAL,
        )));
        assert!(world.spawn_entity(crystal.clone()));
        crystal
    });
    state.try_respawn(world);
    assert_eq!(state.respawn_stage, Some(DragonRespawnStage::Start));
    assert_eq!(world.get_block(&OPENING), &Block::AIR);
    crystals
}

#[tokio::test]
async fn lost_ritual_crystal_restores_the_exit_and_clears_remaining_beams() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let crystals = begin(&world, fight);
    DragonFight::tick(fight, &world);
    assert!(crystals.iter().all(|c| c.beam_target().is_some()));
    // Direct removal, such as a plugin discard, doesn't call damage_with_context.
    crystals[0].get_entity().remove();
    DragonFight::tick(fight, &world);
    {
        let state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.dragon_killed && !state.is_respawning());
        assert!(state.respawn_crystals.is_empty());
        assert_eq!(state.respawn_time, 0);
    };
    assert_eq!(world.get_block(&OPENING), &Block::END_PORTAL);
    assert!(crystals.iter().skip(1).all(|c| c.beam_target().is_none()));
    world.level.shutdown().await;
    Ok(())
}

fn prepare_pillar_terrain(world: &World, chunk: Vector2<i32>) {
    for x in chunk.x - 1..=chunk.x + 1 {
        for z in chunk.y - 1..=chunk.y + 1 {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(x, z))
                .or_insert_with(|| ChunkData::empty_sync(x, z));
        }
    }
}

#[tokio::test]
async fn initial_pillar_beam_starts_at_zero_and_protected_crystal_resets_on_abort() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let crystals = begin(&world, fight);
    DragonFight::tick(fight, &world);
    {
        let mut state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(state.respawn_time, 0);
        state.respawn_time = 100;
    };
    DragonFight::tick(fight, &world);
    DragonFight::tick(fight, &world);
    let spike = DragonFight::get_spikes()[0];
    let top = BlockPos::new(spike.center_x, spike.height + 1, spike.center_z);
    assert!(crystals.iter().all(|c| c.beam_target() == Some(top)));
    let chunk = top.chunk_position();
    prepare_pillar_terrain(&world, chunk);
    world.level.get_entity_chunk(chunk).await?;
    world.level.mark_chunks_as_newly_watched(&[chunk]);
    world.queue_entity_chunk_changes([chunk]);
    world.apply_entity_chunk_changes();
    fight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .respawn_time = 39;
    DragonFight::tick(fight, &world);
    assert_eq!(world.get_block(&top.down()), &Block::BEDROCK);
    assert_eq!(world.get_block(&top.down().down()), &Block::OBSIDIAN);
    let rebuilt = world
        .entities
        .load()
        .iter()
        .find(|actor| actor.get_entity().block_pos.load() == top)
        .cloned()
        .ok_or("missing pillar crystal")?;
    let crystal = rebuilt
        .cast_any()
        .downcast_ref::<EndCrystalEntity>()
        .ok_or("wrong pillar entity")?;
    assert!(crystal.is_invulnerable());
    let target = BlockPos::new(0, 128, 0);
    assert_eq!(crystal.beam_target(), Some(target));
    let id = crystal.get_entity().entity_uuid;
    world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([chunk]));
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(id).is_none());
    world.level.get_entity_chunk(chunk).await?;
    world.level.mark_chunks_as_newly_watched(&[chunk]);
    world.queue_entity_chunk_changes([chunk]);
    world.apply_entity_chunk_changes();
    let restored = world
        .get_entity_by_uuid(id)
        .ok_or("pillar missing after load")?;
    let crystal = restored
        .cast_any()
        .downcast_ref::<EndCrystalEntity>()
        .ok_or("pillar changed type")?;
    assert!(crystal.is_invulnerable() && crystal.show_bottom());
    assert_eq!(crystal.beam_target(), Some(target));
    assert!(!crystal.damage_with_context(crystal, 1.0, DamageType::GENERIC, None, None, None));
    assert!(!crystal.get_entity().is_removed());
    fight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .abort_respawn_sequence(&world);
    assert!(!crystal.is_invulnerable());
    assert_eq!(crystal.beam_target(), None);
    world.level.shutdown().await;
    Ok(())
}

async fn load_ritual_columns(world: &Arc<World>, fight: &Mutex<DragonFight>) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            world.apply_entity_chunk_changes();
            if fight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ritual_columns_ready(world)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

fn pillar(world: &Arc<World>, top: BlockPos) -> Arc<EndCrystalEntity> {
    let pos = Vector3::new(
        f64::from(top.0.x) + 0.5,
        f64::from(top.0.y),
        f64::from(top.0.z) + 0.5,
    );
    Arc::new(EndCrystalEntity::new(Entity::new(
        world.clone(),
        pos,
        &EntityType::END_CRYSTAL,
    )))
}

#[tokio::test]
async fn rebuilding_a_cold_pillar_waits_for_its_protected_crystal() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let _altar = begin(&world, fight);
    let spike = DragonFight::get_spikes()[0];
    let top = BlockPos::new(spike.center_x, spike.height + 1, spike.center_z);
    let chunk = top.chunk_position();
    prepare_pillar_terrain(&world, chunk);
    world.level.get_entity_chunk(chunk).await?;
    world.level.mark_chunks_as_newly_watched(&[chunk]);
    world.queue_entity_chunk_changes([chunk]);
    world.apply_entity_chunk_changes();
    let original = pillar(&world, top);
    original.set_invulnerable(true);
    let id = original.get_entity().entity_uuid;
    assert!(world.spawn_entity(original));
    world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([chunk]));
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(id).is_none());

    let stage = DragonRespawnStage::SummoningPillars;
    let cursor = {
        let mut state = fight.lock().map_err(|_| "fight")?;
        state.skip_arena_loaded_check = false;
        state.respawn_stage = Some(stage);
        state.respawn_time = 39;
        assert!(state.tick_respawn_stage(&world, stage).is_none());
        state.respawn_time
    };
    assert_eq!(cursor, 39);
    load_ritual_columns(&world, fight).await?;
    let effect = fight
        .lock()
        .map_err(|_| "fight")?
        .tick_respawn_stage(&world, stage)
        .ok_or("missing pillar rebuild")?;
    effect.apply(fight, &world);
    let live = world.entities.load_full();
    let found: Vec<_> = live
        .iter()
        .map(|a| a.get_entity())
        .filter(|e| e.entity_type == &EntityType::END_CRYSTAL && e.block_pos.load() == top)
        .map(|e| e.entity_uuid)
        .collect();
    assert_eq!(found, [id]);
    assert!(world.level.is_chunk_watched(&chunk));
    fight
        .lock()
        .map_err(|_| "fight")?
        .abort_respawn_sequence(&world);
    assert!(!world.level.is_chunk_watched(&chunk));
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn old_ritual_save_restores_only_finished_pillars_and_keeps_its_cursor() -> TestResult {
    let directory = tempfile::tempdir()?;
    let stage = DragonRespawnStage::SummoningPillars;
    let tops =
        DragonFight::get_spikes().map(|s| BlockPos::new(s.center_x, s.height + 1, s.center_z));
    let world = arena(&directory);
    let (altar, ids) = {
        let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
        let crystals = begin(&world, fight);
        let altar = crystals[0].get_entity().entity_uuid;
        let ids = [tops[0], tops[1]].map(|top| {
            let actor = pillar(&world, top);
            let id = actor.get_entity().entity_uuid;
            assert!(world.spawn_entity(actor));
            id
        });
        let mut state = fight.lock().map_err(|_| "fight")?;
        state.ritual_id = None;
        state.respawn_stage = Some(stage);
        state.respawn_time = 41;
        (altar, ids)
    };
    world.shutdown().await;
    drop(world);
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    load_ritual_columns(&world, fight).await?;
    let id = {
        let mut state = fight.lock().map_err(|_| "fight")?;
        assert_eq!(state.respawn_time, 41);
        assert_eq!(state.ritual_id, None);
        assert!(state.tick_respawn_stage(&world, stage).is_none());
        assert_eq!(state.respawn_time, 42);
        state.ritual_id.ok_or("missing ritual id")?
    };
    for (actor, protected, target) in [
        (altar, false, Some(tops[1])),
        (ids[0], true, Some(BlockPos::new(0, 128, 0))),
        (ids[1], false, None),
    ] {
        let entity = world
            .get_entity_by_uuid(actor)
            .ok_or("missing saved crystal")?;
        let crystal = entity
            .cast_any()
            .downcast_ref::<EndCrystalEntity>()
            .ok_or("wrong type")?;
        assert_eq!(crystal.is_invulnerable(), protected);
        assert_eq!(crystal.beam_target(), target);
    }
    world.shutdown().await;
    let resumed = arena(&directory);
    let fight = resumed.dragon_fight.as_ref().ok_or("End fight")?;
    assert_eq!(fight.lock().map_err(|_| "fight")?.ritual_id, Some(id));
    load_ritual_columns(&resumed, fight).await?;
    let saved = resumed.get_entity_by_uuid(ids[0]).ok_or("missing pillar")?;
    let crystal = saved
        .cast_any()
        .downcast_ref::<EndCrystalEntity>()
        .ok_or("wrong type")?;
    assert!(crystal.is_invulnerable());
    assert_eq!(crystal.beam_target(), Some(BlockPos::new(0, 128, 0)));
    resumed.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn a_cold_pillar_releases_only_ritual_protection_when_the_fight_ends() -> TestResult {
    use crate::entity::r#type::load_entity_from_nbt;
    use sculith_nbt::compound::NbtCompound;

    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let crystals = begin(&world, fight);
    let ritual = fight
        .lock()
        .map_err(|_| "fight")?
        .ritual_id
        .ok_or("ritual")?;
    let target = BlockPos::new(-12, 128, 33);
    let pos = Vector3::new(4.5, 69.0, 4.5);
    let base = Entity::new(world.clone(), pos, &EntityType::END_CRYSTAL);
    let crystal = EndCrystalEntity::new(base);
    crystal.set_invulnerable(true);
    crystal.aim_ritual_beam(Some(target), ritual, true);
    let mut pillar = NbtCompound::new();
    crystal.write_nbt(&mut pillar);
    assert_eq!(pillar.get_bool("Invulnerable"), Some(true));
    assert_eq!(
        pillar.get_int_array("beam_target"),
        Some([-12, 128, 33].as_slice())
    );
    crystal.set_show_bottom(false);
    crystal.set_beam_target(Some(target));
    let mut custom = NbtCompound::new();
    crystal.write_nbt(&mut custom);
    fight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .abort_respawn_sequence(&world);
    let next_ritual = {
        let mut state = fight.lock().map_err(|_| "fight")?;
        let ids = crystals
            .iter()
            .map(|c| c.get_entity().entity_uuid)
            .collect();
        state.respawn_dragon(&world, ids);
        assert!(state.is_respawning());
        state.ritual_id
    };
    assert_ne!(next_ritual, Some(ritual));
    for (record, protected, bottom) in [(&pillar, false, true), (&custom, true, false)] {
        let restored = load_entity_from_nbt(record, pos, &world).ok_or("crystal")?;
        let actor = restored
            .cast_any()
            .downcast_ref::<EndCrystalEntity>()
            .ok_or("wrong type")?;
        assert_eq!(actor.beam_target(), protected.then_some(target));
        assert_eq!(actor.is_invulnerable(), protected);
        assert_eq!(actor.show_bottom(), bottom);
    }
    world.level.shutdown().await;
    Ok(())
}

struct BlastObserver {
    entity: Entity,
    hit: AtomicBool,
    locked: AtomicBool,
}

impl EntityBase for BlastObserver {
    fn get_entity(&self) -> &Entity {
        &self.entity
    }
    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.hit.store(true, Relaxed);
        if self
            .entity
            .world
            .load()
            .dragon_fight
            .as_ref()
            .is_some_and(|fight| fight.try_lock().is_err())
        {
            self.locked.store(true, Relaxed);
        }
        true
    }
}

#[tokio::test]
async fn concluding_blast_allows_fight_callbacks_and_leaves_one_dragon() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let crystals = begin(&world, fight);
    // A real second vulnerable crystal would lock the same mutex and hang the
    // old implementation. Observe the same callback with try_lock instead.
    for c in &crystals {
        c.set_invulnerable(true);
    }
    let witness = Arc::new(BlastObserver {
        entity: Entity::new(
            world.clone(),
            Vector3::new(0.5, 66.0, 5.5),
            &EntityType::ARMOR_STAND,
        ),
        hit: AtomicBool::new(false),
        locked: AtomicBool::new(false),
    });
    assert!(world.spawn_entity(witness.clone()));
    {
        let mut state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.set_respawn_stage(&world, DragonRespawnStage::SummoningDragon);
        state.respawn_time = 100;
    };
    DragonFight::tick(fight, &world);
    assert!(witness.hit.load(Relaxed));
    assert!(!witness.locked.load(Relaxed));
    assert!(crystals.iter().all(|c| c.get_entity().is_removed()));
    let id = {
        let state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!state.dragon_killed && !state.is_respawning());
        assert!(state.respawn_crystals.is_empty());
        state.dragon_uuid().ok_or("missing dragon")?
    };
    let dragon = world
        .get_entity_by_uuid(id)
        .ok_or("dragon not registered")?;
    assert_eq!(dragon.get_entity().entity_type, &EntityType::ENDER_DRAGON);
    assert_eq!(
        world
            .entities
            .load()
            .iter()
            .filter(|e| e.get_entity().entity_type == &EntityType::ENDER_DRAGON)
            .count(),
        1
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_crystal_spawn_preserves_the_held_item() -> TestResult {
    use crate::item::{ItemBehaviour, items::end_crystal::EndCrystalItem};
    use sculith_data::{BlockDirection, item::Item, item_stack::ItemStack};
    use sculith_world::world::BlockFlags;
    let directory = tempfile::tempdir()?;
    let (server, world, [player, java], client) =
        crate::net::bedrock::mixed_content_session(&directory, "none").await;
    assert!(!world.allows_entity(&EntityType::END_CRYSTAL));
    let base = BlockPos::new(6, 96, 6);
    world.set_block_state(
        &base,
        Block::OBSIDIAN.default_state.id,
        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
    );
    assert_eq!(world.get_block(&base), &Block::OBSIDIAN);
    let mut stack = ItemStack::new(2, &Item::END_CRYSTAL);
    let action = EndCrystalItem.use_on_block(
        &mut stack,
        &player,
        base,
        BlockDirection::Up,
        Vector3::new(0.5, 1.0, 0.5),
        &Block::OBSIDIAN,
        &server,
    );
    assert!(!action.consumes_action());
    assert_eq!(stack.item_count, 2);
    world.players.store(Arc::default());
    java.client.java().ok_or("missing Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn unloaded_ritual_crystals_pause_until_the_entity_chunk_returns() -> TestResult {
    let directory = tempfile::tempdir()?;
    let world = arena(&directory);
    let fight = world.dragon_fight.as_ref().ok_or("End fight")?;
    let chunks = [
        Vector2::new(-1, -1),
        Vector2::new(0, -1),
        Vector2::new(-1, 0),
        Vector2::new(0, 0),
    ];
    for pos in chunks {
        world.level.get_entity_chunk(pos).await?;
    }
    world.level.mark_chunks_as_newly_watched(&chunks);
    world.queue_entity_chunk_changes(chunks);
    world.apply_entity_chunk_changes();
    let crystals = begin(&world, fight);
    DragonFight::tick(fight, &world);
    let pos = Vector2::new(0, -1);
    let north = crystals[0].get_entity().entity_uuid;
    world.queue_entity_chunk_changes(world.level.mark_chunks_as_not_watched([pos]));
    world.apply_entity_chunk_changes();
    assert!(world.get_entity_by_uuid(north).is_none());
    let (stage, ids, elapsed) = {
        let mut state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.skip_arena_loaded_check = false;
        (
            state.respawn_stage.ok_or("ritual")?,
            state.respawn_crystals.clone(),
            state.respawn_time,
        )
    };
    let check_paused = || {
        let mut state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(state.tick_respawn_stage(&world, stage).is_none());
        assert_eq!(state.respawn_stage, Some(stage));
        assert_eq!(state.respawn_time, elapsed);
        assert_eq!(state.respawn_crystals, ids);
    };
    check_paused();
    world.level.get_entity_chunk(pos).await?;
    world.level.mark_chunks_as_newly_watched(&[pos]);
    world.queue_entity_chunk_changes([pos]);
    check_paused();
    world.apply_entity_chunk_changes();
    load_ritual_columns(&world, fight).await?;
    let loaded = world
        .get_entity_by_uuid(north)
        .ok_or("missing north crystal")?;
    let crystal = loaded
        .cast_any()
        .downcast_ref::<EndCrystalEntity>()
        .ok_or("wrong type")?;
    assert_eq!(crystal.beam_target(), Some(BlockPos::new(0, 128, 0)));
    let respawning = {
        let mut state = fight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _effect = state.tick_respawn_stage(&world, stage);
        assert_eq!(state.respawn_time, elapsed + 1);
        assert_eq!(state.respawn_crystals, ids);
        crystals[1].get_entity().remove();
        assert!(state.tick_respawn_stage(&world, stage).is_none());
        state.is_respawning()
    };
    assert!(!respawning);
    assert_eq!(crystal.beam_target(), None);
    world.level.shutdown().await;
    Ok(())
}

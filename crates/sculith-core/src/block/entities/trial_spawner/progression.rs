use super::*;
use crate::{
    block::{BlockHitResult, entities::vault::VaultBlockEntity},
    entity::{item::ItemEntity, player::Player},
    net::bedrock::mixed_content_session,
    plugin::{
        EventHandler,
        api::events::{EventPriority, entity::entity_spawn::EntitySpawnEvent},
    },
    server::Server,
};
use futures::future::BoxFuture;
use sculith_data::{
    Block, BlockDirection, BlockStateId,
    block_properties::{VaultLikeProperties, VaultState},
};
use sculith_world::world::BlockFlags;
use std::sync::atomic::{AtomicUsize, Ordering};

mod preview;

type Check = Result<(), Box<dyn std::error::Error>>;
const TRIAL: BlockPos = BlockPos::new(7, 100, 7);
const VAULT: BlockPos = BlockPos::new(11, 100, 10);
const NORMAL_KEY: &str = "minecraft:spawners/trial_chamber/key";
const OMINOUS_KEY: &str = "minecraft:spawners/ominous/trial_chamber/key";

async fn chamber(run: impl FnOnce(&Arc<Server>, &Arc<World>, &[Arc<Player>; 2]) -> Check) -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, players, client) = mixed_content_session(&root, "all").await;
    let result = run(&server, &world, &players);
    world.players.store(Arc::default());
    players[1].client.java().ok_or("no Java client")?.close();
    client.close().await;
    world.level.shutdown().await;
    result
}

fn place(world: &Arc<World>, position: &BlockPos, state: BlockStateId) {
    world.set_block_state(
        position,
        state,
        BlockFlags::FORCE_STATE
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE,
    );
}

fn tick(world: &Arc<World>, actor: &dyn BlockEntity, time: i64) {
    world
        .level_time
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .world_age = time;
    actor.tick(world);
}

fn vault_state(world: &World) -> VaultState {
    VaultLikeProperties::from_state_id(world.get_block_state_id(&VAULT)).vault_state
}

fn trial_state(world: &World) -> TrialSpawnerState {
    TrialSpawnerLikeProperties::from_state_id(world.get_block_state_id(&TRIAL)).trial_spawner_state
}

fn place_vault(world: &Arc<World>, ominous: bool) -> Arc<VaultBlockEntity> {
    let mut props = VaultLikeProperties::default(&Block::VAULT);
    props.ominous = ominous;
    props.vault_state = VaultState::Inactive;
    place(world, &VAULT, props.to_state_id(&Block::VAULT));
    let vault = Arc::new(VaultBlockEntity::new(VAULT));
    world.add_block_entity(vault.clone());
    vault
}

fn insert(server: &Server, world: &Arc<World>, player: &Arc<Player>, stack: &mut ItemStack) {
    world.block_registry.use_with_item(
        &Block::VAULT,
        player,
        &VAULT,
        &BlockHitResult {
            face: &BlockDirection::Up,
            cursor_pos: &Vector3::new(0.5, 1.0, 0.5),
        },
        stack,
        &EquipmentSlot::MAIN_HAND,
        server,
        world,
    );
}

fn drops(world: &World) -> Vec<ItemStack> {
    world
        .entities
        .load()
        .iter()
        .filter_map(|entity| {
            let item = entity.cast_any().downcast_ref::<ItemEntity>()?;
            Some(
                item.get_item_stack()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )
        })
        .collect()
}

#[test]
fn trial_chamber_uses_distinct_normal_and_ominous_reward_pools() {
    let full = TrialSpawnerFullConfig::from_key(&TrialSpawnerKey::MeleeZombie);
    for (config, key, food, weights) in [
        (
            &full.normal,
            NORMAL_KEY,
            "minecraft:spawners/trial_chamber/consumables",
            (1, 1),
        ),
        (
            &full.ominous,
            OMINOUS_KEY,
            "minecraft:spawners/ominous/trial_chamber/consumables",
            (3, 7),
        ),
    ] {
        let weight = |id: &str| {
            config
                .loot_tables_to_eject
                .iter()
                .find(|entry| entry.data == id)
                .map(|entry| entry.weight)
        };
        assert_eq!(weight(key), Some(weights.0));
        assert_eq!(weight(food), Some(weights.1));
    }
    let mut nbt = NbtCompound::new();
    nbt.put("loot_tables_to_eject", NbtTag::List(Vec::new()));
    assert!(
        TrialSpawnerConfig::from_nbt(&nbt)
            .pick_loot_table()
            .is_none()
    );
}

#[test]
fn trial_chamber_vault_remembers_last_128_players_only_on_server() -> Check {
    let vault = VaultBlockEntity::new(VAULT);
    for n in 1..=129 {
        vault.mark_rewarded(Uuid::from_u128(n));
    }
    vault.mark_rewarded(Uuid::from_u128(129));
    let mut nbt = NbtCompound::new();
    vault.write_nbt(&mut nbt);
    let history = nbt
        .get_compound("server_data")
        .and_then(|data| data.get_list("rewarded_players"))
        .ok_or("no vault history")?;
    assert_eq!(history.len(), 128);
    let restored = VaultBlockEntity::from_nbt(&nbt, VAULT);
    assert!(!restored.has_rewarded(&Uuid::from_u128(1)));
    assert!(restored.has_rewarded(&Uuid::from_u128(2)));
    assert!(restored.has_rewarded(&Uuid::from_u128(129)));
    let public = restored.chunk_data_nbt().ok_or("no vault client data")?;
    assert!(public.get("server_data").is_none());
    Ok(())
}

struct CancelFirst(AtomicUsize);
impl EventHandler<EntitySpawnEvent> for CancelFirst {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                event.cancelled = true;
            }
        })
    }
}

fn deny_first(server: &Arc<Server>) -> Arc<CancelFirst> {
    let hook = Arc::new(CancelFirst(AtomicUsize::new(0)));
    server.plugin_manager.register::<EntitySpawnEvent, _>(
        hook.clone(),
        EventPriority::Normal,
        true,
    );
    hook
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_vetoed_mob_does_not_count_as_killed() -> Check {
    chamber(|server, world, _| {
        place(world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
        let spawner = Arc::new(TrialSpawnerBlockEntity::from_key(
            TRIAL,
            &TrialSpawnerKey::MeleeZombie,
        ));
        world.add_block_entity(spawner.clone());
        let hook = deny_first(server);
        let mut logic = spawner
            .trial_spawner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(logic.spawn_mob(world, TRIAL).is_none());
        assert_eq!(hook.0.load(Ordering::Relaxed), 1);
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_group_keeps_selected_table_and_retries_denied_drop() -> Check {
    chamber(|server, world, players| {
        let mut props = TrialSpawnerLikeProperties::default(&Block::TRIAL_SPAWNER);
        props.trial_spawner_state = TrialSpawnerState::EjectingReward;
        place(world, &TRIAL, props.to_state_id(&Block::TRIAL_SPAWNER));
        let spawner = Arc::new(TrialSpawnerBlockEntity::new(TRIAL));
        {
            let mut logic = spawner
                .trial_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            logic
                .data
                .registered_players
                .extend(players.iter().map(|p| p.gameprofile.id));
            logic.data.ejecting_loot_table = Some(NORMAL_KEY.into());
            logic.config.normal.loot_tables_to_eject = vec![WeightedLootTable {
                data: OMINOUS_KEY.into(),
                weight: 1,
            }];
            logic.data.cooldown_ends_at = 36_000;
        };
        world.add_block_entity(spawner.clone());
        deny_first(server);
        tick(world, spawner.as_ref(), 60);
        assert!(drops(world).is_empty());
        let mut saved = NbtCompound::new();
        spawner.write_nbt(&mut saved);
        assert_eq!(
            saved
                .get_list("registered_players")
                .map(<[sculith_nbt::tag::NbtTag]>::len),
            Some(2)
        );
        let restored = Arc::new(TrialSpawnerBlockEntity::from_nbt(&saved, TRIAL));
        world.add_block_entity(restored.clone());
        tick(world, restored.as_ref(), 90);
        assert_eq!(drops(world).len(), 1);
        tick(world, restored.as_ref(), 119);
        assert_eq!(drops(world).len(), 1);
        tick(world, restored.as_ref(), 120);
        let items = drops(world);
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|stack| stack.item.id == Item::TRIAL_KEY.id)
        );
        tick(world, restored.as_ref(), 150);
        assert_eq!(trial_state(world), TrialSpawnerState::Cooldown);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_empty_or_missing_loot_does_not_spend_a_key() -> Check {
    chamber(|server, world, players| {
        let vault = place_vault(world, false);
        let mut config = NbtCompound::new();
        config.put_string("loot_table", "sculith:missing_vault_reward".into());
        *vault
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config);
        tick(world, vault.as_ref(), 20);
        assert_eq!(vault_state(world), VaultState::Active);
        let mut key = ItemStack::new(1, &Item::TRIAL_KEY);
        insert(server, world, &players[0], &mut key);
        assert_eq!(key.item_count, 1);
        assert!(!vault.has_rewarded(&players[0].gameprofile.id));
        assert!(drops(world).is_empty());
        Ok(())
    })
    .await
}

fn clear_trial(
    world: &Arc<World>,
    player: &Arc<Player>,
    ominous: bool,
) -> Result<ItemStack, Box<dyn std::error::Error>> {
    world.players.store(Arc::new(vec![player.clone()]));
    if ominous {
        player.add_effect(Effect {
            effect_type: &StatusEffect::BAD_OMEN,
            duration: 600,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: true,
        });
    }
    place(world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
    let mut config = TrialSpawnerFullConfig::from_key(&TrialSpawnerKey::MeleeZombie);
    for (settings, table) in [
        (&mut config.normal, NORMAL_KEY),
        (&mut config.ominous, OMINOUS_KEY),
    ] {
        settings.total_mobs = 1.0;
        settings.loot_tables_to_eject = vec![WeightedLootTable {
            data: table.into(),
            weight: 1,
        }];
    }
    let spawner = Arc::new(TrialSpawnerBlockEntity::with_config(TRIAL, config));
    world.add_block_entity(spawner.clone());
    tick(world, spawner.as_ref(), 0);
    tick(world, spawner.as_ref(), 1);
    assert_eq!(trial_state(world), TrialSpawnerState::Active);
    assert_eq!(
        TrialSpawnerLikeProperties::from_state_id(world.get_block_state_id(&TRIAL)).ominous,
        ominous
    );
    if ominous {
        assert!(player.has_effect(&StatusEffect::TRIAL_OMEN));
        assert!(!player.has_effect(&StatusEffect::BAD_OMEN));
    }
    tick(world, spawner.as_ref(), 41);
    let zombie = world
        .entities
        .load()
        .iter()
        .find(|mob| mob.get_entity().entity_type.id == EntityType::ZOMBIE.id)
        .cloned()
        .ok_or("no live trial zombie")?;
    tick(world, spawner.as_ref(), 42);
    assert_eq!(trial_state(world), TrialSpawnerState::Active);
    zombie.kill(zombie.as_ref());
    assert!(
        !zombie
            .get_living_entity()
            .ok_or("no living mob")?
            .is_alive()
    );
    tick(world, spawner.as_ref(), 43);
    assert_eq!(
        trial_state(world),
        TrialSpawnerState::WaitingForRewardEjection
    );
    tick(world, spawner.as_ref(), 82);
    assert_eq!(
        trial_state(world),
        TrialSpawnerState::WaitingForRewardEjection
    );
    tick(world, spawner.as_ref(), 83);
    assert_eq!(trial_state(world), TrialSpawnerState::EjectingReward);
    let before = drops(world).len();
    tick(world, spawner.as_ref(), 103);
    let mut items = drops(world);
    assert_eq!(items.len(), before + 1);
    let key = items.pop().ok_or("missing key")?;
    assert_eq!(
        key.item.id,
        if ominous {
            Item::OMINOUS_TRIAL_KEY.id
        } else {
            Item::TRIAL_KEY.id
        }
    );
    collect_key(world, player, &key)
}
fn collect_key(
    world: &Arc<World>,
    player: &Arc<Player>,
    key: &ItemStack,
) -> Result<ItemStack, Box<dyn std::error::Error>> {
    // Exercise the normal inventory pickup path instead of handing a clone
    // directly to the vault. Only the pickup delay is advanced here.
    use sculith_inventory::Inventory;
    let entity = world
        .entities
        .load()
        .iter()
        .find(|entity| {
            entity.get_item_entity().is_some_and(|drop| {
                drop.get_item_stack()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .item
                    .id
                    == key.item.id
            })
        })
        .cloned()
        .ok_or("missing key entity")?;
    let origin = player.get_entity().pos.load();
    let item = entity.get_item_entity().ok_or("not an item")?;
    let drop_pos = entity.get_entity().pos.load();
    assert!(drop_pos.y > f64::from(TRIAL.0.y + 1));
    assert_eq!(item.get_pickup_delay(), 10);
    item.set_pickup_delay(0);
    player.get_entity().set_pos(drop_pos);
    entity.on_player_collision(player);
    player.get_entity().set_pos(origin);
    assert!(entity.get_entity().is_removed());
    let slot = (0..player.inventory.size())
        .find(|&slot| player.inventory.get_stack(slot).item.id == key.item.id)
        .ok_or("key did not reach the player's inventory")?;
    let collected = player.inventory.remove_stack(slot);
    assert!(collected.are_equal(key));
    Ok(collected)
}

async fn play(ominous: bool) -> Check {
    chamber(|server, world, players| {
        let first = &players[usize::from(ominous)];
        let other = &players[usize::from(!ominous)];
        let mut key = clear_trial(world, first, ominous)?;
        world
            .players
            .store(Arc::new(vec![first.clone(), other.clone()]));
        let vault = place_vault(world, ominous);
        tick(world, vault.as_ref(), 120);
        assert_eq!(vault_state(world), VaultState::Active);
        let mut wrong = ItemStack::new(
            1,
            if ominous {
                &Item::TRIAL_KEY
            } else {
                &Item::OMINOUS_TRIAL_KEY
            },
        );
        insert(server, world, first, &mut wrong);
        assert_eq!(wrong.item_count, 1);
        let mut second_key = key.clone();
        let before = drops(world).len();
        insert(server, world, first, &mut key);
        assert!(key.is_empty());
        assert_eq!(vault_state(world), VaultState::Unlocking);
        assert!(vault.has_rewarded(&first.gameprofile.id));
        insert(server, world, other, &mut second_key);
        assert_eq!(second_key.item_count, 1);
        let mut saved = NbtCompound::new();
        vault.write_nbt(&mut saved);
        let pending = saved
            .get_compound("server_data")
            .and_then(|data| data.get_list("items_to_eject"))
            .ok_or("missing pending loot")?
            .len();
        assert!(pending > 0);
        let vault = Arc::new(VaultBlockEntity::from_nbt(&saved, VAULT));
        world.add_block_entity(vault.clone());
        tick(world, vault.as_ref(), 133);
        assert_eq!(vault_state(world), VaultState::Unlocking);
        tick(world, vault.as_ref(), 134);
        assert_eq!(vault_state(world), VaultState::Ejecting);
        tick(world, vault.as_ref(), 153);
        assert_eq!(drops(world).len(), before);
        deny_first(server);
        tick(world, vault.as_ref(), 154);
        assert_eq!(drops(world).len(), before);
        for step in 1..=pending {
            tick(world, vault.as_ref(), 154 + 20 * i64::try_from(step)?);
            assert_eq!(drops(world).len(), before + step);
        }
        tick(world, vault.as_ref(), 174 + 20 * i64::try_from(pending)?);
        assert_eq!(vault_state(world), VaultState::Active);
        let mut saved = NbtCompound::new();
        vault.write_nbt(&mut saved);
        let vault = Arc::new(VaultBlockEntity::from_nbt(&saved, VAULT));
        world.add_block_entity(vault.clone());
        insert(server, world, first, &mut second_key);
        assert_eq!(second_key.item_count, 1);
        insert(server, world, other, &mut second_key);
        assert!(second_key.is_empty());
        assert!(vault.has_rewarded(&other.gameprofile.id));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_normal_bedrock_then_java() -> Check {
    play(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_ominous_java_then_bedrock() -> Check {
    play(true).await
}

struct ReadSpawnerOnSpawn(AtomicUsize);

impl EventHandler<EntitySpawnEvent> for ReadSpawnerOnSpawn {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntitySpawnEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(owner) = event.world.get_block_entity(&TRIAL) else {
                return;
            };
            let Some(spawner) = owner.as_any().downcast_ref::<TrialSpawnerBlockEntity>() else {
                return;
            };
            // Keep an old, lock-holding implementation from hanging the suite.
            if spawner.trial_spawner.try_lock().is_err() {
                return;
            }
            if let Some(nbt) = event.world.get_block_entity_nbt(&TRIAL)
                && nbt.get_compound("normal_config").is_some()
                && nbt
                    .get_list("registered_players")
                    .is_some_and(|players| !players.is_empty())
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            event.cancelled = true;
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_spawn_hook_can_read_live_spawner_nbt() -> Check {
    chamber(|server, world, players| {
        let mut props = TrialSpawnerLikeProperties::default(&Block::TRIAL_SPAWNER);
        props.trial_spawner_state = TrialSpawnerState::Active;
        place(world, &TRIAL, props.to_state_id(&Block::TRIAL_SPAWNER));
        let actor = Arc::new(TrialSpawnerBlockEntity::from_key(
            TRIAL,
            &TrialSpawnerKey::MeleeZombie,
        ));
        actor
            .trial_spawner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .data
            .registered_players
            .insert(players[0].gameprofile.id);
        world.add_block_entity(actor.clone());
        let read = Arc::new(ReadSpawnerOnSpawn(AtomicUsize::new(0)));
        server.plugin_manager.register::<EntitySpawnEvent, _>(
            read.clone(),
            EventPriority::Normal,
            true,
        );
        // The second player joins this active wave. Their first detection
        // defers spawning by 40 ticks, subsequent detection must not extend it.
        tick(world, actor.as_ref(), 42);
        assert_eq!(read.0.load(Ordering::Relaxed), 0);
        let deadline = 42 + TrialSpawner::DETECT_PLAYER_SPAWN_BUFFER;
        let active = actor
            .trial_spawner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            active
                .data
                .registered_players
                .contains(&players[1].gameprofile.id)
        );
        assert_eq!(active.data.next_mob_spawns_at, deadline);
        std::mem::drop(active);
        tick(world, actor.as_ref(), deadline - 1);
        assert_eq!(read.0.load(Ordering::Relaxed), 0);
        tick(world, actor.as_ref(), deadline);
        assert_eq!(read.0.load(Ordering::Relaxed), 1);
        let mut after = NbtCompound::new();
        actor.write_nbt(&mut after);
        assert_eq!(after.get_int("total_mobs_spawned"), Some(0));
        assert!(world.entities.load().is_empty());
        Ok(())
    })
    .await
}

#[test]
fn trial_chamber_named_rooms_preserve_baby_and_slime_variants() -> Check {
    for key in [
        TrialSpawnerKey::SmallMeleeBabyZombie,
        TrialSpawnerKey::SmallMeleeSlime,
    ] {
        let mut data = NbtCompound::new();
        data.put_string("normal_config", format!("minecraft:{}/normal", key.name()));
        data.put_string(
            "ominous_config",
            format!("minecraft:{}/ominous", key.name()),
        );
        let named = TrialSpawnerFullConfig::from_nbt(&data);
        let from_key = TrialSpawnerFullConfig::from_key(&key);
        let mut disk = NbtCompound::new();
        named.write_nbt(&mut disk);
        let reloaded = TrialSpawnerFullConfig::from_nbt(&disk);
        for config in [&named, &from_key, &reloaded] {
            for room in [&config.normal, &config.ominous] {
                let mut variants = Vec::new();
                for spawn in &room.spawn_potentials {
                    let raw = spawn
                        .data
                        .raw_entity_nbt
                        .as_ref()
                        .ok_or("lost spawn template")?;
                    if key == TrialSpawnerKey::SmallMeleeBabyZombie {
                        assert_eq!(raw.get_bool("IsBaby"), Some(true));
                    } else {
                        variants.push((
                            raw.get_int("Size").ok_or("missing slime size")?,
                            spawn.weight,
                        ));
                    }
                }
                if key == TrialSpawnerKey::SmallMeleeSlime {
                    assert_eq!(variants, [(1, 3), (2, 1)]);
                }
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_does_not_start_behind_a_wall() -> Check {
    chamber(|_, world, players| {
        place(world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
        let spawner = Arc::new(TrialSpawnerBlockEntity::from_key(
            TRIAL,
            &TrialSpawnerKey::MeleeZombie,
        ));
        world.add_block_entity(spawner.clone());
        for x in 5..=14 {
            for y in 98..=104 {
                place(
                    world,
                    &BlockPos::new(x, y, 9),
                    Block::STONE.default_state.id,
                );
            }
        }
        players[0].add_effect(Effect {
            effect_type: &StatusEffect::BAD_OMEN,
            duration: 600,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: true,
        });
        for t in 0..=21 {
            tick(world, spawner.as_ref(), t);
        }
        assert_eq!(trial_state(world), TrialSpawnerState::WaitingForPlayers);
        assert!(players[0].has_effect(&StatusEffect::BAD_OMEN));
        for x in 5..=14 {
            for y in 98..=104 {
                place(world, &BlockPos::new(x, y, 9), Block::AIR.default_state.id);
            }
        }
        for t in 22..=42 {
            tick(world, spawner.as_ref(), t);
        }
        assert_eq!(trial_state(world), TrialSpawnerState::Active);
        assert!(players[0].has_effect(&StatusEffect::TRIAL_OMEN));
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_ominous_mob_keeps_template_and_bound_equipment() -> Check {
    chamber(|_, world, _| {
        place(world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
        let mut config = TrialSpawnerFullConfig::from_key(&TrialSpawnerKey::SmallMeleeBabyZombie);
        let mut equipment = NbtCompound::new();
        equipment.put_string("loot_table", NORMAL_KEY.into());
        equipment.put_float("slot_drop_chances", 0.0);
        config.ominous.spawn_potentials[0].data.equipment = Some(equipment);
        let actor = Arc::new(TrialSpawnerBlockEntity::with_config(TRIAL, config));
        world.add_block_entity(actor.clone());
        let uuid = {
            let mut logic = actor
                .trial_spawner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            logic.is_ominous = true;
            logic.spawn_mob(world, TRIAL).ok_or("no ominous mob")?
        };
        let entity = world
            .get_entity_by_uuid(uuid)
            .ok_or("missing spawned mob")?;
        let mut saved = NbtCompound::new();
        entity.write_nbt(&mut saved);
        assert_eq!(saved.get_bool("IsBaby"), Some(true));
        assert_eq!(saved.get_bool("PersistenceRequired"), Some(true));
        let mob = entity.get_mob().ok_or("missing mob data")?.get_mob_entity();
        assert_eq!(
            mob.drop_chance(&EquipmentSlot::MAIN_HAND).to_bits(),
            0.0f32.to_bits()
        );
        assert!(
            mob.living_entity
                .snapshot_equipped_stacks()
                .iter()
                .any(|(slot, item)| *slot == EquipmentSlot::MAIN_HAND
                    && item.item.id == Item::TRIAL_KEY.id)
        );
        Ok(())
    })
    .await
}

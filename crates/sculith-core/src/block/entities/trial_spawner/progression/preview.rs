use super::*;
use crate::plugin::api::events::entity::entity_potion_effect::EntityPotionEffectEvent;

fn saved(world: &World, pos: BlockPos) -> Result<NbtCompound, Box<dyn std::error::Error>> {
    world
        .level
        .read_chunk_sync(&pos.chunk_position(), |chunk| {
            chunk
                .pending_block_entities
                .try_lock()
                .ok()?
                .get(&pos)
                .cloned()
        })
        .flatten()
        .ok_or_else(|| "missing chunk save data".into())
}

fn room(world: &Arc<World>) -> Arc<TrialSpawnerBlockEntity> {
    place(world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
    let spawner = Arc::new(TrialSpawnerBlockEntity::from_key(
        TRIAL,
        &TrialSpawnerKey::MeleeZombie,
    ));
    world.add_block_entity(spawner.clone());
    tick(world, spawner.as_ref(), 0);
    spawner
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_previews_the_saved_mob_before_a_player_joins() -> Check {
    chamber(|_, world, _| {
        let spawner = room(world);
        assert_eq!(trial_state(world), TrialSpawnerState::WaitingForPlayers);
        let state = world.get_block_state_id(&TRIAL);
        let bedrock = spawner
            .bedrock_block_actor_data(state)
            .ok_or("Bedrock trial actor")?;
        assert_eq!(bedrock.get_string("id"), Some("TrialSpawner"));
        let data = bedrock.get_compound("spawn_data").ok_or("no preview")?;
        assert_eq!(data.get_string("TypeId"), Some("minecraft:zombie"));
        assert_eq!(data.get_int("Weight"), Some(1));
        assert!(bedrock.get("registered_players").is_none());
        let java = spawner.chunk_data_nbt().ok_or("Java trial actor")?;
        assert_eq!(
            java.get_compound("spawn_data")
                .and_then(|tag| tag.get_compound("entity"))
                .and_then(|tag| tag.get_string("id")),
            Some("minecraft:zombie")
        );
        assert!(java.get("normal_config").is_none());
        let disk = saved(world, TRIAL)?;
        assert!(disk.get("normal_config").is_some());
        assert_eq!(
            disk.get_compound("spawn_data"),
            java.get_compound("spawn_data")
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_late_join_buffers_only_one_wave_and_preserves_group_on_disk() -> Check {
    chamber(|_, world, players| {
        let spawner = room(world);
        world.players.store(Arc::new(vec![players[0].clone()]));
        tick(world, spawner.as_ref(), 1);
        assert_eq!(trial_state(world), TrialSpawnerState::Active);
        world.players.store(Arc::new(players.to_vec()));
        tick(world, spawner.as_ref(), 30);
        tick(world, spawner.as_ref(), 31);
        let disk = saved(world, TRIAL)?;
        let restored = TrialSpawnerBlockEntity::from_nbt(&disk, TRIAL);
        let data = restored
            .trial_spawner
            .try_lock()
            .map_err(|_| "spawner busy")?;
        assert_eq!(data.data.registered_players.len(), 2);
        assert_eq!(data.data.next_mob_spawns_at, 70);
        assert!(data.data.current_mobs.is_empty());
        drop(data);
        world.add_block_entity(Arc::new(restored));
        let restored = world.get_block_entity(&TRIAL).ok_or("missing actor")?;
        tick(world, restored.as_ref(), 41);
        assert!(
            world
                .entities
                .load()
                .iter()
                .all(|mob| mob.get_entity().entity_type != &EntityType::ZOMBIE)
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_vault_previews_and_runtime_ids_are_distinct_from_claims() -> Check {
    chamber(|server, world, players| {
        let vault = place_vault(world, false);
        let mut config = NbtCompound::new();
        config.put_string("loot_table", NORMAL_KEY.to_owned());
        config.put_string("override_loot_table_to_display", NORMAL_KEY.to_owned());
        *vault.config.try_lock().map_err(|_| "config busy")? = Some(config);
        tick(world, vault.as_ref(), 0);
        let actor = || vault.bedrock_block_actor_data(world.get_block_state_id(&VAULT));
        let data = actor().ok_or("missing vault")?;
        let ids = data
            .get_list("connected_players")
            .ok_or("no active players")?;
        assert_eq!(ids.len(), 2);
        for player in players {
            assert!(ids.contains(&NbtTag::Long(i64::from(player.entity_id()))));
        }
        assert_eq!(
            data.get_compound("display_item")
                .and_then(|item| item.get_string("Name")),
            Some("minecraft:trial_key")
        );
        assert_eq!(data.get_float("connected_particle_range"), Some(4.5));
        let mut key = ItemStack::new(1, &Item::TRIAL_KEY);
        insert(server, world, &players[0], &mut key);
        assert!(key.is_empty());
        let data = actor().ok_or("missing open vault")?;
        assert_eq!(
            data.get_list("connected_players")
                .ok_or("no remaining player")?,
            &[NbtTag::Long(i64::from(players[1].entity_id()))]
        );
        assert!(data.get("server_data").is_none());
        let java = vault.chunk_data_nbt().ok_or("missing Java vault")?;
        assert!(java.get("server_data").is_none());
        let disk = saved(world, VAULT)?;
        let queued = disk
            .get_compound("server_data")
            .and_then(|data| data.get_list("items_to_eject"))
            .ok_or("lost rewards")?;
        assert_eq!(queued.len(), 1);
        assert_eq!(
            disk.get_compound("shared_data"),
            java.get_compound("shared_data")
        );
        let loaded = Arc::new(VaultBlockEntity::from_nbt(&disk, VAULT));
        assert!(loaded.has_rewarded(&players[0].gameprofile.id));
        world.add_block_entity(loaded.clone());
        tick(world, loaded.as_ref(), 14);
        tick(world, loaded.as_ref(), 34);
        tick(world, loaded.as_ref(), 54);
        let mut key = ItemStack::new(1, &Item::TRIAL_KEY);
        insert(server, world, &players[0], &mut key);
        assert_eq!(key.item_count, 1);
        assert_eq!(
            drops(world)
                .iter()
                .filter(|stack| stack.item.id == Item::TRIAL_KEY.id)
                .count(),
            1
        );
        Ok(())
    })
    .await
}

struct DenyConversion(AtomicUsize);

impl EventHandler<EntityPotionEffectEvent> for DenyConversion {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut EntityPotionEffectEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if event.effect_name == StatusEffect::TRIAL_OMEN.translation_key
                && self.0.fetch_add(1, Ordering::Relaxed) == 0
            {
                event.cancelled = true;
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_a_vetoed_omen_conversion_preserves_bad_omen_and_normal_trial() -> Check {
    chamber(|server, world, players| {
        let spawner = room(world);
        let player = &players[0];
        player.add_effect(Effect {
            effect_type: &StatusEffect::BAD_OMEN,
            duration: 600,
            amplifier: 1,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: true,
        });
        let denial = Arc::new(DenyConversion(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register::<EntityPotionEffectEvent, _>(denial.clone(), EventPriority::Normal, true);
        tick(world, spawner.as_ref(), 1);
        assert_eq!(denial.0.load(Ordering::Relaxed), 1);
        assert!(player.has_effect(&StatusEffect::BAD_OMEN));
        assert!(!player.has_effect(&StatusEffect::TRIAL_OMEN));
        assert!(
            !TrialSpawnerLikeProperties::from_state_id(world.get_block_state_id(&TRIAL)).ominous
        );
        tick(world, spawner.as_ref(), 21);
        assert!(
            TrialSpawnerLikeProperties::from_state_id(world.get_block_state_id(&TRIAL)).ominous
        );
        assert!(!player.has_effect(&StatusEffect::BAD_OMEN));
        assert_eq!(
            player
                .get_effect(&StatusEffect::TRIAL_OMEN)
                .map(|effect| effect.duration),
            Some(36_000)
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_pack_exclusions_filter_both_previews_without_erasing_the_save() -> Check {
    let root = tempfile::tempdir()?;
    crate::content::install_for_test(&root)?;
    let (server, world, [_, java], client) = mixed_content_session(&root, "none").await;
    assert!(!server.content.entity(&EntityType::BREEZE));
    assert!(!server.content.item(&Item::OMINOUS_TRIAL_KEY));
    place(&world, &TRIAL, Block::TRIAL_SPAWNER.default_state.id);
    let spawner = Arc::new(TrialSpawnerBlockEntity::new(TRIAL));
    spawner
        .trial_spawner
        .try_lock()
        .map_err(|_| "busy")?
        .data
        .next_spawn_data = Some(SpawnData::from_entity_type(&EntityType::BREEZE));
    world.add_block_entity(spawner.clone());
    tick(&world, spawner.as_ref(), 0);
    assert!(
        spawner
            .chunk_data_nbt()
            .ok_or("trial")?
            .get("spawn_data")
            .is_none()
    );
    assert!(
        spawner
            .bedrock_block_actor_data(world.get_block_state_id(&TRIAL))
            .ok_or("trial")?
            .get("spawn_data")
            .is_none()
    );
    assert!(saved(&world, TRIAL)?.get_compound("spawn_data").is_some());
    assert_eq!(trial_state(&world), TrialSpawnerState::Inactive);

    let vault = place_vault(&world, true);
    let mut item = NbtCompound::new();
    ItemStack::new(1, &Item::OMINOUS_TRIAL_KEY).write_item_stack(&mut item);
    let mut shared = NbtCompound::new();
    shared.put_compound("display_item", item.clone());
    *vault.shared_data.try_lock().map_err(|_| "busy")? = Some(shared);
    let actor: Arc<dyn BlockEntity> = vault.clone();
    world.update_block_entity(&actor);
    let java_view = vault.chunk_data_nbt().ok_or("vault")?;
    assert!(
        java_view
            .get_compound("shared_data")
            .and_then(|data| data.get_compound("display_item"))
            .is_none()
    );
    let bedrock = vault
        .bedrock_block_actor_data(world.get_block_state_id(&VAULT))
        .ok_or("vault")?;
    assert!(
        bedrock
            .get_compound("display_item")
            .is_none_or(NbtCompound::is_empty)
    );
    assert_eq!(
        saved(&world, VAULT)?
            .get_compound("shared_data")
            .and_then(|data| data.get_compound("display_item")),
        Some(&item)
    );
    world.players.store(Arc::default());
    java.client.java().ok_or("Java")?.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trial_chamber_bedrock_pending_chunk_resolves_only_online_actors() -> Check {
    use sculith_protocol::{
        bedrock::client::CBlockActorData,
        serial::{PacketReadSlice, PacketWrite},
    };

    chamber(|_, world, players| {
        room(world);
        let vault = place_vault(world, false);
        let mut config = NbtCompound::new();
        config.put_string("override_loot_table_to_display", NORMAL_KEY.to_owned());
        *vault.config.try_lock().map_err(|_| "config busy")? = Some(config);
        tick(world, vault.as_ref(), 0);

        // A freshly loaded chunk can be sent before its actors migrate into
        // the live registry. One of the two saved viewers has disconnected.
        let trial_save = saved(world, TRIAL)?;
        let vault_save = saved(world, VAULT)?;
        assert_eq!(
            vault_save
                .get_compound("shared_data")
                .and_then(|data| data.get_list("connected_players"))
                .ok_or("missing stored viewer UUIDs")?
                .len(),
            2
        );
        for (pos, data) in [(TRIAL, &trial_save), (VAULT, &vault_save)] {
            world.remove_block_entity(&pos);
            world.add_block_entity_nbt(pos, data);
        }
        world.players.store(Arc::new(vec![players[1].clone()]));
        let actors = world
            .level
            .read_chunk_sync(&TRIAL.chunk_position(), |chunk| {
                world.bedrock_chunk_block_actors(chunk)
            })
            .ok_or("missing room chunk")?;

        for (id, pos, header) in [
            ("TrialSpawner", TRIAL, [14, 200, 1, 14]),
            ("Vault", VAULT, [22, 200, 1, 20]),
        ] {
            let mut found = actors.iter().filter(|tag| tag.get_string("id") == Some(id));
            let tag = found.next().ok_or("missing pending actor")?;
            assert!(found.next().is_none());
            assert_eq!(tag.get_int("x"), Some(pos.0.x));
            assert_eq!(tag.get_int("y"), Some(pos.0.y));
            assert_eq!(tag.get_int("z"), Some(pos.0.z));
            let mut bytes = Vec::new();
            CBlockActorData::new(pos, tag.clone()).write(&mut bytes)?;
            assert_eq!(bytes.get(..4), Some(header.as_slice()));
            let mut body = bytes.as_slice();
            let packet = CBlockActorData::read_slice(&mut body)?;
            assert!(body.is_empty());
            assert_eq!(packet.block_position, pos);
            let data = packet.actor_data_tags;
            assert_eq!(data.get_string("id"), Some(id));
            assert!(data.get("server_data").is_none());
            assert!(data.get("shared_data").is_none());
            assert!(data.get("normal_config").is_none());
            if pos == TRIAL {
                assert_eq!(
                    data.get_compound("spawn_data")
                        .and_then(|mob| mob.get_string("TypeId")),
                    Some("minecraft:zombie")
                );
            } else {
                assert_eq!(
                    data.get_list("connected_players").ok_or("missing actors")?,
                    &[NbtTag::Long(i64::from(players[1].entity_id()))]
                );
                assert_eq!(
                    data.get_compound("display_item")
                        .and_then(|item| item.get_string("Name")),
                    Some("minecraft:trial_key")
                );
            }
        }
        assert_eq!(saved(world, TRIAL)?, trial_save);
        assert_eq!(saved(world, VAULT)?, vault_save);
        Ok(())
    })
    .await
}

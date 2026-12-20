use super::*;
use crate::{
    data::player_server::ServerPlayerData,
    entity::{EntityBase, NBTStorage},
    net::{PlayerConfig, bedrock::mixed_content_session},
};
use sculith_data::{item::Item, item_stack::ItemStack};
use sculith_inventory::Inventory;
use sculith_util::{GameMode, PermissionLvl, math::vector3::Vector3};

fn pair() -> Link {
    Link {
        java: Uuid::new_v4(),
        bedrock: Uuid::new_v4(),
        keep: Edition::Bedrock,
        shared: Uuid::new_v4(),
    }
}

#[test]
fn reservations_expire_and_reject_unapproved_or_overlapping_sessions() -> io::Result<()> {
    let Link { bedrock, java, .. } = pair();
    let mut sessions = Sessions::default();
    let now = Instant::now();
    assert!(!sessions.offer(bedrock, java, now));
    assert_eq!(sessions.acquire(bedrock, Edition::Bedrock), Ok(None));
    assert_eq!(sessions.acquire(java, Edition::Java), Ok(None));
    assert!(
        sessions
            .accept(bedrock, java, Edition::Bedrock, now)
            .is_none()
    );
    assert!(sessions.offer(bedrock, java, now));
    assert!(sessions.accept(java, bedrock, Edition::Java, now).is_none());
    assert!(
        sessions
            .accept(bedrock, java, Edition::Bedrock, now + OFFER_TTL)
            .is_none()
    );
    sessions.release(java);
    assert_eq!(sessions.acquire(java, Edition::Java), Ok(None));
    assert!(
        sessions
            .accept(bedrock, java, Edition::Bedrock, now)
            .is_none()
    );
    assert!(sessions.offer(java, bedrock, now));
    let attempt = sessions
        .accept(java, bedrock, Edition::Java, now)
        .ok_or_else(|| invalid("missing request"))?;
    assert!(
        sessions
            .finish(attempt, Err(io::Error::other("disk full")))
            .is_err()
    );
    assert!(sessions.offer(java, bedrock, now));
    let link = sessions
        .accept(java, bedrock, Edition::Java, now)
        .ok_or_else(|| invalid("missing retry"))?;
    sessions.release(java);
    assert!(sessions.acquire(java, Edition::Java).is_err());
    sessions.finish(link, Ok(()))?;
    assert!(sessions.acquire(java, Edition::Java).is_err());
    sessions.release(bedrock);
    assert!(sessions.acquire(bedrock, Edition::Java).is_err());
    assert!(sessions.acquire(link.shared, Edition::Bedrock).is_err());
    assert_eq!(sessions.acquire(java, Edition::Java), Ok(Some(link)));
    assert!(sessions.acquire(bedrock, Edition::Bedrock).is_err());
    sessions.release(java);
    assert_eq!(sessions.acquire(bedrock, Edition::Bedrock), Ok(Some(link)));
    Ok(())
}

#[tokio::test]
async fn only_a_detached_writer_can_delay_a_reconnect() {
    let id = Uuid::new_v4();
    let sessions = Mutex::new(Sessions::default());
    let reserve = || Sessions::reserve(&sessions, id, Edition::Java);
    assert_eq!(reserve().await, Ok(None));
    let mut duplicate = std::pin::pin!(reserve());
    assert!(matches!(
        futures::poll!(duplicate.as_mut()),
        std::task::Poll::Ready(Err(()))
    ));
    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .begin_save(id);
    let mut first = std::pin::pin!(reserve());
    let mut second = std::pin::pin!(reserve());
    assert!(futures::poll!(first.as_mut()).is_pending());
    assert!(futures::poll!(second.as_mut()).is_pending());
    assert_eq!(
        Sessions::reserve(&sessions, Uuid::new_v4(), Edition::Bedrock).await,
        Ok(None)
    );
    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .release(id);
    assert_eq!(first.await, Ok(None));
    assert!(second.await.is_err());
}

#[tokio::test(start_paused = true)]
async fn slow_saves_keep_the_reservation_after_a_reconnect_times_out() {
    let id = Uuid::new_v4();
    let mut state = Sessions::default();
    assert_eq!(state.acquire(id, Edition::Bedrock), Ok(None));
    state.begin_save(id);
    let sessions = Mutex::new(state);
    let mut attempt = std::pin::pin!(Sessions::reserve(&sessions, id, Edition::Bedrock));
    assert!(futures::poll!(attempt.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(attempt.await.is_err());
    let mut state = sessions.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(state.acquire(id, Edition::Bedrock).is_err());
    state.release(id);
    assert_eq!(state.acquire(id, Edition::Bedrock), Ok(None));
}

#[tokio::test]
async fn linked_reconnect_waits_for_both_departures() -> io::Result<()> {
    let link = pair();
    let mut state = Sessions::default();
    assert_eq!(state.acquire(link.java, Edition::Java), Ok(None));
    assert_eq!(state.acquire(link.bedrock, Edition::Bedrock), Ok(None));
    state.insert(link)?;
    state.begin_save(link.java);
    let sessions = Mutex::new(state);
    let reserve = || Sessions::reserve(&sessions, link.java, Edition::Java);
    // This pair still has one live player.
    assert!(reserve().await.is_err());
    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .begin_save(link.bedrock);
    assert!(
        Sessions::reserve(&sessions, link.java, Edition::Bedrock)
            .await
            .is_err()
    );
    let mut waiting = std::pin::pin!(reserve());
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .release(link.java);
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .release(link.bedrock);
    assert_eq!(waiting.await, Ok(Some(link)));
    Ok(())
}

#[test]
fn links_require_direct_authentication_and_unique_profiles() -> io::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("players/links");
    let mut config = AdvancedConfiguration::default();
    config.networking.java.online_mode = true;
    config.networking.java.authentication.enabled = true;
    config.networking.java.encryption = true;
    config.networking.bedrock.online_mode = true;
    config.networking.bedrock.authentication.enabled = true;
    config.networking.proxy.enabled = false;
    assert_eq!(Server::check_player_links(root.path(), &config)?, 0);
    assert!(!dir.exists());
    let link = pair();
    link.write_pending(&dir)?;
    assert_eq!(Server::check_player_links(root.path(), &config)?, 1);
    config.networking.bedrock.authentication.enabled = false;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    config.networking.bedrock.authentication.enabled = true;
    config.networking.java.online_mode = false;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    config.networking.java.online_mode = true;
    config.networking.proxy.enabled = true;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    config.networking.proxy.enabled = false;
    let duplicate = Link {
        java: link.java,
        ..pair()
    };
    duplicate.write_pending(&dir)?;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    let path = dir.join(format!("{}.pending", duplicate.shared));
    fs::write(&path, b"{}")?;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    fs::write(&path, [b' '; 513])?;
    assert!(Server::check_player_links(root.path(), &config).is_err());
    Ok(())
}

#[test]
fn incomplete_activation_keeps_the_last_shared_save() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let store = PlayerDataStorage::new(root.path().join("players/data"), true);
    let dir = root.path().join("players/links");
    let link = Link {
        keep: Edition::Java,
        ..pair()
    };
    link.write_pending(&dir)?;
    assert!(link.load(&store).is_err());
    let mut original = NbtCompound::new();
    original.put_uuid("UUID", link.bedrock);
    store.save_player_data(&link.java, original.clone())?;
    assert!(link.load(&store).is_err());
    assert!(!store.load_player_data(&link.shared)?.0);
    original.put_uuid("UUID", link.java);
    original.put_int("XpLevel", 5);
    store.save_player_data(&link.java, original)?;
    assert_eq!(link.load(&store)?.get_int("XpLevel"), Some(5));
    let mut progress = NbtCompound::new();
    progress.put_uuid("UUID", link.shared);
    progress.put_int("XpLevel", 9);
    store.save_player_data(&link.shared, progress)?;
    fs::rename(
        dir.join(format!("{}.json", link.shared)),
        dir.join(format!("{}.pending", link.shared)),
    )?;
    assert_eq!(link.load(&store)?.get_int("XpLevel"), Some(9));
    fs::remove_file(store.get_player_data_path(&link.shared))?;
    assert!(link.load(&store).is_err());
    Ok(())
}

#[tokio::test]
async fn editions_share_progress_without_transferring_identity_or_overwriting_sources()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let (server, world, [bedrock, java], client) = mixed_content_session(&root, "none").await;
    let a = bedrock.gameprofile.id;
    let b = java.gameprofile.id;
    assert_ne!(a, b);
    assert!(!server.offer_player_link(&bedrock, &java));
    let storage = server.player_data_storage.checkpoint_storage();
    let player_dir = storage
        .get_data_path()
        .parent()
        .ok_or_else(|| invalid("missing directory"))?;
    let folder = player_dir.parent().ok_or_else(|| invalid("missing root"))?;
    let position = Vector3::new(22.5, 100.0, -11.5);
    bedrock.get_entity().set_pos(position);
    bedrock
        .inventory
        .set_stack(0, ItemStack::new(7, &Item::ARROW));
    bedrock.set_experience(8, 0.25, 100);
    java.inventory.set_stack(0, ItemStack::new(2, &Item::APPLE));
    let mut original = Vec::new();
    for p in [&bedrock, &java] {
        let (id, nbt) = ServerPlayerData::capture(p);
        storage.save_player_data(&id, nbt)?;
        original.push((id, fs::read(storage.get_player_data_path(&id))?));
    }
    let link = Link {
        bedrock: a,
        java: b,
        ..pair()
    };
    link.write_pending(&player_dir.join("links"))?;
    for (n, p, edition) in [(7, &java, Edition::Java), (9, &bedrock, Edition::Bedrock)] {
        let mut sessions = Sessions::open(folder, true, false)?;
        assert_eq!(sessions.acquire(p.gameprofile.id, edition), Ok(Some(link)));
        let (destination, saved) = server
            .load_player_world(&p.client, &link.shared, Some(link))
            .await
            .ok_or_else(|| invalid("shared player was not admitted"))?;
        assert!(Arc::ptr_eq(&world, &destination));
        let saved = saved.ok_or_else(|| invalid("shared data was not loaded"))?;
        assert!(saved.restore_position);
        let mut data = saved.data;
        let mut loaded = Player::new(
            p.client.clone(),
            p.gameprofile.clone(),
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        );
        loaded.save_id = link.shared;
        loaded.permission_lvl.store(PermissionLvl::Zero);
        loaded.read_nbt(&mut data);
        assert_eq!(loaded.gameprofile.id, p.gameprofile.id);
        assert_eq!(loaded.get_entity().entity_uuid, p.gameprofile.id);
        assert_eq!(loaded.permission_lvl.load(), PermissionLvl::Zero);
        assert_eq!(loaded.get_entity().pos.load(), position);
        assert_eq!(loaded.get_experience_level(), 8);
        let stack = loaded.inventory.get_stack(0);
        assert_eq!(stack.item.id, Item::ARROW.id);
        assert_eq!(stack.item_count, n);
        loaded
            .inventory
            .set_stack(0, ItemStack::new(9, &Item::ARROW));
        let (id, nbt) = ServerPlayerData::capture(&loaded);
        assert_eq!(id, link.shared);
        assert_eq!(nbt.get_uuid("UUID"), Some(link.shared));
        storage.save_player_data(&id, nbt)?;
    }
    for (id, data) in original {
        assert_eq!(fs::read(storage.get_player_data_path(&id))?, data);
    }
    world.players.store(Arc::default());
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn only_the_two_admitted_players_can_agree_on_a_save()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::net::bedrock::mixed_session_with_links;
    let root = tempfile::tempdir()?;
    let (server, world, [bedrock, java], client) =
        mixed_session_with_links(&root, "none", true).await;
    let first = bedrock.gameprofile.id;
    let second = java.gameprofile.id;
    bedrock.permission_lvl.store(PermissionLvl::Zero);
    java.permission_lvl.store(PermissionLvl::Zero);
    let bedrock_source = bedrock.get_command_source(&server);
    let java_source = java.get_command_source(&server);
    let impersonation = bedrock_source.clone().with_entity(java.clone());
    let dispatcher = server.command_dispatcher.load_full();
    let keep = "sculith link keep PlacementJava";
    let accept = "sculith link use RegionalInput";
    assert_eq!(dispatcher.execute_input(keep, &bedrock_source), Ok(0));
    let admissions = {
        let mut roster = server
            .network_sessions
            .links
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        [
            roster.acquire(first, Edition::Bedrock),
            roster.acquire(second, Edition::Java),
        ]
    };
    assert_eq!(admissions, [Ok(None), Ok(None)]);
    assert_eq!(dispatcher.execute_input(accept, &java_source), Ok(0));
    assert_eq!(dispatcher.execute_input(keep, &bedrock_source), Ok(1));
    assert_eq!(
        dispatcher.execute_input("sculith link cancel", &bedrock_source),
        Ok(1)
    );
    assert_eq!(dispatcher.execute_input(accept, &java_source), Ok(0));
    assert_eq!(dispatcher.execute_input(keep, &bedrock_source), Ok(1));
    assert_eq!(dispatcher.execute_input(accept, &impersonation), Ok(0));
    assert_eq!(dispatcher.execute_input(accept, &java_source), Ok(1));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server
                .network_sessions
                .links
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .links
                .contains_key(&second)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let links = Sessions::open(&root.path().join("world"), true, false)?;
    assert_eq!(links.links[&first], links.links[&second]);
    assert_eq!(links.links[&first].keep, Edition::Bedrock);
    world.players.store(Arc::default());
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

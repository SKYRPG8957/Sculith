use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use sculith_util::{GameMode, math::vector3::Vector3};
use uuid::Uuid;

use crate::{
    entity::{Entity, EntityBase, player::Player},
    net::{
        ClientPlatform, GameProfile, PacketRateLimiter, PlayerConfig,
        bedrock::play_input_session,
        java::{JavaClient, pending::PendingConnection},
    },
    world::World,
};

use super::{PlayerConnectionCleanup, Server};

async fn assert_logout_releases_player(
    server: &Arc<Server>,
    world: &World,
    player: Arc<Player>,
) -> Result<(), Box<dyn std::error::Error>> {
    let id = player.gameprofile.id;
    let position = Vector3::new(8.5, -59.0, 9.5);
    player.get_entity().set_pos(position);
    assert!(world.get_player_by_uuid(id).is_some());
    assert!(server.player_data_storage.load_data(&id)?.is_none());

    // Install the same two attachments as normal admission and keep both handles past logout.
    let client = player.client.clone();
    client.set_player(player.clone());
    let sync_handler = player.screen_handler_sync_handler.clone();
    sync_handler.store_player(player.clone());
    let player_ref = Arc::downgrade(&player);

    match client.as_ref() {
        ClientPlatform::Bedrock(client) => {
            client.close().await;
            client.await_tasks().await;
        }
        ClientPlatform::Java(client) => {
            client.close();
            client.await_tasks().await;
        }
    }
    // Use the shutdown departure fallback because this fixture has no running ticker.
    server.stop();
    tokio::time::timeout(
        Duration::from_secs(10),
        server.finish_player_connection(&player),
    )
    .await?;

    assert!(world.get_player_by_uuid(id).is_none());
    let saved = server
        .player_data_storage
        .load_data(&id)?
        .ok_or_else(|| io::Error::other("logout did not save player data"))?;
    assert_eq!(Entity::saved_position(&saved), Some(position));

    drop(player);
    let released = player_ref.upgrade().is_none();
    drop((client, sync_handler));
    world.level.shutdown().await;
    assert!(released, "logout kept the detached player alive");
    Ok(())
}

#[tokio::test]
async fn bedrock_logout_releases_player() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let (server, world, player, _) = play_input_session(&directory).await;
    assert_logout_releases_player(&server, &world, player).await
}

#[tokio::test]
async fn java_logout_releases_player() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let (server, world, _, _) = play_input_session(&directory).await;
    let (stream, _peer) = tokio::io::duplex(4096);
    let (read, write) = tokio::io::split(stream);
    let pending = PendingConnection::from_transport(
        Box::new(read),
        Box::new(write),
        SocketAddr::from(([127, 0, 0, 1], 0)),
        2,
        PacketRateLimiter::new(false, 0.0, 0.0),
        Arc::downgrade(&server),
    );
    let profile = GameProfile {
        id: Uuid::new_v4(),
        name: "LogoutJava".into(),
        properties: sculith_util::arc_cell::ArcCell::default(),
        profile_actions: None,
    };
    let config = PlayerConfig::default();
    let client = JavaClient::from_pending(pending, profile.clone(), config.clone());
    let player = Arc::new(Player::new(
        Arc::new(ClientPlatform::Java(client)),
        profile,
        config,
        &world,
        GameMode::Survival,
    ));
    world.players.store(Arc::new(vec![player.clone()]));
    assert_logout_releases_player(&server, &world, player).await
}

#[tokio::test]
async fn abandoned_admission_releases_player() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let (server, world, player, bedrock) = play_input_session(&directory).await;
    assert!(world.detach_player(&player));
    let id = player.gameprofile.id;
    let client = player.client.clone();
    let sync_handler = player.screen_handler_sync_handler.clone();
    let player_ref = Arc::downgrade(&player);

    let pending = PlayerConnectionCleanup::new(&player);
    client.set_player(player.clone());
    sync_handler.store_player(player.clone());
    drop(pending);

    drop(player);
    let released = player_ref.upgrade().is_none();
    drop((client, sync_handler));
    bedrock.close().await;
    world.level.shutdown().await;
    assert!(released, "abandoned admission kept the player alive");
    assert!(server.player_data_storage.load_data(&id)?.is_none());
    Ok(())
}

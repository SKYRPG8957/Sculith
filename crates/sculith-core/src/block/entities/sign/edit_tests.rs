use super::{DyeColor, SignEntityRef, build_sign_text_compound};
use crate::{
    block::{
        BlockBehaviour, BlockHitResult, NormalUseArgs, PlayerPlacedArgs, blocks::signs::SignBlock,
    },
    entity::EntityBase,
    plugin::{
        EventHandler,
        api::events::{
            EventPriority, block::sign_change::SignChangeEvent,
            player::player_open_sign::PlayerOpenSignEvent,
        },
    },
    server::Server,
    world::BUILD_MARKER_BYPASS,
};
use futures::future::BoxFuture;
use sculith_data::{Block, BlockDirection};
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::server::block_actor_data::SBlockActorData, java::server::play::SUpdateSign,
};
use sculith_util::{
    GameMode,
    math::{position::BlockPos, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use sculith_world::world::BlockFlags;
use std::sync::{Arc, Mutex, MutexGuard};

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct SignHook;
impl EventHandler<SignChangeEvent> for SignHook {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut SignChangeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match event.lines[0].as_str() {
                "cancel" => event.cancelled = true,
                "deny" => {
                    event.player.world().set_block_state(
                        &event.block_pos.down(),
                        Block::DENY.default_state.id,
                        BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
                    );
                }
                _ => event.lines = vec!["approved".to_string()],
            }
        })
    }
}

fn bedrock_edit(pos: BlockPos) -> SBlockActorData {
    let mut back = NbtCompound::new();
    back.put_string("Text", "raw\ndiscard".to_owned());
    back.put_bool("IgnoreLighting", true);
    back.put_int("SignTextColor", -5231066);
    let mut tags = NbtCompound::new();
    tags.put_string("id", "Sign".to_owned());
    tags.put_compound("BackText", back);
    SBlockActorData {
        block_position: pos,
        actor_data_tags: tags,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wall_sign_respects_target_marker_and_finishes_both_edit_sessions() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    server.plugin_manager.register::<SignChangeEvent, _>(
        Arc::new(SignHook),
        EventPriority::Normal,
        true,
    );
    for player in [&bedrock, &java] {
        player.gamemode.store(GameMode::Survival);
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
    }
    let pos = BlockPos::new(11, 100, 10);
    let wall = BlockPos::new(11, 100, 11);
    let put = |at: BlockPos, block: &Block| {
        world.set_block_state(
            &at,
            block.default_state.id,
            BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    };
    put(wall.down(), &Block::DENY);
    put(wall, &Block::STONE);
    put(pos.down(), &Block::ALLOW);
    put(pos, &Block::OAK_WALL_SIGN);
    let entity = world
        .get_block_entity(&pos)
        .ok_or_else(|| std::io::Error::other("missing wall sign"))?;
    let sign = SignEntityRef::from_block_entity(&*entity)
        .ok_or_else(|| std::io::Error::other("not a sign"))?;
    let editor = || {
        sign.currently_editing_player()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let java_client = java
        .client
        .java()
        .ok_or_else(|| std::io::Error::other("missing Java client"))?;
    let write = |first: &str| {
        *editor() = Some(java.gameprofile.id);
        java_client.handle_sign_update(
            &java,
            &SUpdateSign {
                location: pos,
                is_front_text: true,
                line_1: first,
                line_2: "discard",
                line_3: "",
                line_4: "",
            },
        );
    };
    write("cancel");
    assert!(!sign.front_text().has_message(false));
    assert_eq!(*editor(), None);
    write("deny");
    assert!(!sign.front_text().has_message(false));
    assert_eq!(*editor(), None);

    let edit_back = || {
        *editor() = Some(bedrock.gameprofile.id);
        client.handle_block_actor_data(&bedrock, &bedrock_edit(pos));
    };
    edit_back();
    assert!(!sign.back_text().has_message(false));
    assert_eq!(*editor(), None);
    put(pos.down(), &Block::ALLOW);
    write("raw");
    sign.back_text().set_color(DyeColor::Blue);
    edit_back();
    assert_eq!(sign.back_text().get_color(), DyeColor::Blue);
    assert!(!sign.back_text().has_glowing_text());
    for side in [sign.front_text(), sign.back_text()] {
        assert_eq!(
            build_sign_text_compound(side).get_string("Text"),
            Some("approved\n\n\n")
        );
    }
    assert_eq!(*editor(), None);
    world.players.store(Arc::default());
    java_client.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

type OpenAction = fn(&mut PlayerOpenSignEvent);

#[derive(Default)]
struct FaceHook {
    opens: Mutex<Vec<bool>>,
    changes: Mutex<Vec<String>>,
    next: Mutex<Option<OpenAction>>,
}

impl FaceHook {
    fn register(server: &Server) -> Arc<Self> {
        let hooks = Arc::new(Self::default());
        server.plugin_manager.register::<PlayerOpenSignEvent, _>(
            hooks.clone(),
            EventPriority::Normal,
            true,
        );
        server.plugin_manager.register::<SignChangeEvent, _>(
            hooks.clone(),
            EventPriority::Normal,
            true,
        );
        hooks
    }
}

impl EventHandler<PlayerOpenSignEvent> for FaceHook {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut PlayerOpenSignEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            lock(&self.opens).push(event.is_front);
            let action = lock(&self.next).take();
            if let Some(action) = action {
                action(event);
            }
        })
    }
}

impl EventHandler<SignChangeEvent> for FaceHook {
    fn handle_blocking<'a>(
        &'a self,
        _: &'a Arc<Server>,
        event: &'a mut SignChangeEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            lock(&self.changes).push(event.lines[0].clone());
            match event.lines[0].as_str() {
                "reopen" => event.player.open_sign_editor(event.block_pos, false),
                "handoff" => {
                    let world = event.player.world();
                    let other = world
                        .players
                        .load()
                        .iter()
                        .find(|p| p.gameprofile.id != event.player.gameprofile.id)
                        .cloned();
                    if let Some(entity) = world.get_block_entity(&event.block_pos)
                        && let Some(sign) = SignEntityRef::from_block_entity(&*entity)
                        && let Some(other) = other
                    {
                        *lock(sign.currently_editing_player()) = None;
                        other.open_sign_editor(event.block_pos, false);
                    }
                }
                _ => {}
            }
        })
    }
}

fn both_faces(pos: BlockPos, front: &str, back: &str) -> SBlockActorData {
    let mut tags = NbtCompound::new();
    tags.put_string("id", "Sign".to_owned());
    for (name, line) in [("FrontText", front), ("BackText", back)] {
        let mut face = NbtCompound::new();
        face.put_string("Text", line.to_owned());
        tags.put_compound(name, face);
    }
    SBlockActorData {
        block_position: pos,
        actor_data_tags: tags,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sign_placement_and_click_use_the_same_open_event_and_only_one_face() -> std::io::Result<()>
{
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    let hooks = FaceHook::register(&server);
    let pos = BlockPos::new(11, 100, 8);
    let block = &Block::OAK_SIGN;
    // The default standing sign points north. This fixture clicks the
    // south side first, then moves across the sign to edit the back.
    let state_id = sculith_data::block_properties::OakSignProperties {
        rotation: 0,
        waterlogged: false,
    }
    .to_state_id(block);
    bedrock
        .get_entity()
        .set_pos(Vector3::new(11.5, 100.0, 10.5));
    let flags = BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE;
    world.set_block_state(&pos.down(), Block::STONE.default_state.id, flags);
    world.set_block_state(&pos, state_id, flags);
    let entity = world
        .get_block_entity(&pos)
        .ok_or_else(|| std::io::Error::other("missing sign entity"))?;
    let sign = SignEntityRef::from_block_entity(&*entity)
        .ok_or_else(|| std::io::Error::other("not a sign"))?;
    let owner = || *lock(sign.currently_editing_player());
    *lock(&hooks.next) = Some(|event| event.cancelled = true);
    SignBlock.player_placed(PlayerPlacedArgs {
        world: &world,
        block,
        state_id,
        position: &pos,
        direction: BlockDirection::Up,
        player: &bedrock,
    });
    assert_eq!(owner(), None);
    assert_eq!(*lock(&hooks.opens), [true]);
    let click = |face, z| {
        SignBlock.normal_use(NormalUseArgs {
            server: &server,
            world: &world,
            block,
            position: &pos,
            player: &bedrock,
            hit: &BlockHitResult {
                face: &face,
                cursor_pos: &Vector3::new(0.5, 0.5, z),
            },
        })
    };
    *lock(&hooks.next) = Some(|event| event.cancelled = true);
    assert!(!click(BlockDirection::South, 1.0).consumes_action());
    assert_eq!(owner(), None);
    assert!(click(BlockDirection::South, 1.0).consumes_action());
    assert_eq!(owner(), Some(bedrock.gameprofile.id));
    assert_eq!(*lock(&hooks.opens), [true, true, true]);
    java.open_sign_editor(pos, false);
    assert_eq!(owner(), Some(bedrock.gameprofile.id));
    client.handle_block_actor_data(&bedrock, &both_faces(pos, "front", "stale-back"));
    assert!(!sign.back_text().has_message(false));
    bedrock.get_entity().set_pos(Vector3::new(11.5, 100.0, 6.5));
    assert!(click(BlockDirection::North, 0.0).consumes_action());
    assert_eq!(lock(&hooks.opens).last(), Some(&false));
    client.handle_block_actor_data(&bedrock, &both_faces(pos, "stale-front", "back"));
    assert_eq!(*lock(&hooks.changes), ["front", "back"]);
    assert!(sign.front_text().get_message(0, false).contains("front"));
    assert!(!sign.front_text().get_message(0, false).contains("stale"));
    assert!(sign.back_text().get_message(0, false).contains("back"));
    assert_eq!(owner(), None);
    let virtual_pos = pos.up();
    let before = lock(&hooks.opens).len();
    assert!(!bedrock.try_open_sign_editor(virtual_pos, true));
    bedrock.open_sign_editor(virtual_pos, true);
    assert_eq!(lock(&hooks.opens).len(), before + 1);
    assert!(world.get_block_entity(&virtual_pos).is_none());
    world.players.store(Arc::default());
    java.client
        .java()
        .ok_or_else(|| std::io::Error::other("Java client"))?
        .close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_sign_preserves_the_new_editor_or_side_on_a_late_reply() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    crate::content::install_for_test(&directory)?;
    let (server, world, [bedrock, java], client) =
        crate::net::bedrock::mixed_block_session(&directory).await;
    let hooks = FaceHook::register(&server);
    let pos = BlockPos::new(11, 100, 9);
    let flags = BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE;
    world.set_block_state(&pos.up(), Block::STONE.default_state.id, flags);
    world.set_block_state(&pos, Block::OAK_HANGING_SIGN.default_state.id, flags);
    let entity = world
        .get_block_entity(&pos)
        .ok_or_else(|| std::io::Error::other("missing sign entity"))?;
    let sign = SignEntityRef::from_block_entity(&*entity)
        .ok_or_else(|| std::io::Error::other("not a sign"))?;
    let owner = || *lock(sign.currently_editing_player());
    let java_client = java
        .client
        .java()
        .ok_or_else(|| std::io::Error::other("Java client"))?;
    java_client.version.store(JavaMinecraftVersion::V_1_20);
    let write = |front: bool, line: &str| {
        java_client.handle_sign_update(
            &java,
            &SUpdateSign {
                location: pos,
                is_front_text: front,
                line_1: line,
                line_2: "",
                line_3: "",
                line_4: "",
            },
        );
    };
    java.open_sign_editor(pos, true);
    write(true, "reopen");
    assert_eq!(owner(), Some(java.gameprofile.id));
    write(true, "stale");
    assert_eq!(owner(), Some(java.gameprofile.id));
    write(false, "back");
    assert!(!sign.front_text().has_message(false));
    assert_eq!(*lock(&hooks.changes), ["reopen", "back"]);
    java.open_sign_editor(pos, true);
    write(true, "handoff");
    assert_eq!(owner(), Some(bedrock.gameprofile.id));
    assert!(!sign.front_text().has_message(false));
    client.handle_block_actor_data(&bedrock, &both_faces(pos, "ignored", "accepted"));
    assert_eq!(owner(), None);
    assert!(sign.back_text().get_message(0, false).contains("accepted"));
    for mode in [GameMode::Spectator, GameMode::Adventure] {
        java.gamemode.store(mode);
        java.open_sign_editor(pos, true);
        assert_eq!(owner(), None);
    }
    java.gamemode.store(GameMode::Survival);
    *lock(&hooks.next) = Some(|event| {
        event
            .player
            .get_entity()
            .set_pos(Vector3::new(70.0, 100.0, 70.0));
    });
    java.open_sign_editor(pos, true);
    assert_eq!(owner(), None);
    java.get_entity().set_pos(Vector3::new(12.5, 100.0, 10.5));
    server
        .permission_manager
        .set_permission(java.gameprofile.id, BUILD_MARKER_BYPASS, false);
    *lock(&hooks.next) = Some(|event| {
        event.player.world().set_block_state(
            &event.block_pos.down(),
            Block::DENY.default_state.id,
            BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
        );
    });
    java.open_sign_editor(pos, true);
    assert_eq!(owner(), None);
    world.set_block_state(&pos.down(), Block::ALLOW.default_state.id, flags);
    java.open_sign_editor(pos, true);
    assert_eq!(owner(), Some(java.gameprofile.id));
    java.gamemode.store(GameMode::Creative);
    write(true, "mode-changed");
    assert_eq!(owner(), None);
    assert!(!sign.front_text().has_message(false));
    world.players.store(Arc::default());
    java_client.close();
    client.close().await;
    world.level.shutdown().await;
    Ok(())
}

#[test]
fn lines_fit_both_editions_without_splitting_utf16_pairs() {
    use super::valid_sign_line;
    assert!(valid_sign_line(&"글".repeat(384)));
    assert!(!valid_sign_line(&"글".repeat(385)));
    assert!(valid_sign_line(&"🪧".repeat(192)));
    assert!(!valid_sign_line(&"🪧".repeat(193)));
    for line in ["line\nbreak", "line\rbreak", "line\0tail"] {
        assert!(!valid_sign_line(line));
    }
}

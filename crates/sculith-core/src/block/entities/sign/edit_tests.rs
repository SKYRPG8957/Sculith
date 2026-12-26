use super::{DyeColor, SignEntityRef, build_sign_text_compound};
use crate::{
    plugin::{
        EventHandler,
        api::events::{EventPriority, block::sign_change::SignChangeEvent},
    },
    server::Server,
    world::BUILD_MARKER_BYPASS,
};
use futures::future::BoxFuture;
use sculith_data::Block;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::{
    bedrock::server::block_actor_data::SBlockActorData, java::server::play::SUpdateSign,
};
use sculith_util::{GameMode, math::position::BlockPos};
use sculith_world::world::BlockFlags;
use std::sync::Arc;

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

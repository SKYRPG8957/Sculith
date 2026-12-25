use std::{
    path::PathBuf,
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

use sculith_core::{
    command::{
        argument_builder::{ArgumentBuilder, command, literal},
        context::command_context::CommandContext,
        node::{CommandExecutor, CommandExecutorResult},
    },
    plugin::{
        BoxFuture, Context, EventHandler, EventPriority,
        player::{player_join::PlayerJoinEvent, player_leave::PlayerLeaveEvent},
    },
    server::Server,
    world::World,
};
use sculith_data::dimension::Dimension;

pub fn register(context: &Arc<Context>, directory: PathBuf) -> Result<(), String> {
    if !directory.is_dir() {
        return Err(format!(
            "Reconnect fence directory is missing: {}",
            directory.display()
        ));
    }
    let arena = context
        .server
        .try_create_world("arena".into(), Dimension::OVERWORLD)
        .map_err(|error| error.to_string())?;
    context.register_command(
        command(
            "reconnect_arena",
            "Move the reconnect fixture player to the arena",
        )
        .then(literal("java").executes(MoveToArena("HandoffJava", arena.clone())))
        .then(literal("bedrock").executes(MoveToArena("HandoffBedrock", arena)))
        .build(),
        "minecraft:command.teleport",
    );
    let fence = Arc::new(DepartureFence {
        context: Arc::downgrade(context),
        directory,
    });
    context.register_event::<PlayerJoinEvent, _>(fence.clone(), EventPriority::Lowest, true);
    context.register_event::<PlayerLeaveEvent, _>(fence, EventPriority::Lowest, true);
    context.log("PROBE_RECONNECT_FENCE_READY");
    Ok(())
}

struct MoveToArena(&'static str, Arc<World>);

impl CommandExecutor for MoveToArena {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let Some(player) = context.server().get_player_by_name(self.0) else {
            return Ok(0);
        };
        let mut position = player.position();
        position.x = 12.5;
        position.y = -60.0;
        position.z = 9.5;
        // Commands run on the thread that applies the move. Waiting for it there would stop the
        // server, so this has to return once the move is scheduled.
        context.server().runtime.block_on(player.teleport_world(
            self.1.clone(),
            position,
            None,
            None,
        ));
        Ok(1)
    }
}

struct DepartureFence {
    context: Weak<Context>,
    directory: PathBuf,
}

impl EventHandler<PlayerJoinEvent> for DepartureFence {
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a mut PlayerJoinEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(context) = self.context.upgrade() {
                let profile = &event.player.gameprofile;
                let world = event.player.world();
                context.log(format!(
                    "PROBE_RECONNECT_JOIN player={} uuid={} world={} dimension={}",
                    profile.name,
                    profile.id,
                    world.get_world_name(),
                    world.dimension.minecraft_name,
                ));
            }
        })
    }
}

impl EventHandler<PlayerLeaveEvent> for DepartureFence {
    fn handle_blocking<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut PlayerLeaveEvent,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(context) = self.context.upgrade() else {
                return;
            };
            let profile = &event.player.gameprofile;
            if !matches!(profile.name.as_str(), "HandoffJava" | "HandoffBedrock") {
                return;
            }
            let gate = self.directory.join(profile.id.to_string());
            if !gate.is_file() {
                return;
            }
            // The world has already detached the player. Let other admissions run while
            // the test holds this session before its player and advancement writes.
            context.log(format!(
                "PROBE_RECONNECT_DEPARTURE_HELD player={} uuid={}",
                profile.name, profile.id
            ));
            let released = server
                .runtime
                .spawn_blocking(move || {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while gate.is_file() && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(20));
                    }
                    !gate.is_file()
                })
                .await
                .is_ok_and(|removed| removed);
            context.log(format!(
                "PROBE_RECONNECT_DEPARTURE_RELEASED player={} released={released}",
                profile.name
            ));
        })
    }
}

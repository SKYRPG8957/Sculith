use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use sculith_util::text::TextComponent;

use crate::command::{commands::is_world_command, dispatcher::CommandDispatcher};
use crate::entity::player::{Player, SpamType};
use crate::plugin::{
    player::{
        player_command_send::PlayerCommandSendEvent,
        player_permission_check::PlayerPermissionCheckEvent, player_teleport::PlayerTeleportEvent,
    },
    server::packet::{BedrockConnectionPacketSentEvent, PacketSentEvent},
};
use crate::world::World;

use super::Server;

const QUEUE_CAPACITY: usize = 256;
const BATCH_SIZE: usize = 32;

struct PlayerCommand {
    player: Weak<Player>,
    origin: CommandOrigin,
    text: String,
}

struct CommandOrigin {
    world: Weak<World>,
    bedrock_epoch: Option<u64>,
}

impl CommandOrigin {
    fn capture(player: &Player) -> Self {
        let bedrock_epoch = player
            .client
            .bedrock()
            .map(|client| client.world_input_epoch());
        let world = Arc::downgrade(&player.world());
        Self {
            world,
            bedrock_epoch,
        }
    }

    fn is_current(&self, player: &Arc<Player>, world: &Arc<World>) -> bool {
        std::ptr::eq(self.world.as_ptr(), Arc::as_ptr(world))
            && !player.client.closed()
            && world.is_open()
            && player.can_tick_in(world)
            && world
                .get_player_by_uuid(player.gameprofile.id)
                .is_some_and(|current| Arc::ptr_eq(&current, player))
            // The same world pointer can be reused after a respawn or a round trip.
            && self.bedrock_epoch == player.client.bedrock().map(|client| client.world_input_epoch())
    }
}

#[derive(Default)]
pub struct PlayerCommands {
    pending: Mutex<VecDeque<PlayerCommand>>,
}

#[derive(Clone, Copy)]
pub struct PlayerCommandIngress<'a> {
    pub(crate) queue: &'a PlayerCommands,
    pub(crate) world_owner: Option<&'a Arc<World>>,
}

impl PlayerCommands {
    fn submit(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        text: &str,
        world_owner: Option<&Arc<World>>,
    ) {
        if server.stop_token.is_cancelled() || !accept_command(server, player) {
            return;
        }

        let origin = CommandOrigin::capture(player);
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        // Earlier coordinated commands keep their order. A later one must wait for this owner.
        if let Some(world) = world_owner
            && pending.is_empty()
            && let Some(dispatcher) = world_command_dispatcher(server, text)
        {
            drop(pending);
            if origin.is_current(player, world) {
                let _runtime = server.runtime.enter();
                dispatch(server, player, &dispatcher, text, &origin);
            }
            return;
        }
        if pending.len() == QUEUE_CAPACITY {
            drop(pending);
            player.send_system_message(&TextComponent::text("Server command queue is full"));
            return;
        }
        pending.push_back(PlayerCommand {
            player: Arc::downgrade(player),
            origin,
            text: text.to_owned(),
        });
    }

    pub(super) fn has_pending(&self) -> bool {
        !self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    pub(super) fn run_all(&self, server: &Arc<Server>) {
        while !server.stop_token.is_cancelled() && self.has_pending() {
            self.run_pending(server);
        }
    }

    /// Runs at a coordinated boundary because commands and their hooks can touch any world.
    pub(super) fn run_pending(&self, server: &Arc<Server>) {
        let batch: Vec<_> = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let count = pending.len().min(BATCH_SIZE);
            pending.drain(..count).collect()
        };
        for command in batch {
            if server.stop_token.is_cancelled() {
                break;
            }
            let Some(player) = command.player.upgrade() else {
                continue;
            };
            if !command.origin.is_current(&player, &player.world()) {
                continue;
            }

            let mut event = PlayerCommandSendEvent::new(player.clone(), command.text);
            server.plugin_manager.fire_blocking(server, &mut event);
            if !event.cancelled {
                let _runtime = server.runtime.enter();
                dispatch(
                    server,
                    &player,
                    &server.command_dispatcher.load(),
                    &event.command,
                    &command.origin,
                );
            }
        }
    }
}

fn world_command_dispatcher(server: &Server, text: &str) -> Option<Arc<CommandDispatcher>> {
    let dispatcher = server.command_dispatcher.load_full();
    let plugins = &server.plugin_manager;
    (is_world_command(&dispatcher, text)
        && !plugins.has_handlers::<PlayerCommandSendEvent>()
        && !plugins.has_handlers::<PlayerPermissionCheckEvent>()
        && !plugins.has_handlers::<PacketSentEvent>()
        && !plugins.has_handlers::<BedrockConnectionPacketSentEvent>()
        && (!text.trim_start_matches('/').starts_with("execute ")
            || !plugins.has_handlers::<PlayerTeleportEvent>()))
    .then_some(dispatcher)
}

fn accept_command(server: &Server, player: &Player) -> bool {
    player.update_last_action_time();
    !player.check_chat_spam(server, SpamType::Command)
}

pub fn submit_player_command(
    server: &Arc<Server>,
    player: &Arc<Player>,
    text: &str,
    commands: Option<&PlayerCommands>,
) {
    if let Some(commands) = commands {
        commands.submit(server, player, text, None);
    } else {
        let owner = server.clone();
        let origin = CommandOrigin::capture(player);
        let player = player.clone();
        let text = text.to_owned();
        server.spawn_task(async move {
            execute_command_for_origin(&owner, &player, &text, &origin).await;
        });
    }
}

pub fn submit_inbound_player_command(
    server: &Arc<Server>,
    player: &Arc<Player>,
    text: &str,
    ingress: Option<PlayerCommandIngress<'_>>,
) {
    if let Some(ingress) = ingress {
        ingress
            .queue
            .submit(server, player, text, ingress.world_owner);
    } else {
        submit_player_command(server, player, text, None);
    }
}

pub async fn execute_player_command(server: &Arc<Server>, player: &Arc<Player>, text: &str) {
    let origin = CommandOrigin::capture(player);
    execute_command_for_origin(server, player, text, &origin).await;
}

async fn execute_command_for_origin(
    server: &Arc<Server>,
    player: &Arc<Player>,
    text: &str,
    origin: &CommandOrigin,
) {
    if !server.stop_token.is_cancelled()
        && origin.is_current(player, &player.world())
        && accept_command(server, player)
    {
        let mut event = PlayerCommandSendEvent::new(player.clone(), text.to_owned());
        server.plugin_manager.fire(server, &mut event).await;
        if !event.cancelled {
            dispatch(
                server,
                player,
                &server.command_dispatcher.load(),
                &event.command,
                origin,
            );
        }
    }
}

fn dispatch(
    server: &Arc<Server>,
    player: &Arc<Player>,
    dispatcher: &CommandDispatcher,
    text: &str,
    origin: &CommandOrigin,
) {
    let source = player.get_command_source(server);
    if !origin.is_current(player, source.world()) {
        return;
    }
    dispatcher.handle_command(&source, text);

    if server.advanced_config.commands.log_console {
        tracing::info!(
            "Player ({}): executed command /{text}",
            player.gameprofile.name
        );
    }
}

#[cfg(test)]
mod tests {
    use futures::future::BoxFuture;
    use sculith_util::{GameMode, PermissionLvl};

    use crate::net::bedrock::play_input_session;
    use crate::plugin::{EventHandler, api::events::EventPriority};

    use super::*;

    #[derive(Default)]
    struct CommandRecorder(Mutex<Vec<String>>);

    impl EventHandler<PlayerCommandSendEvent> for CommandRecorder {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PlayerCommandSendEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.lock().unwrap().push(event.command.clone());
                if event.command == "gamemode creative" {
                    event
                        .player
                        .client
                        .bedrock()
                        .unwrap()
                        .begin_world_input_epoch();
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bedrock_commands_expire_at_the_world_cutover() {
        let directory = tempfile::tempdir().unwrap();
        let (server, world, player, client) = play_input_session(&directory).await;
        player.permission_lvl.store(PermissionLvl::Four);
        let recorder = Arc::new(CommandRecorder::default());
        server
            .plugin_manager
            .register(recorder.clone(), EventPriority::Normal, true);

        let queue = PlayerCommands::default();
        queue.submit(&server, &player, "gamemode spectator", None);
        // The original world pointer still matches after a same-world respawn.
        client.begin_world_input_epoch();
        queue.submit(&server, &player, "gamemode adventure", None);
        std::thread::scope(|scope| scope.spawn(|| queue.run_pending(&server)).join().unwrap());

        assert_eq!(player.gamemode.load(), GameMode::Adventure);
        assert_eq!(*recorder.0.lock().unwrap(), ["gamemode adventure"]);

        // A plugin may wait while the player changes worlds. Revalidate after it returns.
        execute_player_command(&server, &player, "gamemode creative").await;
        assert_eq!(player.gamemode.load(), GameMode::Adventure);
        assert_eq!(
            *recorder.0.lock().unwrap(),
            ["gamemode adventure", "gamemode creative"]
        );

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }
}

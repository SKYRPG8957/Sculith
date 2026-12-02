use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::TitleMode;
use crate::server::Server;

const DESCRIPTION: &str = "Displays the server TPS and MSPT.";
const PERMISSION: &str = "pumpkin:command.tps";

struct TpsExecutor;

impl CommandExecutor for TpsExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let (tps, message) = status(context.source.server(), "TPS: ");
        context.source.send_message(message);
        Ok(tps as i32)
    }
}

struct TpsActionBarExecutor(bool);

impl CommandExecutor for TpsActionBarExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let player = context.source.player_or_err()?;
        player.set_tps_action_bar(self.0);
        let message = if self.0 {
            "TPS action bar enabled."
        } else {
            "TPS action bar disabled."
        };
        context
            .source
            .send_feedback(TextComponent::text(message), false);
        Ok(1)
    }
}

fn status(server: &Server, label: &'static str) -> (f64, TextComponent) {
    let max_tps = f64::from(server.basic_config.tps);
    let tps = server.get_tps().min(max_tps);
    let mspt = server.get_mspt();
    let tps_color = if tps >= max_tps * 0.9 {
        NamedColor::Green
    } else if tps >= max_tps * 0.75 {
        NamedColor::Yellow
    } else {
        NamedColor::Red
    };

    let message = TextComponent::text(label)
        .add_child(TextComponent::text(format!("{tps:.1}")).color_named(tps_color))
        .add_child(TextComponent::text(" MSPT: "))
        .add_child(TextComponent::text(format!("{mspt:.2}ms")).color_named(tps_color));
    (tps, message)
}

pub(crate) fn update_action_bars(server: &Server) {
    let mut message = None;
    server.for_each_player(|player| {
        if player.shows_tps_action_bar() && player.has_permission(server, PERMISSION) {
            let message = message.get_or_insert_with(|| status(server, "TPS (est.): ").1);
            player.show_title(message, &TitleMode::ActionBar);
        }
    });
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("tps", DESCRIPTION)
            .requires(PERMISSION)
            .executes(TpsExecutor)
            .then(literal("true").executes(TpsActionBarExecutor(true)))
            .then(literal("false").executes(TpsActionBarExecutor(false))),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::command::CommandSender;
    use crate::command::context::command_source::REQUIRES_PLAYER;
    use crate::net::bedrock::play_input_session;

    use super::*;

    #[tokio::test]
    async fn tps_action_bar_requires_a_player_and_the_existing_permission()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        let dispatcher = server.command_dispatcher.load_full();
        let console = CommandSender::Console.into_source(&server);
        let source = CommandSender::Player(player.clone()).into_source(&server);
        let execute = |command, source| {
            dispatcher
                .execute_input(command, source)
                .map_err(|error| error.message.get_text())
        };

        assert!(!player.shows_tps_action_bar());
        assert!(execute("tps true", &source).is_err());
        assert!(!player.shows_tps_action_bar());
        for command in ["tps true", "tps false"] {
            assert!(
                dispatcher
                    .execute_input(command, &console)
                    .is_err_and(|error| error.is(&REQUIRES_PLAYER))
            );
        }
        server.update_tick_times(80_000_000);
        assert_eq!(execute("tps", &console)?, 12);

        assert_eq!(execute("execute as @a run tps true", &console)?, 1);
        assert!(player.shows_tps_action_bar());
        assert!(execute("tps false", &source).is_err());
        assert!(player.shows_tps_action_bar());

        player.permission_lvl.store(PermissionLvl::Two);
        assert_eq!(execute("tps false", &source)?, 1);
        assert!(!player.shows_tps_action_bar());
        assert_eq!(execute("tps true", &source)?, 1);
        assert!(player.shows_tps_action_bar());
        assert_eq!(execute("tps", &source)?, 12);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

use std::time::Instant;

use rustc_hash::FxHashMap;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::{TextComponent, color::NamedColor};

use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::TitleMode;
use crate::server::Server;
use crate::server::tick_observation::WorldTickRates;

const DESCRIPTION: &str = "Displays the current world's TPS and the server MSPT.";
const PERMISSION: &str = "sculith:command.tps";

struct TpsExecutor;

impl CommandExecutor for TpsExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.source.server();
        let world = context.source.world();
        let tps = WorldTickRates::for_server(server)
            .map_or(0, |rates| rates.tps(world.uuid, Instant::now()));
        context.source.send_message(status(server, tps));
        Ok(i32::try_from(tps).unwrap_or(i32::MAX))
    }
}

struct TpsDetailExecutor;

impl CommandExecutor for TpsDetailExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.source.server();
        let world = context.source.world();
        let detail = WorldTickRates::for_server(server)
            .map(|rates| rates.detail(world.uuid))
            .unwrap_or_default();
        let line = if detail.ticks < 100 {
            format!("World tick time: collecting samples ({}/100)", detail.ticks)
        } else {
            let ms = |n: u64| n as f64 / 1_000_000.0;
            format!(
                "Last 100 ticks: P95 {:.2}ms, peak {:.2}ms | Worst 100-tick P95 in {} ticks: {:.2}ms",
                ms(detail.p95_ns),
                ms(detail.peak_ns),
                detail.ticks,
                ms(detail.worst_ns),
            )
        };
        context.source.send_message(TextComponent::text(line));
        Ok(i32::try_from(detail.ticks).unwrap_or(i32::MAX))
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

fn status(server: &Server, tps: u64) -> TextComponent {
    let target_tps = f64::from(server.tick_rate_manager.tickrate());
    let tps = tps as f64;
    let mspt = server.get_mspt();
    let tps_color = if tps >= target_tps * 0.9 {
        NamedColor::Green
    } else if tps >= target_tps * 0.75 {
        NamedColor::Yellow
    } else {
        NamedColor::Red
    };

    TextComponent::text("TPS: ")
        .add_child(TextComponent::text(format!("{tps:.1}")).color_named(tps_color))
        .add_child(TextComponent::text(" MSPT: "))
        .add_child(TextComponent::text(format!("{mspt:.2}ms")).color_named(tps_color))
}

pub fn update_action_bars(server: &Server) {
    let now = Instant::now();
    let rates = WorldTickRates::for_server(server);
    let mut messages = FxHashMap::default();
    server.for_each_player(|player| {
        if player.shows_tps_action_bar() && player.has_permission(server, PERMISSION) {
            let world = player.world().uuid;
            let message = messages.entry(world).or_insert_with(|| {
                let tps = rates.as_ref().map_or(0, |rates| rates.tps(world, now));
                status(server, tps)
            });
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
            .then(literal("detail").executes(TpsDetailExecutor))
            .then(literal("true").executes(TpsActionBarExecutor(true)))
            .then(literal("false").executes(TpsActionBarExecutor(false))),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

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
        assert!(execute("tps detail", &source).is_err());
        assert_eq!(execute("tps detail", &console)?, 0);
        assert!(!player.shows_tps_action_bar());
        for command in ["tps true", "tps false"] {
            assert!(
                dispatcher
                    .execute_input(command, &console)
                    .is_err_and(|error| error.is(&REQUIRES_PLAYER))
            );
        }
        server.update_tick_times(80_000_000);
        assert_eq!(execute("tps", &console)?, 0);
        let start = Instant::now()
            .checked_sub(Duration::from_millis(500))
            .ok_or("could not seed the observed tick rate clock")?;
        let observed = WorldTickRates::register(&server, start);
        for tick in 0..16 {
            observed.rates.record_at(
                world.uuid,
                start + Duration::from_millis(250 + tick),
                Duration::from_millis(2),
            );
        }
        assert_eq!(execute("tps", &console)?, 16);

        assert_eq!(execute("execute as @a run tps true", &console)?, 1);
        assert!(player.shows_tps_action_bar());
        assert!(execute("tps false", &source).is_err());
        assert!(player.shows_tps_action_bar());

        player.permission_lvl.store(PermissionLvl::Two);
        assert_eq!(execute("tps false", &source)?, 1);
        assert!(!player.shows_tps_action_bar());
        assert_eq!(execute("tps true", &source)?, 1);
        assert!(player.shows_tps_action_bar());
        assert_eq!(execute("tps", &source)?, 16);
        assert_eq!(execute("tps detail", &source)?, 16);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

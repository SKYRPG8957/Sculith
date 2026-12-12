use crate::command::{
    argument_builder::{ArgumentBuilder, argument, command, literal},
    argument_types::core::string::StringArgumentType,
    context::command_context::CommandContext,
    node::{CommandExecutor, CommandExecutorResult, dispatcher::CommandDispatcher},
    suggestion::{
        provider::{SuggestionProvider, SuggestionProviderResult},
        suggestions::SuggestionsBuilder,
    },
};
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_util::{
    PermissionLvl,
    permission::{Permission, PermissionDefault, PermissionRegistry},
    text::TextComponent,
};
use sculith_world::{CURRENT_BEDROCK_MC_PROTOCOL, CURRENT_BEDROCK_MC_VERSION};

const PERMISSION: &str = "sculith:command.sculith";
const DESCRIPTION: &str = "Display server information or link your player data.";

enum LinkAction {
    Help,
    Keep,
    Use,
    Cancel,
}

struct OtherEdition;

impl SuggestionProvider for OtherEdition {
    fn suggest(
        &self,
        context: &CommandContext,
        mut builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let server = context.source.server();
        if server.advanced_config.player_data.allow_player_links
            && let Some(source) = context.source.as_player()
        {
            for player in server.get_all_players() {
                if player.client.bedrock().is_some() != source.client.bedrock().is_some() {
                    builder = builder.suggest(player.gameprofile.name.clone());
                }
            }
        }
        builder.build()
    }
}

impl CommandExecutor for LinkAction {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let source = &context.source;
        let server = source.server();
        let Some(player) = source.as_player().filter(|p| {
            source
                .player_or_none()
                .is_some_and(|actor| std::ptr::eq(actor, p.as_ref()))
                && context
                    .input
                    .trim_start_matches('/')
                    .split_ascii_whitespace()
                    .next()
                    == Some("sculith")
        }) else {
            source.send_message(TextComponent::text(
                "Run /sculith link directly in player chat.",
            ));
            return Ok(0);
        };
        if player.save_id != player.gameprofile.id {
            source.send_message(TextComponent::text(
                "This profile is using a shared Bedrock and Java save.",
            ));
            return Ok(i32::from(matches!(self, Self::Help)));
        }
        if !server.advanced_config.player_data.allow_player_links {
            source.send_message(TextComponent::text(
                "New player links are disabled on this server.",
            ));
            return Ok(0);
        }
        match self {
            Self::Help => {
                source.send_message(TextComponent::text("Use /sculith link keep <player> to offer this save, or /sculith link cancel to withdraw the offer."));
                Ok(1)
            }
            Self::Cancel => {
                let cancelled = server.cancel_player_link(player.gameprofile.id);
                source.send_message(TextComponent::text(if cancelled {
                    "Offer cancelled."
                } else {
                    "No pending offer."
                }));
                Ok(i32::from(cancelled))
            }
            Self::Keep | Self::Use => {
                let argument = StringArgumentType::get(context, "player")?;
                let name = argument.trim();
                let name = name
                    .strip_prefix('"')
                    .and_then(|quoted| quoted.strip_suffix('"'))
                    .unwrap_or(name);
                let mut matches = server.get_all_players().into_iter().filter(|candidate| {
                    candidate.client.bedrock().is_some() != player.client.bedrock().is_some()
                        && candidate.gameprofile.name == name
                });
                let Some(other) = matches.next().filter(|_| matches.next().is_none()) else {
                    source.send_message(TextComponent::text(
                        "Enter the exact name of one online player from the other edition.",
                    ));
                    return Ok(0);
                };
                if matches!(self, Self::Keep) && server.offer_player_link(&player, &other) {
                    source.send_message(TextComponent::text("Offer sent. This save will be shared if the other account agrees within 90 seconds. Use /sculith link cancel to withdraw."));
                    Ok(1)
                } else if matches!(self, Self::Use) && server.accept_player_link(&player, &other) {
                    Ok(1)
                } else {
                    source.send_message(TextComponent::text(
                        "Cannot link. Check the offer and make sure both accounts are unlinked.",
                    ));
                    Ok(0)
                }
            }
        }
    }
}

struct Version;
struct Contributors;
struct Performance;

impl CommandExecutor for Performance {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.source.server();
        let mut window = server.get_tick_times_nanos_copy();
        let count = (server.tick_count.load(std::sync::atomic::Ordering::Relaxed) as usize)
            .min(window.len());
        if count == 0 {
            return Ok(0);
        }
        let times = &mut window[..count];
        times.sort_unstable();
        let ms = |percent: usize| times[(count * percent).div_ceil(100) - 1] as f64 / 1_000_000.0;
        context.source.send_message(TextComponent::text(format!(
            "SCULITH_TICK sample={count} p50={:.2} p95={:.2} p99={:.2} max={:.2} ms",
            ms(50),
            ms(95),
            ms(99),
            ms(100)
        )));
        Ok(1)
    }
}

impl CommandExecutor for Version {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        context.source.send_message(TextComponent::text(format!(
            "Sculith {} ({})\nBedrock {} (protocol {})\nJava {} (protocol {})",
            env!("CARGO_PKG_VERSION"),
            env!("GIT_HASH"),
            CURRENT_BEDROCK_MC_VERSION,
            CURRENT_BEDROCK_MC_PROTOCOL,
            CURRENT_MC_VERSION,
            CURRENT_MC_VERSION.protocol_version(),
        )));
        Ok(1)
    }
}

impl CommandExecutor for Contributors {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        context.source.send_message(TextComponent::text(
            "Sculith contributors · https://github.com/SKYRPG8957/Sculith/graphs/contributors",
        ));
        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Zero),
    ));
    dispatcher.register_with_aliases(
        command("sculith", DESCRIPTION)
            .requires(PERMISSION)
            .then(
                literal("link")
                    .executes(LinkAction::Help)
                    .then(
                        literal("keep").then(
                            argument("player", StringArgumentType::GreedyPhrase)
                                .suggests(OtherEdition)
                                .executes(LinkAction::Keep),
                        ),
                    )
                    .then(
                        literal("use").then(
                            argument("player", StringArgumentType::GreedyPhrase)
                                .suggests(OtherEdition)
                                .executes(LinkAction::Use),
                        ),
                    )
                    .then(literal("cancel").executes(LinkAction::Cancel)),
            )
            .then(literal("performance").executes(Performance))
            .then(literal("contributors").executes(Contributors))
            .executes(Version),
        &["version"],
    );
}

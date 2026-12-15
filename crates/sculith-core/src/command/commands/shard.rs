use sculith_protocol::bedrock::client::transfer::CTransfer as BedrockCTransfer;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::java::client::play::CTransfer as JavaCTransfer;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use tracing::info;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::REQUIRES_PLAYER;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Reconnect to an operator-configured Sculith server.";
const PERMISSION: &str = "sculith:command.shard";
const UNKNOWN_DESTINATION: CommandErrorType<0> =
    CommandErrorType::new("sculith.shard.unknown", "sculith.shard.unknown");

struct ShardExecutor;

impl CommandExecutor for ShardExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let player = context
            .source
            .output
            .as_player()
            .ok_or_else(|| REQUIRES_PLAYER.create_without_context())?;
        let name = StringArgumentType::get(context, "destination")?;
        let directory = &context.source.server().advanced_config.networking.handoff;
        let Some(target) = directory.get(name) else {
            return Err(CommandSyntaxError::create_without_context(
                &UNKNOWN_DESTINATION,
                TextComponent::text("Unknown or unconfigured shard."),
            ));
        };

        let host = target.host();
        let java = JavaCTransfer::new(host, VarInt(i32::from(target.port(false))));
        let bedrock = BedrockCTransfer::new(host.to_owned(), target.port(true), false);
        player.try_enqueue_packet_editioned(&java, &bedrock);
        info!(player = %player.gameprofile.name, shard = name, "Requested client handoff");
        Ok(1)
    }
}

pub(super) fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Three),
    ));
    dispatcher.register(
        command("shard", DESCRIPTION)
            .requires(PERMISSION)
            .then(argument("destination", StringArgumentType::SingleWord).executes(ShardExecutor)),
    );
}

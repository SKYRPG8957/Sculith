use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, command, literal};
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Reloads the server's datapacks.";
const PERMISSION: &str = "minecraft:command.reload";

struct ReloadExecutor;

impl CommandExecutor for ReloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        // Vanilla announces the reload before doing it, so the feedback
        // arrives even though reloading takes a moment.
        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_RELOAD_SUCCESS,
                translation::java::COMMANDS_RELOAD_SUCCESS,
                [],
            ),
            true,
        );

        let server = context.server().clone();
        server.reload_datapacks(&server);

        Ok(0)
    }
}

struct ReloadResourcePackExecutor;

impl CommandExecutor for ReloadResourcePackExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server = context.server().clone();
        let task_server = server.clone();
        let source = context.source.clone();
        server.spawn_task(async move {
            if let Some(local) = task_server.standalone_java.clone() {
                match task_server
                    .runtime
                    .spawn_blocking(move || local.reload())
                    .await
                    .map_err(std::io::Error::other)
                    .and_then(std::convert::identity)
                {
                    Ok(id) => source.send_feedback(
                        TextComponent::text(format!("Java resource pack reloaded ({id})")),
                        false,
                    ),
                    Err(error) => source.send_error(TextComponent::text(format!(
                        "Java resource pack reload failed: {error}"
                    ))),
                }
                return;
            }
            match task_server.reload_shared_resources().await {
                Ok(pack) => source.send_feedback(
                    TextComponent::text(format!(
                        "Shared resource pack reloaded (Bedrock {}, Java {})",
                        pack.bundle.bedrock_id, pack.bundle.java_id
                    )),
                    false,
                ),
                Err(error) => source.send_error(TextComponent::text(format!(
                    "Shared resource pack reload failed: {error}"
                ))),
            }
        });
        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("reload", DESCRIPTION)
            .requires(PERMISSION)
            .executes(ReloadExecutor)
            .then(literal("resourcepack").executes(ReloadResourcePackExecutor)),
    );
}

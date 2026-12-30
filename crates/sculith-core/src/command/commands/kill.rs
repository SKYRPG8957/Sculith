use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::world::with_registry_reuse_scope;
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

const DESCRIPTION: &str = "Kills all target entities.";

const PERMISSION: &str = "minecraft:command.kill";

const ARG_TARGETS: &str = "targets";

struct TargetsExecutor;

impl CommandExecutor for TargetsExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let start = crate::world::tick_phases::trace_entity_work().then(std::time::Instant::now);
        let targets = EntityArgumentType::get_entities(context, ARG_TARGETS)?;
        let removal = start.map(|_| std::time::Instant::now());
        let target_count = targets.len();
        let kill_targets = || {
            for group in targets.chunks(sculith_command::node::MAX_FORK_GROUP) {
                if group.len() > 1
                    && let Some(server) = context.source.server.as_ref()
                    && crate::world::World::try_kill_arrow_group(server, group)
                {
                    continue;
                }
                for target in group {
                    target.kill(target.as_ref());
                }
            }
        };
        let run = || {
            let reuse_registry = target_count > 1
                && context.source.server.as_ref().is_some_and(|server| {
                    server.plugin_manager.try_without_native_code().is_some()
                });
            if reuse_registry {
                with_registry_reuse_scope(kill_targets);
            } else {
                kill_targets();
            }
        };

        if let (Some(start), Some(removal)) = (start, removal) {
            let parts = crate::world::tick_phases::RemovalPhases::measure(run);
            let remove_ns = removal.elapsed().as_nanos();
            tracing::trace!(
                target: "sculith::benchmark",
                "SCULITH_BENCH_KILL_TARGETS actors={target_count} select_ns={} remove_ns={remove_ns} removed={} tracker_ns={} registry_ns={} java_ns={} bedrock_ns={} lookup_ns={} claim_ns={} links_ns={}",
                removal.duration_since(start).as_nanos(),
                parts.actors,
                parts.tracker.as_nanos(),
                parts.registry.as_nanos(),
                parts.java.as_nanos(),
                parts.bedrock.as_nanos(),
                parts.lookup.as_nanos(),
                parts.claim.as_nanos(),
                parts.links.as_nanos(),
            );
        } else {
            run();
        }

        let msg = if target_count == 1 {
            TextComponent::translate_cross(
                translation::java::COMMANDS_KILL_SUCCESS_SINGLE,
                translation::bedrock::COMMANDS_KILL_SUCCESSFUL,
                [targets[0].get_display_name()],
            )
        } else {
            TextComponent::translate_cross(
                translation::java::COMMANDS_KILL_SUCCESS_MULTIPLE,
                translation::bedrock::COMMANDS_KILL_SUCCESSFUL,
                [TextComponent::text(target_count.to_string())],
            )
        };

        context.source.send_feedback(msg, true);

        Ok(target_count as i32)
    }
}

struct SelfExecutor;

impl CommandExecutor for SelfExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let target = context.source.entity_or_err()?;
        target.kill(&*target);

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_KILL_SUCCESS_SINGLE,
                translation::bedrock::COMMANDS_KILL_SUCCESSFUL,
                [target.get_display_name()],
            ),
            true,
        );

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
        command("kill", DESCRIPTION)
            .requires(PERMISSION)
            .then(argument(ARG_TARGETS, EntityArgumentType::Entities).executes(TargetsExecutor))
            .executes(SelfExecutor),
    );
}

use std::sync::LazyLock;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::coordinates::Coordinates;
use crate::command::argument_types::coordinates::column_pos::ColumnPosArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::detached::CommandDetachedNode;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

const DESCRIPTION: &str = "Constantly load chunks in the world.";
const PERMISSION: &str = "minecraft:command.forceload";

static ERROR_FAILED_ADD: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FORCELOAD_ADDED_FAILURE,
    "No world in source",
);
static ERROR_FAILED_REMOVE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FORCELOAD_REMOVED_FAILURE,
    "No world in source",
);
static ERROR_FAILED_QUERY: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FORCELOAD_QUERY_FAILURE,
    "No world in source",
);
static ERROR_TOO_MANY: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_FORCELOAD_TOOBIG,
    "Too many chunks",
);

enum EditColumns {
    Add,
    Remove,
}

impl CommandExecutor for EditColumns {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let from = ColumnPosArgumentType::get_column_pos(context, "from")?.0;
        let to = if context.get_argument::<Coordinates>("to").is_ok() {
            ColumnPosArgumentType::get_column_pos(context, "to")?.0
        } else {
            from
        };
        let (error, single, multiple) = match self {
            Self::Add => (
                &ERROR_FAILED_ADD,
                translation::java::COMMANDS_FORCELOAD_ADDED_SINGLE,
                translation::java::COMMANDS_FORCELOAD_ADDED_MULTIPLE,
            ),
            Self::Remove => (
                &ERROR_FAILED_REMOVE,
                translation::java::COMMANDS_FORCELOAD_REMOVED_SINGLE,
                translation::java::COMMANDS_FORCELOAD_REMOVED_MULTIPLE,
            ),
        };
        let world = context
            .source
            .world
            .as_ref()
            .ok_or_else(|| error.create_without_context())?;
        let min_x = from.x.min(to.x) >> 4;
        let max_x = from.x.max(to.x) >> 4;
        let min_z = from.y.min(to.y) >> 4;
        let max_z = from.y.max(to.y) >> 4;
        let total = i64::from(max_x - min_x + 1) * i64::from(max_z - min_z + 1);
        if total > 256 {
            return Err(ERROR_TOO_MANY.create_without_context(
                TextComponent::text("256"),
                TextComponent::text(total.to_string()),
            ));
        }
        let mut first = None;
        let changed = world
            .edit_forceload(|columns| {
                for x in min_x..=max_x {
                    for z in min_z..=max_z {
                        let position = [x, z];
                        let updated = match self {
                            Self::Add => columns.insert(position),
                            Self::Remove => columns.remove(&position),
                        };
                        if updated {
                            first.get_or_insert(position);
                        }
                    }
                }
            })
            .map_err(|message| {
                CommandSyntaxError::create_without_context(error, TextComponent::text(message))
            })?;
        let [x, z] = first.ok_or_else(|| error.create_without_context())?;
        let dimension = TextComponent::text(world.dimension.minecraft_name);
        let text = if changed == 1 {
            TextComponent::translate_cross(
                single,
                single,
                [TextComponent::text(format!("[{x}, {z}]")), dimension],
            )
        } else {
            TextComponent::translate_cross(
                multiple,
                multiple,
                [
                    TextComponent::text(changed.to_string()),
                    dimension,
                    TextComponent::text(format!("[{min_x}, {min_z}]")),
                    TextComponent::text(format!("[{max_x}, {max_z}]")),
                ],
            )
        };
        context.source.send_feedback(text, true);
        Ok(changed as i32)
    }
}

struct ForceloadRemoveAllExecutor;

impl CommandExecutor for ForceloadRemoveAllExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context
            .source
            .world
            .as_ref()
            .ok_or_else(|| ERROR_FAILED_REMOVE.create_without_context())?;

        let removed_count = world
            .edit_forceload(std::collections::BTreeSet::clear)
            .map_err(|message| {
                CommandSyntaxError::create_without_context(
                    &ERROR_FAILED_REMOVE,
                    TextComponent::text(message),
                )
            })?;

        let dimension_name = world.dimension.minecraft_name.to_string();

        let text = TextComponent::translate_cross(
            translation::java::COMMANDS_FORCELOAD_REMOVED_ALL,
            translation::java::COMMANDS_FORCELOAD_REMOVED_ALL,
            [TextComponent::text(dimension_name)],
        );
        context.source.send_feedback(text, true);

        Ok(removed_count as i32)
    }
}

struct ForceloadQueryExecutor;

impl CommandExecutor for ForceloadQueryExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let world = context
            .source
            .world
            .as_ref()
            .ok_or_else(|| ERROR_FAILED_QUERY.create_without_context())?;

        let columns = world.forceload_columns();
        if context.get_argument::<Coordinates>("pos").is_ok() {
            let pos = ColumnPosArgumentType::get_column_pos(context, "pos")?;
            let column = [pos.0.x >> 4, pos.0.y >> 4];
            let forced = columns.contains(&column);
            let key = if forced {
                translation::java::COMMANDS_FORCELOAD_QUERY_SUCCESS
            } else {
                translation::java::COMMANDS_FORCELOAD_QUERY_FAILURE
            };
            let text = TextComponent::translate_cross(
                key,
                key,
                [
                    TextComponent::text(format!("[{}, {}]", column[0], column[1])),
                    TextComponent::text(world.dimension.minecraft_name),
                ],
            );
            if forced {
                context.source.send_feedback(text, false);
            } else {
                context.source.send_error(text);
            }
            return Ok(i32::from(forced));
        }

        let all_forced: Vec<_> = columns.iter().map(|[x, z]| format!("[{x}, {z}]")).collect();
        if all_forced.is_empty() {
            let text = TextComponent::translate_cross(
                translation::java::COMMANDS_FORCELOAD_ADDED_NONE,
                translation::java::COMMANDS_FORCELOAD_ADDED_NONE,
                [TextComponent::text(
                    world.dimension.minecraft_name.to_string(),
                )],
            );
            context.source.send_error(text);
        } else {
            let list_str = all_forced.join(", ");
            let text = if all_forced.len() == 1 {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_FORCELOAD_LIST_SINGLE,
                    translation::java::COMMANDS_FORCELOAD_LIST_SINGLE,
                    [
                        TextComponent::text(world.dimension.minecraft_name.to_string()),
                        TextComponent::text(list_str),
                    ],
                )
            } else {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_FORCELOAD_LIST_MULTIPLE,
                    translation::java::COMMANDS_FORCELOAD_LIST_MULTIPLE,
                    [
                        TextComponent::text(all_forced.len().to_string()),
                        TextComponent::text(world.dimension.minecraft_name.to_string()),
                        TextComponent::text(list_str),
                    ],
                )
            };
            context.source.send_feedback(text, false);
        }

        Ok(all_forced.len() as i32)
    }
}

pub(super) static FORCELOAD_COMMAND: LazyLock<CommandDetachedNode> = LazyLock::new(|| {
    command("forceload", DESCRIPTION)
        .requires(PERMISSION)
        .then(
            literal("add").then(
                argument("from", ColumnPosArgumentType)
                    .executes(EditColumns::Add)
                    .then(argument("to", ColumnPosArgumentType).executes(EditColumns::Add)),
            ),
        )
        .then(
            literal("remove")
                .then(literal("all").executes(ForceloadRemoveAllExecutor))
                .then(
                    argument("from", ColumnPosArgumentType)
                        .executes(EditColumns::Remove)
                        .then(argument("to", ColumnPosArgumentType).executes(EditColumns::Remove)),
                ),
        )
        .then(
            literal("query")
                .executes(ForceloadQueryExecutor)
                .then(argument("pos", ColumnPosArgumentType).executes(ForceloadQueryExecutor)),
        )
        .build()
});

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(FORCELOAD_COMMAND.clone());
}

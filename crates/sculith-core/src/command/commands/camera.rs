use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::LiteralCommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::Player;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

const DESCRIPTION: &str = "Attaches, detaches, or clears Bedrock player cameras.";
const PERMISSION: &str = "minecraft:command.camera";
const PLAYERS: &str = "players";
const ENTITY: &str = "entity";

static NO_BEDROCK_PLAYERS: LiteralCommandErrorType =
    LiteralCommandErrorType::new("Select at least one Bedrock player.");
static CANNOT_ATTACH: LiteralCommandErrorType = LiteralCommandErrorType::new(
    "Could not attach the camera. Select a visible entity in the same world.",
);
static CANNOT_DETACH: LiteralCommandErrorType =
    LiteralCommandErrorType::new("None of the selected Bedrock cameras could be detached.");
static CANNOT_CLEAR: LiteralCommandErrorType =
    LiteralCommandErrorType::new("None of the selected Bedrock cameras could be cleared.");

fn change_cameras(
    context: &CommandContext<'_>,
    action: &str,
    failure: &'static LiteralCommandErrorType,
    update: impl Fn(&Player) -> bool,
) -> CommandExecutorResult {
    let players = EntityArgumentType::get_players(context, PLAYERS)?;
    let mut affected = 0;
    let mut skipped_java = 0;
    let mut rejected = 0;
    for player in players {
        if player.client.bedrock().is_none() {
            skipped_java += 1;
        } else if update(&player) {
            affected += 1;
        } else {
            rejected += 1;
        }
    }

    if affected == 0 {
        let error = if rejected == 0 {
            &NO_BEDROCK_PLAYERS
        } else {
            failure
        };
        return Err(error.create_without_context());
    }

    let audience = if affected == 1 { "player" } else { "players" };
    let mut message = TextComponent::text(format!(
        "{action} the camera for {affected} Bedrock {audience}."
    ));
    if skipped_java != 0 {
        let audience = if skipped_java == 1 {
            "player"
        } else {
            "players"
        };
        message = message.add_child(TextComponent::text(format!(
            " Skipped {skipped_java} Java {audience}."
        )));
    }
    if rejected != 0 {
        let audience = if rejected == 1 { "player" } else { "players" };
        message = message.add_child(TextComponent::text(format!(
            " The camera instruction failed for {rejected} Bedrock {audience}."
        )));
    }
    context.source.send_feedback(message, true);
    Ok(affected)
}

enum CameraAction {
    Attach,
    Detach,
    Clear,
}

impl CommandExecutor for CameraAction {
    fn execute(&self, context: &CommandContext<'_>) -> CommandExecutorResult {
        match self {
            Self::Attach => {
                let target = EntityArgumentType::get_entity(context, ENTITY)?;
                change_cameras(context, "Attached", &CANNOT_ATTACH, |player| {
                    player.attach_bedrock_camera(target.get_entity())
                })
            }
            Self::Detach => change_cameras(
                context,
                "Detached",
                &CANNOT_DETACH,
                Player::detach_bedrock_camera,
            ),
            Self::Clear => change_cameras(
                context,
                "Cleared",
                &CANNOT_CLEAR,
                Player::clear_bedrock_camera,
            ),
        }
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("camera", DESCRIPTION).requires(PERMISSION).then(
            argument(PLAYERS, EntityArgumentType::Players)
                .then(literal("attach_to_entity").then(
                    argument(ENTITY, EntityArgumentType::Entity).executes(CameraAction::Attach),
                ))
                .then(literal("detach_from_entity").executes(CameraAction::Detach))
                .then(literal("clear").executes(CameraAction::Clear)),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::context::command_source::CommandSource;

    #[test]
    fn camera_routes_require_operator_permission_and_a_single_attachment_target() {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();
        register(&mut dispatcher, &registry);
        assert_eq!(
            registry
                .get_permission(PERMISSION)
                .map(|permission| permission.default.clone()),
            Some(PermissionDefault::Op(PermissionLvl::Two))
        );

        let source = CommandSource::dummy();
        for input in [
            "camera @a attach_to_entity @e[type=minecraft:pig,limit=1]",
            "camera @a detach_from_entity",
            "camera @s clear",
        ] {
            let parsed = dispatcher.parse_input(input, &source);
            assert!(parsed.errors.is_empty() && !parsed.reader.can_read_byte());
            assert!(parsed.context.command.is_some());
        }
        let incomplete = dispatcher.parse_input("camera @s attach_to_entity", &source);
        assert!(incomplete.context.command.is_none());
        let multiple = dispatcher.parse_input("camera @a attach_to_entity @e", &source);
        assert!(!multiple.errors.is_empty());
    }
}

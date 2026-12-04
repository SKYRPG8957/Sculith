use std::sync::Arc;

use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::math::position::BlockPos;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::argument_types::coordinates::rotation::RotationArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::player::Player;

const DESCRIPTION: &str = "Sets the spawn point for a player.";
const PERMISSION: &str = "minecraft:command.spawnpoint";

const ERROR_NOT_PLAYER: CommandErrorType<0> = CommandErrorType::new(
    translation::java::PERMISSIONS_REQUIRES_PLAYER,
    translation::java::PERMISSIONS_REQUIRES_PLAYER,
);

enum SpawnpointMode {
    SelfDefault,
    TargetsDefault,
    TargetsPos,
    TargetsPosRotation,
}

struct SpawnpointExecutor(SpawnpointMode);

impl CommandExecutor for SpawnpointExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = match self.0 {
            SpawnpointMode::SelfDefault => {
                let player = context
                    .source
                    .entity
                    .clone()
                    .and_then(|entity| Arc::downcast::<Player>(entity).ok())
                    .ok_or_else(|| ERROR_NOT_PLAYER.create_without_context())?;
                vec![player]
            }
            _ => EntityArgumentType::get_players(context, "targets")?,
        };

        let (pos, (pitch, yaw)) = match self.0 {
            SpawnpointMode::SelfDefault | SpawnpointMode::TargetsDefault => {
                let block_pos = BlockPos::floored_v(context.source.position);
                (block_pos, (0.0, 0.0))
            }
            SpawnpointMode::TargetsPos => {
                let block_pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                (block_pos, (0.0, 0.0))
            }
            SpawnpointMode::TargetsPosRotation => {
                let block_pos = BlockPosArgumentType::get_block_pos(context, "pos")?;
                let rot = RotationArgumentType::get(context, "rotation")?.rotation(&context.source);
                (block_pos, (rot.x, rot.y))
            }
        };

        let world = context.source.world();
        let dimension_name = world.dimension.minecraft_name.to_string();
        let pitch = Player::clamp_respawn_pitch(pitch);

        for target in &targets {
            target.set_respawn_point_in_world(world, pos, yaw, pitch, true);
        }

        let (java_key, bedrock_key, java_targets, bedrock_targets) = match targets.as_slice() {
            [target] => (
                translation::java::COMMANDS_SPAWNPOINT_SUCCESS_SINGLE_NEW,
                translation::bedrock::COMMANDS_SPAWNPOINT_SUCCESS_SINGLE,
                target.gameprofile.name.clone(),
                target.gameprofile.name.clone(),
            ),
            _ => (
                translation::java::COMMANDS_SPAWNPOINT_SUCCESS_MULTIPLE_NEW,
                translation::bedrock::COMMANDS_SPAWNPOINT_SUCCESS_MULTIPLE_SPECIFIC,
                targets.len().to_string(),
                targets
                    .iter()
                    .map(|target| target.gameprofile.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        };
        let [x, y, z] = [pos.0.x, pos.0.y, pos.0.z]
            .map(|coordinate| TextComponent::text(coordinate.to_string()));
        let java_message = sculith_macros::translate_cross!(
            java_key,
            java_key,
            x.clone(),
            y.clone(),
            z.clone(),
            TextComponent::text(yaw.to_string()),
            TextComponent::text(pitch.to_string()),
            TextComponent::text(dimension_name),
            TextComponent::text(java_targets),
        );
        let bedrock_message = sculith_macros::translate_cross!(
            bedrock_key,
            bedrock_key,
            TextComponent::text(bedrock_targets),
            x,
            y,
            z,
        );
        context
            .source
            .send_feedback_editioned(java_message, bedrock_message, true);

        Ok(targets.len() as i32)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("spawnpoint", DESCRIPTION)
            .requires(PERMISSION)
            .executes(SpawnpointExecutor(SpawnpointMode::SelfDefault))
            .then(
                argument("targets", EntityArgumentType::Players)
                    .executes(SpawnpointExecutor(SpawnpointMode::TargetsDefault))
                    .then(
                        argument("pos", BlockPosArgumentType)
                            .executes(SpawnpointExecutor(SpawnpointMode::TargetsPos))
                            .then(
                                argument("rotation", RotationArgumentType).executes(
                                    SpawnpointExecutor(SpawnpointMode::TargetsPosRotation),
                                ),
                            ),
                    ),
            ),
    );
}

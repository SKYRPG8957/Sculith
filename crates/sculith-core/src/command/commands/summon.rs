use crate::command::{CommandSender, context::command_source::CommandSource};
use crate::entity::EntityBase;
use sculith_data::{entity::EntityType, translation};
use sculith_nbt::compound::NbtCompound;
use sculith_util::PermissionLvl;
use sculith_util::difficulty::Difficulty;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use std::sync::Arc;
use uuid::Uuid;

use crate::command::argument_builder::{ArgumentBuilder, argument, command};
use crate::command::argument_types::coordinates::vec3::Vec3ArgumentType;
use crate::command::argument_types::nbt::NbtCompoundArgumentType;
use crate::command::argument_types::resource::{ENTITY_TYPE_ARGUMENT, ResourceArgument};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::entity::mob::spawn::finalize_spawn;
use crate::entity::r#type::{from_type, load_entity, self_and_passengers};
use crate::world::World;

const DESCRIPTION: &str = "Spawns an entity at position.";
const PERMISSION: &str = "minecraft:command.summon";

const ERROR_FAILED_PEACEFUL: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_FAILED_PEACEFUL,
    translation::bedrock::COMMANDS_SUMMON_FAILED,
);
const ERROR_DUPLICATE_UUID: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_FAILED_UUID,
    translation::bedrock::COMMANDS_SUMMON_FAILED,
);
const INVALID_POSITION: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_SUMMON_INVALIDPOSITION,
    translation::bedrock::COMMANDS_SUMMON_OUTOFWORLD,
);

struct SummonExecutor {
    has_pos: bool,
    has_nbt: bool,
}

fn create_summoned_entity(
    entity_type: &'static EntityType,
    pos: Vector3<f64>,
    nbt: Option<&NbtCompound>,
    world: &Arc<World>,
) -> Arc<dyn EntityBase> {
    nbt.map_or_else(
        || from_type(entity_type, pos, world, Uuid::new_v4()),
        |nbt| {
            let entity = load_entity(entity_type, pos, nbt, world);
            entity.get_entity().set_pos(pos);
            entity
        },
    )
}

impl CommandExecutor for SummonExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let entity_type = ResourceArgument::get_summonable_entity_type(context, "entity")?;
        let pos = if self.has_pos {
            Vec3ArgumentType::get_coordinates(context, "pos")?.resolve(&context.source)
        } else {
            context.source.position
        };

        let block_pos = BlockPos::floored_v(pos);
        if !World::is_valid(block_pos) {
            return Err(INVALID_POSITION.create_without_context());
        }

        let world = context.source.world();
        if !world.allows_entity(entity_type) {
            return Err(super::inactive_content("entity", entity_type.resource_name));
        }
        let difficulty = world.level_info.load().difficulty;
        if difficulty == Difficulty::Peaceful && !entity_type.category.is_friendly {
            return Err(ERROR_FAILED_PEACEFUL.create_without_context());
        }

        let nbt = if self.has_nbt {
            Some(NbtCompoundArgumentType::get(context, "nbt")?)
        } else {
            None
        };
        let supplied_identity = nbt.is_some_and(|nbt| nbt.has("UUID") || nbt.has("Passengers"));

        let entity = create_summoned_entity(entity_type, pos, nbt, world);
        let entities = self_and_passengers(&entity);
        if let Some(inactive) = entities
            .iter()
            .map(|e| e.get_entity().entity_type)
            .find(|kind| !world.allows_entity(kind))
        {
            return Err(super::inactive_content("entity", inactive.resource_name));
        }

        // Registration checks generated UUIDs. Validate supplied identities before spawning the group.
        if supplied_identity
            && world.entities.load().iter().any(|existing| {
                entities
                    .iter()
                    .any(|e| e.get_entity().entity_uuid == existing.get_entity().entity_uuid)
            })
        {
            return Err(ERROR_DUPLICATE_UUID.create_without_context());
        }

        let name = entity.get_display_name();
        // Vanilla only finalizes the spawn when no NBT argument was given.
        if !self.has_nbt {
            finalize_spawn(
                &entity,
                world,
                crate::entity::mob::spawn::EntitySpawnReason::Command,
                None,
            );
        }
        for entity in entities {
            if !world.spawn_entity(entity) {
                const FAILED: CommandErrorType<0> = CommandErrorType::new(
                    translation::java::COMMANDS_SUMMON_FAILED,
                    translation::bedrock::COMMANDS_SUMMON_FAILED,
                );
                return Err(FAILED.create_without_context());
            }
        }

        context.source.send_feedback(
            TextComponent::translate_cross(
                translation::java::COMMANDS_SUMMON_SUCCESS,
                translation::bedrock::COMMANDS_SUMMON_SUCCESS,
                [name],
            ),
            true,
        );

        Ok(1)
    }

    fn try_execute_group(
        &self,
        context: &CommandContext,
        sources: &[Arc<CommandSource>],
    ) -> Option<i32> {
        let first = sources.first()?;
        let CommandSender::CommandBlock(block, output_world) = &first.output else {
            return None;
        };
        let kind = ResourceArgument::get_summonable_entity_type(context, "entity").ok()?;
        if kind.id != EntityType::ARROW.id && kind.id != EntityType::SPECTRAL_ARROW.id {
            return None;
        }
        let server = first.server.as_ref()?;
        let world = first.world.as_ref()?;
        let coordinates = self
            .has_pos
            .then(|| Vec3ArgumentType::get_coordinates(context, "pos"))
            .transpose()
            .ok()?;
        let resolve =
            |source: &CommandSource| coordinates.map_or(source.position, |pos| pos.resolve(source));
        let pos = resolve(first);
        if !World::is_valid(BlockPos::floored_v(pos))
            || !world.allows_entity(kind)
            || (world.level_info.load().difficulty == Difficulty::Peaceful && !kind.category.is_friendly)
            || sources.iter().any(|source| {
                !source.command_result_taker.0.is_empty()
                    || !matches!(&source.output, CommandSender::CommandBlock(other, sender_world) if Arc::ptr_eq(block, other) && Arc::ptr_eq(output_world,sender_world))
                    || source.world.as_ref().is_none_or(|other| !Arc::ptr_eq(world, other))
                    || source.server.as_ref().is_none_or(|other| !Arc::ptr_eq(server, other))
                    || resolve(source) != pos
            })
        {
            return None;
        }
        // A block can still notify Bedrock operators with TrackOutput off.
        // Keep feedback, plugin and execute-store side effects interleaved.
        if first.output.should_receive_feedback()
            || (first.output.should_broadcast_console_to_ops()
                && server.level_info.load().game_rules.send_command_feedback
                && server.worlds.load().iter().any(|world| {
                    world
                        .players
                        .load()
                        .iter()
                        .any(|p| p.permission_lvl.load() >= server.basic_config.op_permission_level)
                }))
        {
            return None;
        }
        let nbt = self
            .has_nbt
            .then(|| NbtCompoundArgumentType::get(context, "nbt"))
            .transpose()
            .ok()?;
        if nbt.is_some_and(|data| data.has("Passengers") || data.has("UUID") || data.has("Motion"))
        {
            return None;
        }
        world.try_spawn_arrow_group(server, sources.len(), || {
            let entity = create_summoned_entity(kind, pos, nbt, world);
            if nbt.is_none() {
                finalize_spawn(
                    &entity,
                    world,
                    crate::entity::mob::spawn::EntitySpawnReason::Command,
                    None,
                );
            }
            entity
        })?;
        Some(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("summon", DESCRIPTION).requires(PERMISSION).then(
            argument("entity", ENTITY_TYPE_ARGUMENT.clone())
                .executes(SummonExecutor {
                    has_pos: false,
                    has_nbt: false,
                })
                .then(
                    argument("pos", Vec3ArgumentType::Default)
                        .executes(SummonExecutor {
                            has_pos: true,
                            has_nbt: false,
                        })
                        .then(
                            argument("nbt", NbtCompoundArgumentType).executes(SummonExecutor {
                                has_pos: true,
                                has_nbt: true,
                            }),
                        ),
                ),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::commands::fetchprofile;
    use crate::command::context::command_source::CommandSource;
    use std::sync::Arc;

    #[test]
    fn parse_summon_cat() {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();

        // Register fetchprofile first to ensure its "entity" argument doesn't collide
        fetchprofile::register(&mut dispatcher, &registry);
        register(&mut dispatcher, &registry);

        let source = Arc::new(CommandSource::dummy());
        let result = dispatcher.parse_input("summon cat", &source);
        assert!(result.errors.is_empty());
        let context = result.context.build("summon cat");
        let entity_type = ResourceArgument::get_summonable_entity_type(&context, "entity")
            .expect("Should resolve summonable cat entity type");
        assert_eq!(entity_type.resource_name, "cat");
    }

    #[test]
    fn parse_summon_cat_with_pos_and_nbt() {
        let mut dispatcher = CommandDispatcher::new();
        let registry = PermissionRegistry::default();

        fetchprofile::register(&mut dispatcher, &registry);
        register(&mut dispatcher, &registry);

        let source = Arc::new(CommandSource::dummy());
        let result = dispatcher.parse_input("summon cat ~ ~ ~ {NoAI:1b}", &source);
        assert!(result.errors.is_empty());
        let context = result.context.build("summon cat ~ ~ ~ {NoAI:1b}");
        let entity_type = ResourceArgument::get_summonable_entity_type(&context, "entity")
            .expect("Should resolve summonable cat entity type");
        assert_eq!(entity_type.resource_name, "cat");
        let nbt =
            NbtCompoundArgumentType::get(&context, "nbt").expect("Should resolve NBT argument");
        assert_eq!(nbt.get_byte("NoAI"), Some(1));
    }
}

use sculith_data::tag::{self, Taggable};
use sculith_data::translation;
use sculith_data::{Block, BlockStateId};
use sculith_util::PermissionLvl;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use sculith_world::world::BlockFlags;
use std::ops::ControlFlow;

use crate::command::argument_builder::{
    ArgumentBuilder, RequiredArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::block::{BlockArgumentType, BlockInput};
use crate::command::argument_types::block_predicate::{BlockPredicate, BlockPredicateArgumentType};
use crate::command::argument_types::coordinates::block_pos::BlockPosArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};

const DESCRIPTION: &str = "Fills all or parts of a region with a specific block.";
const PERMISSION: &str = "minecraft:command.fill";

const ERROR_AREA_TOO_LARGE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_FILL_TOOBIG,
    translation::java::COMMANDS_FILL_TOOBIG,
);

const ERROR_FAILED: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FILL_FAILED,
    translation::java::COMMANDS_FILL_FAILED,
);

const STRICT_SKIP_FLAGS: BlockFlags = BlockFlags::from_bits_truncate(
    BlockFlags::UPDATE_KNOWN_SHAPE.bits()
        | BlockFlags::SKIP_DROPS.bits()
        | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK.bits()
        | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK.bits(),
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillMode {
    Replace,
    Outline,
    Hollow,
    Destroy,
    Keep,
}

#[derive(Clone, Copy)]
enum FilterMode {
    None,
    WithFilter,
    KeepAir,
}

fn needs_current_light(block: &Block) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_CROPS)
        || block == &Block::RED_MUSHROOM
        || block == &Block::BROWN_MUSHROOM
        || block == &Block::NETHER_WART
        || block == &Block::SWEET_BERRY_BUSH
}

// Shape updates run during placement. A crop or mushroom bordering a fill
// must see the light from every preceding write when it checks survival.
fn touches_light_sensitive_plant(
    world: &crate::world::World,
    min: Vector3<i32>,
    max: Vector3<i32>,
) -> bool {
    let x0 = min.x.saturating_sub(1);
    let x1 = max.x.saturating_add(1);
    let z0 = min.z.saturating_sub(1);
    let z1 = max.z.saturating_add(1);
    for cz in (z0 >> 4)..=(z1 >> 4) {
        for cx in (x0 >> 4)..=(x1 >> 4) {
            let found = world.level.read_chunk_sync(&Vector2::new(cx, cz), |chunk| {
                chunk
                    .section
                    .for_each_non_air_block_in_local_box(
                        (x0 - cx * 16).max(0) as usize,
                        (x1 - cx * 16).min(15) as usize,
                        min.y.saturating_sub(1),
                        max.y.saturating_add(1),
                        (z0 - cz * 16).max(0) as usize,
                        (z1 - cz * 16).min(15) as usize,
                        |_, _, _, id| {
                            if needs_current_light(Block::from_state_id(id)) {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        },
                    )
                    .is_break()
            });
            if found == Some(true) {
                return true;
            }
        }
    }
    false
}

#[expect(clippy::too_many_lines)]
fn fill_blocks(
    source: &CommandSource,
    from: BlockPos,
    to: BlockPos,
    target: &BlockInput,
    mode: FillMode,
    filter: Option<&BlockPredicate>,
    strict: bool,
) -> Result<i32, CommandSyntaxError> {
    let min_x = from.0.x.min(to.0.x);
    let min_y = from.0.y.min(to.0.y);
    let min_z = from.0.z.min(to.0.z);
    let max_x = from.0.x.max(to.0.x);
    let max_y = from.0.y.max(to.0.y);
    let max_z = from.0.z.max(to.0.z);

    let x_span = i64::from(max_x - min_x + 1);
    let y_span = i64::from(max_y - min_y + 1);
    let z_span = i64::from(max_z - min_z + 1);
    let area = x_span * y_span * z_span;

    let world = source.world().clone();
    let max_block_modifications = {
        let level_info = world.level_info.load();
        level_info.game_rules.max_block_modifications
    };

    if area > max_block_modifications {
        return Err(ERROR_AREA_TOO_LARGE.create_without_context(
            TextComponent::text(max_block_modifications.to_string()),
            TextComponent::text(area.to_string()),
        ));
    }

    let hollow_core = BlockInput::new(&Block::AIR, BlockStateId::AIR, Vec::new(), None);
    let place_flags = BlockFlags::NOTIFY_LISTENERS
        | if strict {
            STRICT_SKIP_FLAGS
        } else {
            BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK
        };

    let mut update_positions: Vec<(BlockPos, BlockStateId)> = Vec::new();
    let mut count = 0;
    let mut lights = Vec::new();
    // Keep destruction, drops, and NBT-sensitive edits on the single-block path.
    let batch = area >= 64
        && mode != FillMode::Destroy
        && target.nbt.is_none()
        && (strict
            || (!needs_current_light(target.block)
                && !touches_light_sensitive_plant(
                    &world,
                    Vector3::new(min_x, min_y, min_z),
                    Vector3::new(max_x, max_y, max_z),
                )));

    for z in min_z..=max_z {
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let pos = BlockPos(Vector3::new(x, y, z));
                if !world.is_in_build_limit(pos) {
                    continue;
                }
                let chunk_pos = Vector2::new(x >> 4, z >> 4);
                if world.level.read_chunk_sync(&chunk_pos, |_| ()).is_none() {
                    continue;
                }

                let old_state_id = world.get_block_state_id(&pos);
                let matches_predicate = match mode {
                    FillMode::Keep => sculith_data::block_properties::is_air(old_state_id),
                    _ => filter
                        .is_none_or(|f| f.test(old_state_id, || world.get_block_entity_nbt(&pos))),
                };
                if !matches_predicate {
                    continue;
                }

                let affected = mode == FillMode::Destroy
                    && world
                        .break_block(&pos, None, BlockFlags::NOTIFY_ALL)
                        .is_some();

                let is_edge = x == min_x
                    || x == max_x
                    || y == min_y
                    || y == max_y
                    || z == min_z
                    || z == max_z;

                let block_to_place = match mode {
                    FillMode::Outline => is_edge.then_some(target),
                    FillMode::Hollow => {
                        if is_edge {
                            Some(target)
                        } else {
                            Some(&hollow_core)
                        }
                    }
                    FillMode::Replace | FillMode::Destroy | FillMode::Keep => Some(target),
                };

                let Some(input) = block_to_place else {
                    if affected {
                        count += 1;
                    }
                    continue;
                };

                if world.place_block_input_with_lighting(
                    &pos,
                    input,
                    place_flags,
                    batch.then_some(&mut lights),
                ) {
                    if !strict {
                        update_positions.push((pos, old_state_id));
                    }
                    count += 1;
                } else if affected {
                    count += 1;
                }
            }
        }
    }

    world
        .level
        .light_engine
        .update_lighting_batch(&world.level, &lights);
    for (pos, old_state_id) in update_positions {
        world.update_neighbours_on_block_set(&pos, old_state_id);
    }

    if count == 0 {
        return Err(ERROR_FAILED.create_without_context());
    }

    world.flush_block_updates();

    source.send_feedback(
        TextComponent::translate_cross(
            translation::java::COMMANDS_FILL_SUCCESS,
            translation::java::COMMANDS_FILL_SUCCESS,
            [TextComponent::text(count.to_string())],
        ),
        true,
    );

    Ok(count)
}

struct FillExecutor {
    mode: FillMode,
    filter_mode: FilterMode,
    strict: bool,
}

impl CommandExecutor for FillExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let from = BlockPosArgumentType::get_loaded_block_pos(context, "from")?;
        let to = BlockPosArgumentType::get_loaded_block_pos(context, "to")?;
        let block = BlockArgumentType::get(context, "block")?;

        let filter = if matches!(self.filter_mode, FilterMode::WithFilter) {
            Some(BlockPredicateArgumentType::get(context, "filter")?)
        } else {
            None
        };

        fill_blocks(
            &context.source,
            from,
            to,
            &block,
            self.mode,
            filter.as_ref(),
            self.strict,
        )
    }
}

fn wrap_with_mode(builder: RequiredArgumentBuilder, has_filter: bool) -> RequiredArgumentBuilder {
    let filter_mode = if has_filter {
        FilterMode::WithFilter
    } else {
        FilterMode::None
    };

    builder
        .executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode,
            strict: false,
        })
        .then(literal("outline").executes(FillExecutor {
            mode: FillMode::Outline,
            filter_mode,
            strict: false,
        }))
        .then(literal("hollow").executes(FillExecutor {
            mode: FillMode::Hollow,
            filter_mode,
            strict: false,
        }))
        .then(literal("destroy").executes(FillExecutor {
            mode: FillMode::Destroy,
            filter_mode,
            strict: false,
        }))
        .then(literal("strict").executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode,
            strict: true,
        }))
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let filter_arg = wrap_with_mode(argument("filter", BlockPredicateArgumentType), true);

    let replace_literal = literal("replace")
        .executes(FillExecutor {
            mode: FillMode::Replace,
            filter_mode: FilterMode::None,
            strict: false,
        })
        .then(filter_arg);

    let keep_literal = literal("keep").executes(FillExecutor {
        mode: FillMode::Keep,
        filter_mode: FilterMode::KeepAir,
        strict: false,
    });

    let block_arg = wrap_with_mode(argument("block", BlockArgumentType), false)
        .then(replace_literal)
        .then(keep_literal);

    dispatcher.register(
        command("fill", DESCRIPTION).requires(PERMISSION).then(
            argument("from", BlockPosArgumentType)
                .then(argument("to", BlockPosArgumentType).then(block_arg)),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn survival_checks_use_live_light_during_a_fill() {
        for block in [
            &Block::RED_MUSHROOM,
            &Block::BROWN_MUSHROOM,
            &Block::WHEAT,
            &Block::PITCHER_CROP,
        ] {
            assert!(needs_current_light(block));
        }
        for block in [&Block::AIR, &Block::STONE, &Block::GLOWSTONE] {
            assert!(!needs_current_light(block));
        }
    }
}

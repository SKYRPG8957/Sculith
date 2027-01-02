use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::coordinates::block_pos::{
    BlockPosArgumentType, NOT_LOADED_ERROR_TYPE, OUT_OF_BOUNDS_ERROR_TYPE,
};
use crate::command::argument_types::resource_key::{BIOME_REGISTRY, ResourceKeyArgument};
use crate::command::argument_types::resource_or_tag::{ResourceOrTag, ResourceOrTagArgument};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::net::java::chunk_data::resend_biomes;
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::math::vector2::Vector2;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use std::sync::Arc;

const DESCRIPTION: &str = "Changes biomes of an area.";
const PERMISSION: &str = "minecraft:command.fillbiome";

const MAX_QUART_CELLS: i64 = 32_768;
const NO_CHANGES: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_FILLBIOME_NO_CHANGES,
    translation::java::COMMANDS_FILLBIOME_NO_CHANGES,
);

static ERROR_TOOBIG: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_FILLBIOME_TOOBIG,
    translation::java::COMMANDS_FILLBIOME_TOOBIG,
);

struct FillBiomeExecutor {
    has_replace: bool,
}

impl CommandExecutor for FillBiomeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let from_pos = BlockPosArgumentType::get_block_pos(context, "from")?;
        let to_pos = BlockPosArgumentType::get_block_pos(context, "to")?;

        let world = context.world();
        if !world.is_in_build_limit(from_pos) || !world.is_in_build_limit(to_pos) {
            return Err(OUT_OF_BOUNDS_ERROR_TYPE.create_without_context());
        }

        let min_x = from_pos.0.x.min(to_pos.0.x);
        let max_x = from_pos.0.x.max(to_pos.0.x);
        let min_y = from_pos.0.y.min(to_pos.0.y);
        let max_y = from_pos.0.y.max(to_pos.0.y);
        let min_z = from_pos.0.z.min(to_pos.0.z);
        let max_z = from_pos.0.z.max(to_pos.0.z);

        let shift = if world.full_vanilla { 0 } else { 2 };
        let span = |lo: i32, hi: i32| i64::from(hi >> shift) - i64::from(lo >> shift) + 1;
        let volume = span(min_x, max_x)
            .saturating_mul(span(min_y, max_y))
            .saturating_mul(span(min_z, max_z));
        let limit = if world.full_vanilla {
            world.level_info.load().game_rules.max_block_modifications
        } else {
            MAX_QUART_CELLS
        };
        if volume > limit {
            return Err(ERROR_TOOBIG.create_without_context(
                TextComponent::text(limit.to_string()),
                TextComponent::text(volume.to_string()),
            ));
        }

        let target_biome = ResourceKeyArgument::get_biome(context, "biome")?;

        let replace_biomes = if self.has_replace {
            Some(context.get_argument::<ResourceOrTag>("filter")?.biome_ids())
        } else {
            None
        };

        // Resolve all columns before the first edit. A missing column must not
        // leave the other half of a full-pack command applied.
        let mut chunks = Vec::new();
        for z in (min_z >> 4)..=(max_z >> 4) {
            for x in (min_x >> 4)..=(max_x >> 4) {
                let pos = Vector2::new(x, z);
                if let Some(chunk) = world.level.read_chunk_sync(&pos, Arc::clone) {
                    chunks.push((pos, chunk));
                } else if world.full_vanilla {
                    return Err(NOT_LOADED_ERROR_TYPE.create_without_context());
                }
            }
        }

        let mut changed_count = 0;
        let mut changed_columns = Vec::new();
        for (pos, chunk) in chunks {
            let local = |x: i32, y: i32, z: i32| {
                [
                    (x - (pos.x << 4)).clamp(0, 15) as usize,
                    (y - world.min_y) as usize,
                    (z - (pos.y << 4)).clamp(0, 15) as usize,
                ]
            };
            let lo = local(min_x, min_y, min_z);
            let hi = local(max_x, max_y, max_z);
            let filter = replace_biomes.as_deref();
            let (count, changed) = if world.full_vanilla {
                let count = chunk.fill_biome_blocks(lo, hi, target_biome.id, filter);
                (count, count != 0)
            } else {
                let mut cells = Vec::new();
                for y in (lo[1] >> 2)..=(hi[1] >> 2) {
                    for z in (lo[2] >> 2)..=(hi[2] >> 2) {
                        for x in (lo[0] >> 2)..=(hi[0] >> 2) {
                            cells.push((x, y, z));
                        }
                    }
                }
                chunk.set_biomes(&cells, target_biome.id, filter)
            };
            changed_count += count;
            if changed {
                resend_biomes(world, &chunk, context.server().content.as_ref());
                changed_columns.push(pos);
            }
        }
        if world.full_vanilla && changed_count == 0 {
            return Err(NO_CHANGES.create_without_context());
        }
        world.refresh_biome_viewers(&changed_columns, true);

        let msg = TextComponent::translate_cross(
            translation::java::COMMANDS_FILLBIOME_SUCCESS_COUNT,
            translation::java::COMMANDS_FILLBIOME_SUCCESS_COUNT,
            [
                TextComponent::text(changed_count.to_string()),
                TextComponent::text(min_x.to_string()),
                TextComponent::text(min_y.to_string()),
                TextComponent::text(min_z.to_string()),
                TextComponent::text(max_x.to_string()),
                TextComponent::text(max_y.to_string()),
                TextComponent::text(max_z.to_string()),
            ],
        );
        context.source.send_feedback(msg, true);

        Ok(i32::try_from(changed_count).unwrap_or(i32::MAX))
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let builder = command("fillbiome", DESCRIPTION).requires(PERMISSION).then(
        argument("from", BlockPosArgumentType).then(
            argument("to", BlockPosArgumentType).then(
                argument("biome", ResourceKeyArgument(BIOME_REGISTRY))
                    .executes(FillBiomeExecutor { has_replace: false })
                    .then(
                        literal("replace").then(
                            argument("filter", ResourceOrTagArgument(BIOME_REGISTRY.clone()))
                                .executes(FillBiomeExecutor { has_replace: true }),
                        ),
                    ),
            ),
        ),
    );

    dispatcher.register(builder);
}

#[cfg(test)]
mod tests {
    use sculith_data::biome::Biome;
    use sculith_world::chunk::ChunkData;
    use std::sync::atomic::Ordering;

    #[test]
    fn fillbiome_marks_real_edits_dirty_and_keeps_matching_no_ops_in_the_count() {
        let chunk = ChunkData::empty(-1, 2);
        let a = Biome::PLAINS.id;
        let b = Biome::ICE_CAVES.id;
        let cells = [(3, 3, 0), (0, 4, 3)];
        for &(x, y, z) in &cells {
            chunk.section.set_relative_biome(x, y, z, a);
        }
        chunk.dirty.store(false, Ordering::Relaxed);
        let initial = chunk.section.terrain_revision();
        assert_eq!(
            chunk.set_biomes(&[(4, 0, 0), (0, usize::MAX, 0), (0, 0, 4)], b, None),
            (0, false)
        );
        assert_eq!(chunk.set_biomes(&cells, b, Some(&[b])), (0, false));
        assert_eq!(chunk.set_biomes(&cells, a, None), (2, false));
        assert!(!chunk.dirty.load(Ordering::Acquire));
        assert_eq!(chunk.section.terrain_revision(), initial);
        assert_eq!(chunk.set_biomes(&cells, b, Some(&[a])), (2, true));
        assert!(chunk.dirty.load(Ordering::Acquire));
        assert_eq!(chunk.section.terrain_revision(), (initial.0, initial.1 + 1));
        assert_eq!(chunk.section.get_noise_biome(0, 3, 3, 0), Some(b));
        assert_eq!(chunk.section.get_noise_biome(1, 0, 0, 3), Some(b));
    }
}

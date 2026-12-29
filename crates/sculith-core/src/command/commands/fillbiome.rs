use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::coordinates::block_pos::{
    BlockPosArgumentType, OUT_OF_BOUNDS_ERROR_TYPE,
};
use crate::command::argument_types::resource_key::{BIOME_REGISTRY, ResourceKeyArgument};
use crate::command::argument_types::resource_or_tag::{ResourceOrTag, ResourceOrTagArgument};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::net::java::chunk_data::resend_biomes;
use rustc_hash::FxHashMap;
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::math::vector2::Vector2;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

const DESCRIPTION: &str = "Changes biomes of an area.";
const PERMISSION: &str = "minecraft:command.fillbiome";

const MAX_BIOME_BLOCKS: i64 = 32768;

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

        let biome_min_x = min_x >> 2;
        let biome_max_x = max_x >> 2;
        let biome_min_y = min_y >> 2;
        let biome_max_y = max_y >> 2;
        let biome_min_z = min_z >> 2;
        let biome_max_z = max_z >> 2;

        let volume = (biome_max_x - biome_min_x + 1) as i64
            * (biome_max_y - biome_min_y + 1) as i64
            * (biome_max_z - biome_min_z + 1) as i64;

        if volume > MAX_BIOME_BLOCKS {
            return Err(ERROR_TOOBIG.create_without_context_args_slice(&[
                TextComponent::text(MAX_BIOME_BLOCKS.to_string()),
                TextComponent::text(volume.to_string()),
            ]));
        }

        let target_biome = ResourceKeyArgument::get_biome(context, "biome")?;

        let replace_biomes = if self.has_replace {
            Some(context.get_argument::<ResourceOrTag>("filter")?.biome_ids())
        } else {
            None
        };

        let mut chunk_modifications: FxHashMap<Vector2<i32>, Vec<(usize, usize, usize)>> =
            FxHashMap::default();
        for y in biome_min_y..=biome_max_y {
            for z in biome_min_z..=biome_max_z {
                for x in biome_min_x..=biome_max_x {
                    let chunk_pos = Vector2::new(x >> 2, z >> 2);
                    let rel_x = (x & 3) as usize;
                    let rel_z = (z & 3) as usize;
                    let rel_y = (y - (world.min_y >> 2)) as usize;
                    chunk_modifications
                        .entry(chunk_pos)
                        .or_default()
                        .push((rel_x, rel_y, rel_z));
                }
            }
        }

        let target_biome_id = target_biome.id;
        let world = context.world().clone();

        let mut changed_count = 0;
        let mut changed_columns = Vec::new();
        for (chunk_pos, mods) in chunk_modifications {
            let result = world.level.read_chunk_sync(&chunk_pos, |chunk| {
                let (count, changed) =
                    chunk.set_biomes(&mods, target_biome_id, replace_biomes.as_deref());
                (count, changed.then(|| chunk.clone()))
            });
            if let Some((count, updated)) = result {
                changed_count += count;
                if let Some(chunk) = updated {
                    resend_biomes(&world, &chunk, context.server().content.as_ref());
                    changed_columns.push(chunk_pos);
                }
            }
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

        // Each sampled cell is counted at most once and volume is capped at 32,768.
        Ok(changed_count as i32)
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

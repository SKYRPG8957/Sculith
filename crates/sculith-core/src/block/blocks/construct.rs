//! Build a mob from a placed head and the matching blocks below it.
use crate::{
    entity::{EntityBase, player::advancement::trigger::AdvancementTrigger},
    world::World,
};
use sculith_data::{Block, BlockStateId, world::WorldEvent};
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;
use std::sync::Arc;

/// The first block is the head. Only one placement may claim it. Gather states
/// before calling plugins and check both the pattern and those states afterwards.
pub(super) fn assemble(
    world: &Arc<World>,
    actor: &Arc<dyn EntityBase>,
    positions: &[BlockPos],
    replacement: Option<(BlockPos, BlockStateId)>,
    validate: impl FnOnce() -> bool,
) -> bool {
    if !world.allows_entity(actor.get_entity().entity_type) {
        return false;
    }
    let Some(states) = positions
        .iter()
        .map(|p| {
            let old = world.get_block_state_id_if_loaded(p)?;
            let new = replacement
                .filter(|(pos, _)| pos == p)
                .map_or(Block::AIR.default_state.id, |(_, next)| next);
            Some((*p, old, new))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let commit = || {
        if !validate()
            || states
                .iter()
                .any(|(pos, old, _)| world.get_block_state_id_if_loaded(pos) != Some(*old))
        {
            return false;
        }
        // Publish no updates while a competing placement can still win.
        for (i, (pos, old, new)) in states.iter().enumerate() {
            if world
                .write_block_state_if(pos, *new, |_, current| current == *old)
                .is_none()
            {
                for (at, was, now) in states[..i].iter().rev() {
                    let _ = world.write_block_state_if(at, *was, |_, current| current == *now);
                }
                return false;
            }
        }
        for (pos, old, new) in &states {
            world.on_block_state_set(
                pos,
                *old,
                *new,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::SKIP_DROPS,
            );
            world.sync_world_event(
                WorldEvent::ParticlesDestroyBlock,
                *pos,
                i32::from(old.as_u16()),
            );
        }
        true
    };
    if !world.spawn_entity_with_init(actor.clone(), commit, EntityBase::init_data_tracker) {
        return false;
    }
    for pos in positions {
        world.update_neighbors(pos, None);
    }
    true
}

pub(super) fn award(world: &World, actor: &dyn EntityBase, name: &str, reach: f64) {
    let area = actor.get_entity().bounding_box.load().expand_all(reach);
    for player in world.get_players_at_box(&area) {
        player.trigger_advancement(AdvancementTrigger::SummonedEntity {
            entity_type: name.to_owned(),
        });
    }
}

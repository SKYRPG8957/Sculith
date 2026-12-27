use std::sync::{Arc, atomic::Ordering::Relaxed};

use sculith_data::Block;
use sculith_util::math::position::BlockPos;
use sculith_world::world::BlockFlags;

use super::FireballEntity;
use crate::{
    block::blocks::fire::{FireBlockBase, fire::FireBlock},
    entity::{
        EntityBase,
        projectile::{may_interact, small_fireball::SmallFireballEntity},
    },
    plugin::api::events::{
        block::block_ignite::BlockIgniteEvent,
        entity::entity_combust_by_entity::EntityCombustByEntityEvent,
    },
    world::World,
};

impl SmallFireballEntity {
    pub(in crate::entity::projectile) fn ignite_victim(
        &self,
        world: &Arc<World>,
        victim: &dyn EntityBase,
    ) -> Option<(i32, i32)> {
        let target = victim.get_entity();
        if target.is_fire_immune() {
            return None;
        }
        let mut duration = 5.0;
        if let Some(server) = world.server.upgrade()
            && let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
                EntityCombustByEntityEvent::new(
                    target.entity_id,
                    self.get_entity().entity_id,
                    duration,
                )
            })
        {
            if event.cancelled || !event.duration.is_finite() || event.duration <= 0.0 {
                return None;
            }
            duration = event.duration;
        }
        if !victim.can_interact_with_level()
            || !Arc::ptr_eq(world, &target.world.load())
            || !live(self, world)
        {
            return None;
        }
        let before = target.fire_ticks.load(Relaxed);
        victim.set_on_fire_for(duration);
        let after = target.fire_ticks.load(Relaxed);
        (before != after).then_some((before, after))
    }

    pub(in crate::entity::projectile) fn ignite_contact(&self, world: &Arc<World>, pos: BlockPos) {
        place_fire(self, world, pos, false);
    }
}

impl FireballEntity {
    pub(crate) fn permits_terrain(&self, world: &Arc<World>) -> bool {
        live(self, world) && world.level_info.load().game_rules.mob_griefing
    }

    pub(crate) fn ignite_explosion(
        &self,
        world: &Arc<World>,
        positions: impl IntoIterator<Item = BlockPos>,
        mut spark: impl FnMut() -> bool,
    ) {
        for pos in positions {
            if spark() {
                place_fire(self, world, pos, true);
            }
        }
    }
}

fn live(shot: &dyn EntityBase, world: &Arc<World>) -> bool {
    let actor = shot.get_entity();
    !actor.is_removed()
        && Arc::ptr_eq(world, &actor.world.load())
        && world.allows_entity(actor.entity_type)
}

fn place_fire(shot: &dyn EntityBase, world: &Arc<World>, pos: BlockPos, blast: bool) {
    let Some(owner) = shot.get_projectile_owner() else {
        return;
    };
    let shooter = owner.uuid();
    let Some(empty) = world
        .get_block_state_id_if_loaded(&pos)
        .filter(|id| id.to_state().is_air())
    else {
        return;
    };
    let Some(base) = world.get_block_state_id_if_loaded(&pos.down()) else {
        return;
    };
    let allowed = || {
        if !live(shot, world) || shooter != owner.uuid() {
            return false;
        }
        let griefing = world.level_info.load().game_rules.mob_griefing;
        if blast {
            return griefing && base.to_state().is_solid_render();
        }
        // Keep dispenser shots ownerless. Losing a mob owner must not turn off protection.
        (griefing || shooter.is_none() || owner.get_player(world).is_some())
            && may_interact(shot, world, &pos)
            && FireBlockBase::can_place_at(world, &pos)
    };
    if !allowed() {
        return;
    }
    let soul = FireBlockBase::is_soul_fire(world, &pos);
    let fire = if soul {
        &Block::SOUL_FIRE
    } else {
        &Block::FIRE
    };
    if let Some(server) = world.server.upgrade()
        && let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
            BlockIgniteEvent::new(pos, fire, owner.get_player(world))
        })
        && (event.cancelled
            || world.get_block_state_id_if_loaded(&pos.down()) != Some(base)
            || !allowed())
    {
        return;
    }
    let state = if soul {
        fire.default_state.id
    } else {
        FireBlock.get_state_for_position(world, fire, &pos)
    };
    let _ = world.set_block_state_if(&pos, state, BlockFlags::NOTIFY_ALL, |current| {
        current == empty
    });
}

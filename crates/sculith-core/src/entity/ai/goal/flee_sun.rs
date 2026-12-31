use super::{Controls, Goal, GoalReach};
use crate::entity::ai::pathfinder::NavigatorGoal;
use crate::entity::mob::Mob;
use crate::entity::mob::sun_burn;
use rand::RngExt;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;

pub struct FleeSunGoal {
    speed_modifier: f64,
    wanted: Option<Vector3<f64>>,
}

impl FleeSunGoal {
    #[must_use]
    pub const fn new(speed_modifier: f64) -> Self {
        Self {
            speed_modifier,
            wanted: None,
        }
    }

    /// Only inspect loaded terrain. Both feet and head must fit under the roof.
    fn has_cover(world: &crate::world::World, pos: &BlockPos) -> bool {
        let clear = |at: &BlockPos| {
            world
                .get_block_state_if_loaded(at)
                .is_some_and(|state| state.get_block_collision_shapes_at(at).next().is_none())
        };
        world
            .get_block_state_if_loaded(&pos.down())
            .is_some_and(sculith_data::BlockState::is_solid)
            && clear(pos)
            && clear(&pos.up())
            && !world.can_see_sky(&pos.up())
    }

    pub(crate) fn find_shelter(&mut self, mob: &dyn Mob) -> bool {
        let current = mob.get_entity().block_pos.load();
        let world = mob.get_entity().world.load();
        let mut rng = mob.get_random();
        self.wanted = None;
        for attempt in 0..10 {
            // Try level ground as well as changes in elevation.
            let dy = if attempt % 2 == 0 {
                0
            } else {
                rng.random_range(-3..=3)
            };
            let pos = BlockPos::new(
                current.0.x + rng.random_range(-10..=10),
                current.0.y + dy,
                current.0.z + rng.random_range(-10..=10),
            );
            if Self::has_cover(&world, &pos) {
                self.wanted = Some(Vector3::new(
                    f64::from(pos.0.x) + 0.5,
                    f64::from(pos.0.y),
                    f64::from(pos.0.z) + 0.5,
                ));
                return true;
            }
        }
        false
    }
}

impl Goal for FleeSunGoal {
    fn tick_reach(&self, _mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        Some(GoalReach {
            speed: self.speed_modifier,
            ..GoalReach::default()
        })
    }

    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let entity = mob.get_entity();
        if !entity.is_on_fire() || mob.get_mob_entity().get_target().is_some() {
            return false;
        }
        let world = entity.world.load();
        world.is_bright_outside()
            && world.can_see_sky(&entity.block_pos.load())
            && !sun_burn::is_protected(mob)
            && self.find_shelter(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        !mob.is_navigator_idle()
    }

    fn start(&mut self, mob: &dyn Mob) {
        if let Some(target) = self.wanted.take() {
            mob.get_mob_entity()
                .steered()
                .navigator()
                .set_progress(NavigatorGoal::new(
                    mob.get_entity().pos.load(),
                    target,
                    self.speed_modifier,
                ));
        }
    }

    fn controls(&self) -> Controls {
        Controls::MOVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity,
        ai::{goal::restrict_sun::RestrictSunGoal, test_support::world},
        mob::skeleton::SkeletonEntityBase,
    };
    use sculith_data::{
        Block, data_component_impl::EquipmentSlot, entity::EntityType, item::Item,
        item_stack::ItemStack,
    };
    use sculith_util::math::vector2::Vector2;
    use sculith_world::{
        chunk::{ChunkData, ChunkLight, format::LightContainer},
        world::BlockFlags,
    };

    #[tokio::test]
    async fn shelter_requires_loaded_ground_and_headroom() -> Result<(), Box<dyn std::error::Error>>
    {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = BlockPos::new(3, 64, 2);
        assert!(!FleeSunGoal::has_cover(&world, &pos));
        assert!(world.level.loaded_chunks.is_empty());
        let chunk = ChunkData::empty_sync(0, 0);
        let count = chunk.section.count;
        *chunk.light_engine.lock().map_err(|_| "lighting")? = ChunkLight {
            sky_light: vec![LightContainer::new_empty(15); count].into_boxed_slice(),
            block_light: vec![LightContainer::new_empty(0); count].into_boxed_slice(),
        };
        world.level.loaded_chunks.insert(Vector2::new(0, 0), chunk);
        let put = |p: &BlockPos| {
            world.set_block_state(
                p,
                Block::STONE.default_state.id,
                BlockFlags::SKIP_BLOCK_ADDED_CALLBACK | BlockFlags::UPDATE_KNOWN_SHAPE,
            )
        };
        put(&pos.down());
        assert!(!FleeSunGoal::has_cover(&world, &pos));
        put(&pos.up().up());
        assert!(FleeSunGoal::has_cover(&world, &pos));
        put(&pos.up());
        assert!(!FleeSunGoal::has_cover(&world, &pos));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn helmet_ends_daytime_route_restriction() -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world.set_time_of_day(6000);
        let skeleton = SkeletonEntityBase::new(Entity::new(
            world.clone(),
            Vector3::new(3.5, 64.0, 3.5),
            &EntityType::SKELETON,
        ));
        let mut restrict = RestrictSunGoal::new();
        let avoids_sun = || {
            skeleton
                .get_mob_entity()
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ground_navigation()
                .is_some_and(|nav| nav.avoid_sun)
        };
        assert!(restrict.can_start(&*skeleton));
        restrict.start(&*skeleton);
        assert!(avoids_sun());
        skeleton
            .get_mob_entity()
            .set_item_slot(&EquipmentSlot::HEAD, ItemStack::new(1, &Item::IRON_HELMET));
        assert!(!restrict.should_continue(&*skeleton));
        restrict.stop(&*skeleton);
        assert!(!avoids_sun());
        world.level.shutdown().await;
        Ok(())
    }
}

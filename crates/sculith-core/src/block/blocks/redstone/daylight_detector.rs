use std::sync::Arc;

use crate::block::entities::daylight_detector::DaylightDetectorBlockEntity;
use sculith_data::game_event::GameEvent;
use sculith_macros::sculith_block;
use sculith_util::math::{cos, position::BlockPos};
use sculith_world::world::BlockFlags;

use crate::block::{
    BlockActionResult, BlockBehaviour, BrokenArgs, EmitsRedstonePowerArgs, GetRedstonePowerArgs,
    NormalUseArgs, PlacedArgs,
};
use crate::world::World;

type DaylightDetectorProperties = sculith_data::block_properties::DaylightDetectorLikeProperties;

#[sculith_block("minecraft:daylight_detector")]
pub struct DaylightDetectorBlock;

impl BlockBehaviour for DaylightDetectorBlock {
    fn placed(&self, args: PlacedArgs<'_>) {
        args.world
            .add_block_entity(Arc::new(DaylightDetectorBlockEntity::new(*args.position)));
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        args.world.remove_block_entity(args.position);
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        let player_abilities = args
            .player
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !player_abilities.allow_modify_world {
            return BlockActionResult::Pass;
        }

        let state = args.world.get_block_state(args.position);
        let mut props = DaylightDetectorProperties::from_state_id(state.id);
        props.inverted = !props.inverted;

        let new_state = props.to_state_id(args.block);
        args.world
            .set_block_state(args.position, new_state, BlockFlags::NOTIFY_LISTENERS);
        args.world.emit_game_event(
            GameEvent::BlockChange.name(),
            args.position.to_centered_f64(),
        );

        Self::update_signal_strength(args.world, args.position);

        BlockActionResult::Success
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        let props = DaylightDetectorProperties::from_state_id(args.state.id);
        props.power
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }
}

impl DaylightDetectorBlock {
    #[must_use]
    pub fn calculate_signal_strength(
        effective_sky_brightness: i32,
        sun_angle_radians: f32,
        is_inverted: bool,
    ) -> u8 {
        let mut target = effective_sky_brightness;
        let mut sun_angle = sun_angle_radians;
        if is_inverted {
            target = 15 - target;
        } else if target > 0 {
            let offset = if sun_angle < std::f32::consts::PI {
                0.0
            } else {
                std::f32::consts::PI * 2.0
            };
            sun_angle += (offset - sun_angle) * 0.2;
            target = ((target as f32 * cos(sun_angle)) + 0.5).floor() as i32;
        }

        target.clamp(0, 15) as u8
    }

    pub fn update_signal_strength(world: &Arc<World>, block_pos: &BlockPos) {
        let (block, state) = world.get_block_and_state(block_pos);
        let mut props = DaylightDetectorProperties::from_state_id(state.id);

        let target = Self::calculate_signal_strength(
            world.get_effective_sky_brightness(block_pos),
            world.get_sun_angle(block_pos),
            props.inverted,
        );

        if props.power != target {
            props.power = target;
            let new_state = props.to_state_id(block);
            world.set_block_state(block_pos, new_state, BlockFlags::NOTIFY_ALL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DaylightDetectorBlock;
    use crate::world::calculate_celestial_angle;

    #[tokio::test]
    async fn placed_detector_receives_noon_sun_and_recovers_after_shade()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::DaylightDetectorProperties;
        use sculith_data::Block;
        use sculith_util::math::position::BlockPos;
        use sculith_world::chunk::{ChunkData, ChunkLight, format::LightContainer};
        use sculith_world::world::BlockFlags;

        let dir = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&dir);
        world.set_time_of_day(6000);
        let pos = BlockPos::new(8, 64, 8);
        let chunk = ChunkData::empty_sync(0, 0);
        // Empty test chunks normally have no stored light sections and return 15
        // for every sky query. Allocate real sections so a roof can cast a shadow.
        let count = chunk.section.count;
        *chunk.light_engine.lock().map_err(|_| "chunk light lock")? = ChunkLight {
            sky_light: vec![LightContainer::new_empty(15); count].into_boxed_slice(),
            block_light: vec![LightContainer::new_empty(0); count].into_boxed_slice(),
        };
        world
            .level
            .loaded_chunks
            .insert(pos.chunk_position(), chunk);

        let flags = BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&pos, Block::DAYLIGHT_DETECTOR.default_state.id, flags);
        let read = || {
            DaylightDetectorBlock::update_signal_strength(&world, &pos);
            DaylightDetectorProperties::from_state_id(world.get_block_state_id(&pos)).power
        };
        assert_eq!(world.get_sky_darken(), 0);
        assert_eq!(read(), 15);
        assert_eq!(world.get_sky_light_level(&pos.down()), 14);
        world.set_block_state(&pos.up(), Block::STONE.default_state.id, flags);
        assert_eq!(read(), 14);
        world.set_block_state(&pos.up(), Block::AIR.default_state.id, flags);
        assert_eq!(read(), 15);
        assert_eq!(world.get_sky_light_level(&pos.down()), 14);
        world.set_block_state(&pos, Block::AIR.default_state.id, flags);
        assert_eq!(world.get_sky_light_level(&pos.down()), 15);

        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn daylight_detector_matches_vanilla_day_cycle_and_shade() {
        // Outputs from vanilla 26.3 DaylightDetectorBlock.updateSignalStrength.
        for (time, sky_brightness, normal, inverted) in [
            (0, 15, 7, 0),
            (6000, 15, 15, 0),
            (12000, 15, 7, 0),
            (18000, 4, 0, 11),
            (6000, 0, 0, 15),
            (6000, 5, 5, 10),
            (6000, 10, 10, 5),
        ] {
            let angle = calculate_celestial_angle(time) * 360.0 * (std::f32::consts::PI / 180.0);
            for (is_inverted, expected) in [(false, normal), (true, inverted)] {
                assert_eq!(
                    DaylightDetectorBlock::calculate_signal_strength(
                        sky_brightness,
                        angle,
                        is_inverted,
                    ),
                    expected,
                    "time={time}, sky={sky_brightness}, inverted={is_inverted}",
                );
            }
        }
    }

    #[test]
    fn daylight_detector_matches_vanilla_cosine_rounding_boundaries() {
        // Vanilla's Mth.cos lookup changes the rounding boundary on both sides of noon.
        for (time, sky_brightness, expected) in [
            (2446, 15, 12),
            (2447, 15, 12),
            (2448, 15, 13),
            (7821, 13, 13),
            (7822, 13, 13),
            (7823, 13, 12),
        ] {
            let angle = calculate_celestial_angle(time) * 360.0 * (std::f32::consts::PI / 180.0);
            assert_eq!(
                DaylightDetectorBlock::calculate_signal_strength(sky_brightness, angle, false),
                expected,
                "time={time}, sky={sky_brightness}",
            );
        }
    }
}

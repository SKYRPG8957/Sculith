use std::sync::atomic::Ordering::Acquire;

use sculith_data::{
    Block, BlockDirection,
    game_event::GameEvent,
    tag::{self, Taggable},
};
use sculith_util::math::{
    boundingbox::BoundingBox,
    position::{BlockPos, chunk_section_from_pos},
    vector2::Vector2,
    vector3::Vector3,
};
use sculith_util::shard_map::TryResult;
use sculith_world::generation::section_coords::section_to_block;

use super::{World, entity_islands};
use crate::block::entities::{
    BlockEntity, sculk_sensor::sensor_listener, sculk_shrieker::SculkShriekerBlockEntity,
};
use crate::entity::{EntityBase, player::Player};

pub struct GameEventContext<'a> {
    pub source_entity: Option<&'a dyn EntityBase>,
}

pub trait GameEventListener {
    fn listener_position(&self) -> Vector3<f64>;

    fn listener_radius(&self) -> i32;

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        source_position: Vector3<f64>,
    ) -> bool;
}

/// Common source rules. The listener chooses which events it hears.
pub(crate) fn vibration_source_allowed(event: GameEvent, context: &GameEventContext<'_>) -> bool {
    let Some(source) = context.source_entity else {
        return true;
    };
    let ignored_while_sneaking = tag::GameEvent::MINECRAFT_IGNORE_VIBRATIONS_SNEAKING
        .0
        .contains(&event.name());
    !source.is_spectator()
        && (!source.is_stepping_carefully() || !ignored_while_sneaking)
        && !source.dampens_vibrations()
}

pub(crate) fn vibration_occluded(
    world: &World,
    origin: Vector3<f64>,
    destination: Vector3<f64>,
) -> bool {
    let from = BlockPos::floored_v(origin).to_centered_f64();
    let to = BlockPos::floored_v(destination).to_centered_f64();
    BlockDirection::all().iter().all(|direction| {
        let nudged_source = from + direction.to_offset().to_f64() * f64::from(1.0e-5f32);
        sculith_world::clip::traverse_blocks(nudged_source, to, |pos| {
            world
                .get_block(pos)
                .has_tag(&tag::Block::MINECRAFT_OCCLUDES_VIBRATION_SIGNALS)
                .then_some(())
        })
        .is_some()
    })
}

fn notified_sections(center: BlockPos, radius: i32) -> (Vector3<i32>, Vector3<i32>) {
    (
        chunk_section_from_pos(&center.offset(Vector3::new(-radius, -radius, -radius))),
        chunk_section_from_pos(&center.offset(Vector3::new(radius, radius, radius))),
    )
}

/// The chunk sections whose listeners an event at `position` can notify.
#[must_use]
pub fn notified_area(position: Vector3<f64>, radius: i32) -> BoundingBox {
    let (section_min, section_max) = notified_sections(BlockPos::floored_v(position), radius);
    let block_min = |section: i32| f64::from(section_to_block(section));
    BoundingBox::new(
        Vector3::new(
            block_min(section_min.x),
            block_min(section_min.y),
            block_min(section_min.z),
        ),
        Vector3::new(
            block_min(section_max.x + 1),
            block_min(section_max.y + 1),
            block_min(section_max.z + 1),
        ),
    )
}

// The longest sensor range is 16 blocks, including across chunk boundaries.
fn sensor_chunks(center: BlockPos) -> impl Iterator<Item = Vector2<i32>> {
    let chunk = center.chunk_position();
    (-1..=1).flat_map(move |x| (-1..=1).map(move |z| Vector2::new(chunk.x + x, chunk.y + z)))
}

fn vibration_listener(entity: &dyn BlockEntity, click: bool) -> Option<&dyn GameEventListener> {
    if click {
        let shrieker = entity.as_any().downcast_ref::<SculkShriekerBlockEntity>()?;
        Some(shrieker)
    } else {
        sensor_listener(entity)
    }
}

fn listener_in_range(
    center: &BlockPos,
    pos: &BlockPos,
    entity: &dyn BlockEntity,
    click: bool,
) -> bool {
    if center.0.y.abs_diff(pos.0.y) > 16 {
        return false;
    }
    let distance = center.squared_distance(pos);
    distance <= 16 * 16
        && vibration_listener(entity, click).is_some_and(|listener| {
            let radius = listener.listener_radius();
            distance <= radius * radius
        })
}

impl World {
    pub(crate) fn emit_player_block_event(
        &self,
        event: GameEvent,
        pos: BlockPos,
        block: &Block,
        player: &Player,
    ) {
        // For a break the affected state has already been removed from the world.
        if !block.has_tag(&tag::Block::MINECRAFT_DAMPENS_VIBRATIONS) {
            self.emit_game_event_with_context(
                event.name(),
                pos.to_centered_f64(),
                &GameEventContext {
                    source_entity: Some(player),
                },
            );
        }
    }

    /// Regional commits may elide a game event only if no sensor could hear it.
    pub(crate) fn sensor_may_hear(&self, center: BlockPos) -> bool {
        if self.live_sensor_count.load(Acquire) == 0 {
            return false;
        }
        sensor_chunks(center).any(|chunk| {
            let shard = self.block_entities.try_get(&chunk);
            match shard {
                TryResult::Present(entries) => entries
                    .iter()
                    .any(|(pos, entity)| listener_in_range(&center, pos, entity.as_ref(), false)),
                TryResult::Absent => false,
                TryResult::Locked => true,
            }
        })
    }

    fn post_sensor_event(
        &self,
        event: GameEvent,
        position: Vector3<f64>,
        context: &GameEventContext<'_>,
    ) {
        // A click is a zero-frequency signal for shriekers alone. Never relay it to
        // another sensor. Ordinary movement keeps the no-sensors fast path.
        let click = matches!(event, GameEvent::SculkSensorTendrilsClicking);
        if (!click
            && (self.live_sensor_count.load(Acquire) == 0 || event.vibration_frequency() == 0))
            || (click && context.source_entity.is_none())
        {
            return;
        }
        let center = BlockPos::floored_v(position);
        let mut receivers = Vec::new();
        for chunk in sensor_chunks(center) {
            if let Some(entries) = self.block_entities.get(&chunk) {
                for (pos, entity) in entries.iter() {
                    if listener_in_range(&center, pos, entity.as_ref(), click) {
                        receivers.push(entity.clone());
                    }
                }
            }
        }
        // Calibration and wool occlusion read terrain. Release the block entity shards first.
        for entity in receivers {
            if let Some(listener) = vibration_listener(entity.as_ref(), click) {
                listener.handle_game_event(self, event, context, position);
            }
        }
    }

    pub(super) fn post_game_event(
        &self,
        event: GameEvent,
        position: Vector3<f64>,
        context: &GameEventContext<'_>,
    ) {
        self.post_sensor_event(event, position, context);
        let radius = event.notification_radius();
        let center = BlockPos::floored_v(position);
        let (section_min, section_max) = notified_sections(center, radius);
        let area = notified_area(position, radius);
        for entity in self.entity_index.listeners(self.entities.load_full(), area) {
            let Some(mob) = entity.get_mob() else {
                continue;
            };
            if !self
                .level
                .is_chunk_loaded(&entity.get_entity().chunk_pos.load())
            {
                continue;
            }
            mob.for_each_game_event_listener(&mut |listener| {
                let listener_block = BlockPos::floored_v(listener.listener_position());
                let section = chunk_section_from_pos(&listener_block);
                let listener_radius = listener.listener_radius();
                if section.x < section_min.x
                    || section.y < section_min.y
                    || section.z < section_min.z
                    || section.x > section_max.x
                    || section.y > section_max.y
                    || section.z > section_max.z
                    || listener_block.squared_distance(&center) > listener_radius * listener_radius
                {
                    return;
                }
                entity_islands::check_reached(entity.get_entity().entity_id);
                listener.handle_game_event(self, event, context, position);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        block::entities::{
            calibrated_sculk_sensor::CalibratedSculkSensorBlockEntity,
            sculk_sensor::SculkSensorBlockEntity,
        },
        entity::ai::test_support::world,
        world::WorldPortal,
    };
    use sculith_world::{chunk::ChunkData, world::WorldPortalExt};

    #[tokio::test]
    async fn sensor_count_tracks_live_slots_across_worlds_and_chunk_eviction()
    -> Result<(), Box<dyn std::error::Error>> {
        let first_root = tempfile::tempdir()?;
        let second_root = tempfile::tempdir()?;
        let first = world(&first_root);
        let second = world(&second_root);
        let pos = BlockPos::new(2, 64, 6);
        let chunk_pos = pos.chunk_position();
        let chunk = ChunkData::empty_sync(0, 0);
        first.level.loaded_chunks.insert(chunk_pos, chunk.clone());
        first.add_block_entity(Arc::new(SculkSensorBlockEntity::new(pos)));
        assert_eq!(first.live_sensor_count.load(Acquire), 1);
        assert!(first.sensor_may_hear(pos));
        assert!(!first.sensor_may_hear(pos.add(12, 0, 0)));

        // A shard writer would force the regional path to yield if it had to look.
        let writer = second.block_entities.entry(chunk_pos).or_default();
        assert!(!second.sensor_may_hear(pos));
        drop(writer);

        let old = first.get_block_entity(&pos).ok_or("missing sensor")?;
        first.add_block_entity(Arc::new(CalibratedSculkSensorBlockEntity::new(pos)));
        assert_eq!(first.live_sensor_count.load(Acquire), 1);
        assert!(first.sensor_may_hear(pos.add(12, 0, 0)));

        WorldPortal(first.clone()).save_evicted_block_entities(chunk_pos, &chunk);
        assert_eq!(first.live_sensor_count.load(Acquire), 0);
        assert!(!first.sensor_may_hear(pos));
        first.migrate_pending_block_entities(chunk_pos);
        assert_eq!(first.live_sensor_count.load(Acquire), 1);
        assert!(first.sensor_may_hear(pos.add(12, 0, 0)));
        first.remove_block_entity(&pos);
        first.remove_block_entity(&pos);
        assert_eq!(first.live_sensor_count.load(Acquire), 0);
        assert!(first.get_block_entity(&pos).is_none());

        first.add_block_entity(old);
        assert_eq!(first.live_sensor_count.load(Acquire), 1);
        let weak = Arc::downgrade(&first);
        first.level.shutdown().await;
        drop(first);
        assert!(weak.upgrade().is_none());
        assert_eq!(second.live_sensor_count.load(Acquire), 0);
        second.level.shutdown().await;
        Ok(())
    }
}

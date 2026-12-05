use std::sync::atomic::Ordering;

use sculith_data::{BlockDirection, block_properties::HorizontalFacing, fluid::Fluid};
use sculith_nbt::tag::NbtTag;
use sculith_util::math::position::BlockPos;

use super::{CHUNK_WIDTH, ChunkData, format::MAX_PUMP_SECTIONS};
use crate::tick::{ScheduledTick, TickPriority};

pub(super) const DATA_KEY: &str = "sculith:deferred_fluid_edges_v1";
const WIDTH: i32 = CHUNK_WIDTH as i32;
const FACE_STRIDE: i32 = (MAX_PUMP_SECTIONS * CHUNK_WIDTH * CHUNK_WIDTH) as i32;

const fn face_index(side: HorizontalFacing) -> i32 {
    match side {
        HorizontalFacing::North => 0,
        HorizontalFacing::South => 1,
        HorizontalFacing::West => 2,
        HorizontalFacing::East => 3,
    }
}

const fn face_position(side: HorizontalFacing, along: i32) -> (i32, i32) {
    match side {
        HorizontalFacing::North => (along, 0),
        HorizontalFacing::South => (along, WIDTH - 1),
        HorizontalFacing::West => (0, along),
        HorizontalFacing::East => (WIDTH - 1, along),
    }
}

impl ChunkData {
    fn deferred_fluid_height(&self) -> i32 {
        (self.section.count.min(MAX_PUMP_SECTIONS) * CHUNK_WIDTH) as i32
    }

    fn deferred_fluid_edge_capacity(&self) -> usize {
        (4 * WIDTH * self.deferred_fluid_height()) as usize
    }

    fn deferred_fluid_cell(&self, source: BlockPos, side: BlockDirection) -> Option<i32> {
        let side = side.to_horizontal_facing()?;
        let (at, relative) = source.chunk_and_chunk_relative_position();
        let y = relative.y.checked_sub(self.section.min_y)?;
        if (at.x, at.y) != (self.x, self.z) || !(0..self.deferred_fluid_height()).contains(&y) {
            return None;
        }
        let along = match side {
            HorizontalFacing::North | HorizontalFacing::South => relative.x,
            HorizontalFacing::West | HorizontalFacing::East => relative.z,
        };
        if (relative.x, relative.z) != face_position(side, along) {
            return None;
        }
        Some(face_index(side) * FACE_STRIDE + y * WIDTH + along)
    }

    pub(crate) fn defer_fluid_edge(
        &self,
        source: BlockPos,
        side: BlockDirection,
        fluid: &'static Fluid,
    ) -> bool {
        let Some(cell) = self.deferred_fluid_cell(source, side) else {
            return false;
        };
        let family = if fluid.matches_type(&Fluid::WATER) {
            0
        } else if fluid.matches_type(&Fluid::LAVA) {
            1
        } else {
            return false;
        };
        let entry = cell * 2 + family;
        let mut data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let NbtTag::IntArray(edges) = data
            .child_tags
            .entry(DATA_KEY.into())
            .or_insert_with(|| NbtTag::IntArray(Vec::new()))
        else {
            return false;
        };
        let capacity = self.deferred_fluid_edge_capacity();
        if edges.len() > capacity {
            return false;
        }
        // Sorted by face cell, with one current fluid family per cell and direction.
        match edges.binary_search_by_key(&cell, |edge| edge / 2) {
            Ok(index) if edges[index] == entry => return true,
            Ok(index) => edges[index] = entry,
            Err(index) if edges.len() < capacity => edges.insert(index, entry),
            Err(_) => return false,
        }
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    pub(crate) fn resume_fluid_edges(
        &self,
        side: BlockDirection,
        next_order: impl Fn() -> u64,
    ) -> bool {
        let Some(side) = side.to_horizontal_facing() else {
            return false;
        };
        let Some(origin_x) = self.x.checked_mul(WIDTH) else {
            return false;
        };
        let Some(origin_z) = self.z.checked_mul(WIDTH) else {
            return false;
        };
        let mut data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(NbtTag::IntArray(edges)) = data.child_tags.get_mut(DATA_KEY) else {
            return false;
        };
        if edges.len() > self.deferred_fluid_edge_capacity() {
            return false;
        }
        let start = face_index(side) * FACE_STRIDE;
        let face_cells = start..start + WIDTH * self.deferred_fluid_height();
        let mut resumed = false;
        edges.retain(|&entry| {
            let cell = entry / 2;
            if entry < 0 || !face_cells.contains(&cell) {
                return true;
            }
            let local = cell - start;
            let (x, z) = face_position(side, local % WIDTH);
            let Some(y) = self.section.min_y.checked_add(local / WIDTH) else {
                return true;
            };
            let (fluid, still) = if entry % 2 == 0 {
                (&Fluid::FLOWING_WATER, &Fluid::WATER)
            } else {
                (&Fluid::FLOWING_LAVA, &Fluid::LAVA)
            };
            // Saving takes these locks in the same order, so it sees either the edge or its tick.
            self.fluid_ticks.schedule_tick_if_no_equivalent(
                &ScheduledTick {
                    delay: 0,
                    position: BlockPos::new(origin_x + x, y, origin_z + z),
                    priority: TickPriority::Normal,
                    value: fluid,
                },
                still,
                next_order(),
            );
            resumed = true;
            false
        });
        if resumed {
            if edges.is_empty() {
                data.child_tags.remove(DATA_KEY);
            }
            self.dirty.store(true, Ordering::Relaxed);
        }
        resumed
    }

    pub(crate) fn has_deferred_fluid_edges(&self) -> bool {
        self.custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(DATA_KEY)
            .is_some_and(|tag| matches!(tag, NbtTag::IntArray(edges) if !edges.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::math::vector2::Vector2;

    #[test]
    fn both_chunk_formats_keep_dormant_edges_and_the_resumed_tick()
    -> Result<(), Box<dyn std::error::Error>> {
        let position = Vector2::new(-1, -1);
        let chunk = ChunkData::empty_sync(position.x, position.y);
        let east_source = BlockPos::new(-1, chunk.section.min_y, -9);
        let south_source = BlockPos::new(-9, chunk.section.min_y + 2, -1);
        chunk.set_custom_data("example", "keep", NbtTag::Int(42));
        assert!(chunk.defer_fluid_edge(east_source, BlockDirection::East, &Fluid::FLOWING_WATER));
        assert!(chunk.defer_fluid_edge(south_source, BlockDirection::South, &Fluid::FLOWING_LAVA));

        for encode in [
            ChunkData::internal_to_bytes,
            ChunkData::internal_to_pump_bytes,
        ] {
            let restored = ChunkData::internal_from_bytes(&encode(&chunk), position)?;
            assert!(restored.has_deferred_fluid_edges());
            assert!(!restored.fluid_ticks.has_ticks());
            assert!(restored.resume_fluid_edges(BlockDirection::East, || 1));
            assert!(!restored.resume_fluid_edges(BlockDirection::East, || 2));

            let resumed = ChunkData::internal_from_bytes(&encode(&restored), position)?;
            assert_eq!(
                resumed.get_custom_data("example", "keep"),
                Some(NbtTag::Int(42))
            );
            assert!(resumed.has_deferred_fluid_edges());
            let due = resumed.fluid_ticks.step_tick();
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].position, east_source);
            assert_eq!(due[0].value.id, Fluid::FLOWING_WATER.id);
            assert!(!resumed.fluid_ticks.has_ticks());

            assert!(resumed.resume_fluid_edges(BlockDirection::South, || 3));
            assert!(!resumed.has_deferred_fluid_edges());
            let due = resumed.fluid_ticks.step_tick();
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].position, south_source);
            assert_eq!(due[0].value.id, Fluid::FLOWING_LAVA.id);
        }
        Ok(())
    }

    #[test]
    fn unrelated_reserved_namespace_and_invalid_faces_are_preserved() {
        let chunk = ChunkData::empty_sync(0, 0);
        let source = BlockPos::new(15, chunk.section.min_y, 0);
        assert!(!chunk.defer_fluid_edge(source, BlockDirection::West, &Fluid::FLOWING_WATER));
        assert!(!chunk.defer_fluid_edge(source, BlockDirection::Down, &Fluid::FLOWING_WATER));
        chunk.set_custom_data(DATA_KEY, "existing", NbtTag::Int(42));
        assert!(!chunk.defer_fluid_edge(source, BlockDirection::East, &Fluid::FLOWING_WATER));
        assert!(!chunk.resume_fluid_edges(BlockDirection::East, || 1));
        assert!(!chunk.has_deferred_fluid_edges());
        assert_eq!(
            chunk.get_custom_data(DATA_KEY, "existing"),
            Some(NbtTag::Int(42))
        );
    }

    #[test]
    fn the_engine_tag_is_protected_and_oversized_markers_stay_pending() {
        let chunk = ChunkData::empty_sync(0, 0);
        let source = BlockPos::new(15, chunk.section.min_y, 0);
        assert!(chunk.defer_fluid_edge(source, BlockDirection::East, &Fluid::FLOWING_WATER));
        chunk.set_custom_data(DATA_KEY, "key", NbtTag::Int(42));
        chunk.remove_custom_data(DATA_KEY, "key");
        assert!(chunk.has_deferred_fluid_edges());
        assert!(chunk.resume_fluid_edges(BlockDirection::East, || 1));

        let invalid = vec![0; chunk.deferred_fluid_edge_capacity() + 1];
        chunk
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(DATA_KEY, NbtTag::IntArray(invalid));
        assert!(!chunk.resume_fluid_edges(BlockDirection::East, || 2));
        assert!(chunk.has_deferred_fluid_edges());
    }
}

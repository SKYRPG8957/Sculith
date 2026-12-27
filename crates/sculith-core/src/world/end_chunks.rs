//! Temporary full-chunk tickets for the boss arena and the two ends of a gateway.
//! A ticket is a request. Callers retry on a later tick until the terrain is live.
use sculith_util::math::vector2::Vector2;
use sculith_world::{chunk_system::ChunkLoading, level::Level};
use std::sync::{Arc, PoisonError, Weak};

pub struct EndChunks {
    level: Weak<Level>,
    center: Vector2<i32>,
    radius: u8,
}

impl EndChunks {
    pub fn request(level: &Arc<Level>, center: Vector2<i32>, radius: u8) -> Self {
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loading.add_ticket(center, ChunkLoading::get_level_from_view_distance(radius));
        loading.send_change();
        Self {
            level: Arc::downgrade(level),
            center,
            radius,
        }
    }

    pub fn covers(&self, column: Vector2<i32>, radius: u8) -> bool {
        self.radius >= radius
            && self
                .center
                .x
                .abs_diff(column.x)
                .max(self.center.y.abs_diff(column.y))
                <= u32::from(self.radius - radius)
    }
}

impl Drop for EndChunks {
    fn drop(&mut self) {
        if let Some(level) = self.level.upgrade() {
            let mut loading = level
                .chunk_loading
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loading.remove_ticket(
                self.center,
                ChunkLoading::get_level_from_view_distance(self.radius),
            );
            loading.send_change();
        }
    }
}

use crate::{entity::player::Player, world::World};
use rustc_hash::FxHashSet;
use sculith_data::data_component_impl::MapPostProcessing;
use sculith_data::dimension::Dimension;
use sculith_util::shard_map::ShardMap;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
};

mod persistence;
mod sampling;
pub(crate) use persistence::MapSnapshot;

const MAX_MAPS: usize = 8_192;

#[cfg(test)]
mod persistence_tests;

pub struct MapManager {
    pub maps: ShardMap<i32, Arc<Mutex<MapData>>>,
    // Count IDs returned to concurrent callers even before they publish their pixels.
    reserved: Mutex<FxHashSet<i32>>,
    saved: Arc<Mutex<Option<persistence::FileStamp>>>,
}

impl Default for MapManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MapManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            maps: ShardMap::new(),
            reserved: Mutex::default(),
            saved: Arc::default(),
        }
    }

    #[must_use]
    pub fn get_map(&self, id: i32) -> Option<Arc<Mutex<MapData>>> {
        self.maps.get(&id).map(|m| m.clone())
    }

    #[must_use]
    pub fn create_map(
        &self,
        id: i32,
        dimension: Dimension,
        x: i32,
        z: i32,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        self.publish(id, MapData::new(dimension, x, z, scale))
    }

    #[must_use]
    pub fn create_world_map(
        &self,
        id: i32,
        world: &World,
        x: i32,
        z: i32,
        scale: i8,
    ) -> Arc<Mutex<MapData>> {
        self.publish(id, MapData::for_world(world, x, z, scale))
    }

    pub(crate) fn create_explorer_map(
        &self,
        id: i32,
        world: &World,
        x: i32,
        z: i32,
        icon_type: i32,
    ) {
        let mut map = MapData::for_world(world, x, z, 2);
        map.decorations.push(MapDecoration {
            icon_type,
            x: map_offset(x, map.center_x, 0, 0, map.scale),
            z: map_offset(z, map.center_z, 0, 0, map.scale),
            direction: 8,
            display_name: None,
        });
        let _ = self.publish(id, map);
    }

    pub(crate) fn reserve_id(&self, next: &AtomicI32) -> Option<i32> {
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        if self.maps.len() + reserved.len() >= MAX_MAPS {
            return None;
        }
        let mut id = next.load(Ordering::SeqCst).max(0);
        while self.maps.contains_key(&id) || reserved.contains(&id) {
            id = id.checked_add(1)?;
        }
        next.store(id.checked_add(1)?, Ordering::SeqCst);
        reserved.insert(id);
        Some(id)
    }

    fn publish(&self, id: i32, map: MapData) -> Arc<Mutex<MapData>> {
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        let reserved_id = reserved.remove(&id);
        if let Some(existing) = self.get_map(id) {
            return existing;
        }
        let data = Arc::new(Mutex::new(map));
        if !(0..i32::MAX).contains(&id)
            || (!reserved_id && self.maps.len() + reserved.len() >= MAX_MAPS)
        {
            // Legacy plugins can supply IDs directly. Never let an invalid ID
            // evict an existing map or make the next snapshot unwriteable.
            tracing::warn!(id, "Map could not be registered");
            return data;
        }
        self.maps.entry(id).or_insert(data).clone()
    }
}

// Decoration coordinates are in half pixels. Use the old world position when
// the larger map's grid moves its center, including west and north of zero.
fn map_offset(old_center: i32, new_center: i32, offset: i8, old_scale: i8, new_scale: i8) -> i8 {
    let half_blocks =
        (i64::from(old_center) - i64::from(new_center)) * 2 + (i64::from(offset) << old_scale);
    let divisor = 1i64 << new_scale;
    (half_blocks + divisor / 2)
        .div_euclid(divisor)
        .clamp(-128, 127) as i8
}

pub struct MapData {
    world_key: PathBuf,
    pub scale: i8,
    pub locked: bool,
    pub dimension: Dimension,
    pub center_x: i32,
    pub center_z: i32,
    pub colors: Box<[u8; 128 * 128]>,
    pub decorations: Vec<MapDecoration>,
    pub dirty: bool,
    pub fully_updated: bool,
    pub(crate) image_revision: u64,
}

impl MapData {
    #[must_use]
    pub fn new(dimension: Dimension, x: i32, z: i32, scale: i8) -> Self {
        Self {
            world_key: PathBuf::new(),
            scale: scale.clamp(0, 4),
            locked: false,
            dimension,
            center_x: x,
            center_z: z,
            colors: Box::new([0; 128 * 128]),
            decorations: Vec::new(),
            dirty: true,
            fully_updated: false,
            image_revision: 0,
        }
    }

    fn aligned(dimension: Dimension, x: i32, z: i32, scale: i8) -> Self {
        let scale = scale.clamp(0, 4);
        let span = 128i32 << scale;
        let center = |v: i32| {
            (v.clamp(-30_000_000, 30_000_000) + 64).div_euclid(span) * span + span / 2 - 64
        };
        Self::new(dimension, center(x), center(z), scale)
    }

    fn for_world(world: &World, x: i32, z: i32, scale: i8) -> Self {
        let mut map = Self::aligned(world.dimension.clone(), x, z, scale);
        map.world_key = world.server.upgrade().map_or_else(
            || world.level.level_folder.root_folder.clone(),
            |server| server.world_storage_key(world).to_owned(),
        );
        map
    }

    pub(crate) fn belongs_to(&self, world: &World) -> bool {
        self.dimension == world.dimension
            && world.server.upgrade().map_or_else(
                || self.world_key == world.level.level_folder.root_folder,
                |server| self.world_key == server.world_storage_key(world),
            )
    }

    fn processed(&self, operation: MapPostProcessing) -> Self {
        let mut copy = match operation {
            MapPostProcessing::Lock => {
                let mut frozen = Self::new(
                    self.dimension.clone(),
                    self.center_x,
                    self.center_z,
                    self.scale,
                );
                frozen.locked = true;
                frozen.colors.copy_from_slice(self.colors.as_slice());
                frozen.fully_updated = self.fully_updated;
                frozen
            }
            MapPostProcessing::Scale => Self::aligned(
                self.dimension.clone(),
                self.center_x,
                self.center_z,
                self.scale + 1,
            ),
        };
        copy.world_key.clone_from(&self.world_key);
        copy.decorations.clone_from(&self.decorations);
        if operation == MapPostProcessing::Scale {
            for icon in &mut copy.decorations {
                icon.x = map_offset(self.center_x, copy.center_x, icon.x, self.scale, copy.scale);
                icon.z = map_offset(self.center_z, copy.center_z, icon.z, self.scale, copy.scale);
            }
        }
        copy
    }

    pub fn set_color(&mut self, x: usize, z: usize, color: u8) {
        if x < 128 && z < 128 {
            let idx = z * 128 + x;
            if self.colors[idx] != color {
                self.colors[idx] = color;
                self.dirty = true;
                self.image_revision = self.image_revision.wrapping_add(1);
            }
        }
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct MapDecoration {
    pub icon_type: i32,
    pub x: i8,
    pub z: i8,
    pub direction: i8,
    pub display_name: Option<String>,
}

/// Resolves `minecraft:map_post_processing` (`MapItem.onCraftedPostProcess`) on a crafted map stack.
pub fn resolve_map_post_processing(
    stack: &mut sculith_data::item_stack::ItemStack,
    server: &crate::server::Server,
) -> bool {
    use sculith_data::data_component::DataComponent;
    use sculith_data::data_component_impl::{MapIdImpl, MapPostProcessingImpl};

    let Some(post) = stack
        .get_data_component::<MapPostProcessingImpl>()
        .and_then(|p| p.processing)
    else {
        return false;
    };
    let Some(orig_id) = stack.get_data_component::<MapIdImpl>().map(|m| m.id) else {
        return false;
    };
    let Some(orig_arc) = server.map_manager.get_map(orig_id) else {
        return false;
    };
    let Ok(orig) = orig_arc.try_lock() else {
        return false;
    };
    if orig.locked
        || !(0..=4).contains(&orig.scale)
        || (post == MapPostProcessing::Scale && orig.scale == 4)
    {
        return false;
    }
    let Some(new_id) = server.try_next_map_id() else {
        return false;
    };
    let copy = orig.processed(post);
    drop(orig);
    let _ = server.map_manager.publish(new_id, copy);
    stack
        .patch
        .retain(|(id, _)| *id != DataComponent::MapPostProcessing);
    stack.set_data_component(MapIdImpl { id: new_id });
    true
}

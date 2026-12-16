//! Plugin-owned path candidates from already loaded block palettes.
//!
//! This does not change mob navigation, collisions, or chunk residency.
use std::{collections::BTreeMap, fmt, sync::Weak};

use dashmap::try_result::TryResult;
use sculith_data::BlockStateId;
use sculith_util::{
    hierarchical_path::{CandidateRoute, HierarchicalPath, RouteBounds, RouteCell, RouteError},
    math::{position::BlockPos, vector2::Vector2},
};
use sculith_world::chunk::ChunkData;
use uuid::Uuid;

use super::World;

struct ChunkStamp {
    chunk: Weak<ChunkData>,
    revision: (u64, u64),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteSnapshotError {
    WrongWorld,
    VerticalOutside,
    TerrainChangedOrBusy,
    Route(RouteError),
}

impl fmt::Display for RouteSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongWorld => f.write_str("route snapshot belongs to another world"),
            Self::VerticalOutside => {
                f.write_str("route feet, head or floor height is outside the world")
            }
            Self::TerrainChangedOrBusy => f.write_str("route terrain changed or is busy"),
            Self::Route(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for RouteSnapshotError {}

/// Reusable flat-ground topology for one world and one feet height.
pub struct LoadedRouteSnapshot {
    world: Uuid,
    feet_y: i32,
    terrain: Vec<ChunkStamp>,
    topology: HierarchicalPath,
}

impl LoadedRouteSnapshot {
    #[must_use]
    pub const fn feet_y(&self) -> i32 {
        self.feet_y
    }

    /// Checks identities and generations together, without blocking. It
    /// does not pin a palette after returning or authorize movement.
    #[must_use]
    pub fn is_current(&self, world: &World) -> bool {
        self.world == world.uuid && verify_stamps(world, &self.terrain)
    }

    /// Returns a geometry candidate, never an authoritative movement plan.
    /// A later consumer needs its own revision and live collision checks.
    pub fn plan_candidate(
        &self,
        world: &World,
        start: [i32; 2],
        goal: [i32; 2],
    ) -> Result<CandidateRoute, RouteSnapshotError> {
        if self.world != world.uuid {
            return Err(RouteSnapshotError::WrongWorld);
        }
        let plan = self.topology.plan(start, goal);
        if !self.is_current(world) {
            return Err(RouteSnapshotError::TerrainChangedOrBusy);
        }
        plan.map_err(RouteSnapshotError::Route)
    }
}

impl World {
    /// Capture a bounded, fixed-height candidate grid. Use from opted-in
    /// plugin/worker code, not as a replacement for vanilla navigation.
    /// This call only attempts reads of already loaded chunks.
    pub fn capture_loaded_route(
        &self,
        bounds: RouteBounds,
        feet_y: i32,
    ) -> Result<LoadedRouteSnapshot, RouteSnapshotError> {
        let bottom = feet_y
            .checked_sub(1)
            .ok_or(RouteSnapshotError::VerticalOutside)?;
        let top = feet_y
            .checked_add(1)
            .ok_or(RouteSnapshotError::VerticalOutside)?;
        if !self.is_in_height_limit(bottom) || !self.is_in_height_limit(top) {
            return Err(RouteSnapshotError::VerticalOutside);
        }
        let elevations = [bottom, feet_y, top];
        let mut observed = BTreeMap::new();
        let topology = HierarchicalPath::capture(bounds, |[x, z]| {
            let chunk = (x.div_euclid(16), z.div_euclid(16));
            let stamp = observed
                .entry(chunk)
                .or_insert_with(|| read_stamp(self, chunk));
            let Some(stamp) = stamp else {
                return RouteCell::Unknown;
            };
            classify(self, stamp, [x, z], elevations)
        });
        let terrain = observed.into_values().flatten().collect();
        let snapshot = LoadedRouteSnapshot {
            world: self.uuid,
            feet_y,
            terrain,
            topology,
        };
        if !snapshot.is_current(self) {
            return Err(RouteSnapshotError::TerrainChangedOrBusy);
        }
        Ok(snapshot)
    }
}

fn read_stamp(world: &World, (chunk_x, chunk_z): (i32, i32)) -> Option<ChunkStamp> {
    let TryResult::Present(loaded) = world
        .level
        .loaded_chunks
        .try_get(&Vector2::new(chunk_x, chunk_z))
    else {
        return None;
    };
    Some(ChunkStamp {
        chunk: std::sync::Arc::downgrade(loaded.value()),
        revision: loaded.section.terrain_revision(),
    })
}

fn classify(world: &World, stamp: &ChunkStamp, [x, z]: [i32; 2], ys: [i32; 3]) -> RouteCell {
    let [Some(floor), Some(feet), Some(head)] = ys.map(|y| {
        world
            .level
            .try_with_block_state(BlockPos::new(x, y, z), |chunk, state| {
                (std::ptr::eq(stamp.chunk.as_ptr(), chunk)
                    && chunk.section.terrain_revision() == stamp.revision)
                    .then_some(state)
            })
            .flatten()
            .map(BlockStateId::to_state)
    }) else {
        return RouteCell::Unknown;
    };
    if floor.is_full_cube() && floor.is_solid_block() && feet.is_air() && head.is_air() {
        RouteCell::Walkable
    } else {
        RouteCell::Blocked
    }
}

fn verify_stamps(world: &World, stamps: &[ChunkStamp]) -> bool {
    let Some((stamp, remaining)) = stamps.split_first() else {
        return true;
    };
    let Some(chunk) = stamp.chunk.upgrade() else {
        return false;
    };
    // At most 25 chunks fit a possibly unaligned 64×64 block window.
    // Hold only nonblocking read pins; the innermost check observes all
    // previously checked palettes still pinned at the same instant.
    world
        .level
        .try_with_current_terrain(&chunk, stamp.revision, || verify_stamps(world, remaining))
        .unwrap_or(false)
}

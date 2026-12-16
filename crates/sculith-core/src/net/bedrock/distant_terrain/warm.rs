//! Explicit, bounded warm-up of Sculith summaries. This module never opens a chunk.
use super::region::{Atlas, Grid, Region};
use crate::{server::Server, world::World};
use sculith_world::chunk::io::{converter::RegionFormat, file_manager::LevelFileIO};
use std::fmt;

const REGION_SIDE_BLOCKS: i32 = 512;
const BUILD_LIMIT_XZ: u32 = 30_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerrainWarmError {
    InvalidArea,
    Busy,
    WorldUnavailable,
    NoCache,
    WorkerFailed,
    Disabled,
}

impl fmt::Display for TerrainWarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidArea => {
                "warm-up requires a center inside the world border and radius 0 or 1"
            }
            Self::Busy => "one terrain cache warm-up is already running",
            Self::WorldUnavailable => "world is not open on this server",
            Self::NoCache => "no valid Sculith terrain summary files exist in this area",
            Self::WorkerFailed => "terrain cache worker could not finish",
            Self::Disabled => "terrain cache API is disabled by the operator",
        })
    }
}
impl std::error::Error for TerrainWarmError {}

fn area(
    block_x: i32,
    block_z: i32,
    radius: u8,
) -> Result<impl Iterator<Item = Grid>, TerrainWarmError> {
    if radius > 1
        || block_x.unsigned_abs() >= BUILD_LIMIT_XZ
        || block_z.unsigned_abs() >= BUILD_LIMIT_XZ
    {
        return Err(TerrainWarmError::InvalidArea);
    }
    let (x, z) = (
        block_x.div_euclid(REGION_SIDE_BLOCKS),
        block_z.div_euclid(REGION_SIDE_BLOCKS),
    );
    let r = i32::from(radius);
    Ok((-r..=r).flat_map(move |dz| (-r..=r).map(move |dx| (x + dx, z + dz))))
}

fn available(server: &Server, world: &World) -> bool {
    world.is_open()
        && server
            .worlds
            .load()
            .iter()
            .any(|active| active.uuid == world.uuid)
}

pub async fn warm_world(
    world: &World,
    block_x: i32,
    block_z: i32,
    radius: u8,
) -> Result<usize, TerrainWarmError> {
    let regions = area(block_x, block_z, radius)?;
    let server = world
        .server
        .upgrade()
        .ok_or(TerrainWarmError::WorldUnavailable)?;
    if !server.advanced_config.extensions.cached_terrain_api {
        return Err(TerrainWarmError::Disabled);
    }
    if !available(&server, world) {
        return Err(TerrainWarmError::WorldUnavailable);
    }

    let permit = server
        .distant_terrain_cache
        .try_warm()
        .ok_or(TerrainWarmError::Busy)?;
    let seed = world.level.seed.0;
    let format = match world.level.chunk_saver.as_ref() {
        LevelFileIO::Anvil(_) => RegionFormat::Anvil,
        LevelFileIO::Linear(_) => RegionFormat::Linear,
        LevelFileIO::Pump(_) => RegionFormat::Pump,
    };
    let source = world.level.level_folder.region_folder.clone();
    let dimension = world.level.level_folder.dim_folder.clone();

    let (atlas, _permit) = server
        .runtime
        .spawn_blocking(move || {
            let mut atlas = Atlas::new();
            for coord in regions {
                let region = Region::from_paths(&source, &dimension, seed, format, coord);
                if let Some(rows) = region.restore_existing() {
                    atlas.extend(rows);
                }
            }
            // Keep the slot until publication, or until this task finishes if the caller cancels.
            (atlas, permit)
        })
        .await
        .map_err(|_| TerrainWarmError::WorkerFailed)?;

    if !available(&server, world) {
        return Err(TerrainWarmError::WorldUnavailable);
    }
    let count = atlas.len();
    if count == 0 {
        server.distant_terrain_cache.evict_warm(world.uuid);
        return Err(TerrainWarmError::NoCache);
    }
    server.distant_terrain_cache.publish_warm(world.uuid, atlas);
    // A world can unload between the membership check and publication.
    if !available(&server, world) {
        server.distant_terrain_cache.evict_warm(world.uuid);
        return Err(TerrainWarmError::WorldUnavailable);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_is_small_in_block_coordinates_and_handles_west_of_spawn() -> Result<(), TerrainWarmError>
    {
        assert_eq!(area(-1, -512, 0)?.collect::<Vec<_>>(), vec![(-1, -1)]);
        let around: Vec<_> = area(-1, -1, 1)?.collect();
        assert_eq!(around.len(), 9);
        assert_eq!(around.first().copied(), Some((-2, -2)));
        assert_eq!(around.last().copied(), Some((0, 0)));
        assert!(matches!(area(0, 0, 2), Err(TerrainWarmError::InvalidArea)));
        assert!(matches!(
            area(i32::MIN, 0, 0),
            Err(TerrainWarmError::InvalidArea)
        ));
        Ok(())
    }
}

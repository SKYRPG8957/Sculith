//! Only the fight's persistent fields belong to a dimension. Boss bar recipients,
//! entity observations and arena loading checks are rebuilt on the new server.
use super::{BlockPos, DragonFight, DragonRespawnStage, GATEWAY_COUNT};
use sculith_util::math::vector2::Vector2;
use sculith_world::chunk::io::{region_of, write_file_atomically};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};
use uuid::Uuid;

const FILE: &str = ".sculith-dragon-fight.json";
const FORMAT: u8 = 1;
const MAX_BYTES: usize = 4096;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::world) struct Snapshot {
    version: u8,
    needs_state_scanning: bool,
    dragon_killed: bool,
    previously_killed: bool,
    respawn_stage: Option<DragonRespawnStage>,
    respawn_time: i32,
    dragon_uuid: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dragon_chunk: Option<[i32; 2]>,
    exit_portal_location: Option<[i32; 3]>,
    origin: [i32; 3],
    gateways: Vec<i32>,
    #[serde(default)]
    pending_gateway: bool,
    respawn_crystals: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ritual_id: Option<Uuid>,
}

const fn coords(p: BlockPos) -> [i32; 3] {
    [p.0.x, p.0.y, p.0.z]
}

const fn pos([x, y, z]: [i32; 3]) -> BlockPos {
    BlockPos::new(x, y, z)
}

impl From<&DragonFight> for Snapshot {
    fn from(fight: &DragonFight) -> Self {
        Self {
            version: FORMAT,
            needs_state_scanning: fight.needs_state_scanning,
            dragon_killed: fight.dragon_killed,
            previously_killed: fight.previously_killed,
            respawn_stage: fight.respawn_stage,
            respawn_time: fight.respawn_time,
            dragon_uuid: fight.dragon_uuid,
            dragon_chunk: fight.dragon_chunks.last.map(|p| [p.x, p.y]),
            exit_portal_location: fight.exit_portal_location.map(coords),
            origin: coords(fight.origin),
            gateways: fight.gateways.clone(),
            pending_gateway: fight.pending_gateway,
            respawn_crystals: fight.respawn_crystals.clone(),
            ritual_id: fight.ritual_id,
        }
    }
}

fn regular(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// A fresh End has an empty entities folder. Check only the (at most four)
// region names that intersect the arena, before any world activity can save it.
fn saved_regions(folder: &Path, center: Vector2<i32>) -> io::Result<Vec<Vector2<i32>>> {
    use sculith_world::chunk::io::converter::RegionFormat::{Anvil, Linear, Pump};

    let radius = super::ARENA_SIZE_CHUNKS;
    let first = region_of(Vector2::new(center.x - radius, center.y - radius));
    let last = region_of(Vector2::new(center.x + radius, center.y + radius));
    let entities = folder.join("entities");
    let mut regions = Vec::new();
    for x in first.x..=last.x {
        for z in first.y..=last.y {
            let pos = Vector2::new(x, z);
            for format in [Anvil, Linear, Pump] {
                if regular(&entities.join(format.file_name(pos)))? {
                    regions.push(pos);
                    break;
                }
            }
        }
    }
    Ok(regions)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

impl Snapshot {
    fn validate(&self) -> io::Result<()> {
        if self.version != FORMAT {
            return Err(invalid("unknown End fight format"));
        }
        for [x, y, z] in [Some(self.origin), self.exit_portal_location]
            .into_iter()
            .flatten()
        {
            if x.unsigned_abs() > 29_999_984
                || z.unsigned_abs() > 29_999_984
                || !(-2048..=2047).contains(&y)
            {
                return Err(invalid("invalid End fight position"));
            }
        }
        let mut seen = [false; GATEWAY_COUNT];
        for &n in &self.gateways {
            let used = seen
                .get_mut(n as usize)
                .ok_or_else(|| invalid("bad End gateway number"))?;
            if std::mem::replace(used, true) {
                return Err(invalid("repeated End gateway"));
            }
        }
        let crystals = &self.respawn_crystals;
        if self.respawn_stage.is_some() {
            if !self.dragon_killed
                || self.exit_portal_location.is_none()
                || !(0..=400).contains(&self.respawn_time)
                || self.ritual_id.is_some_and(|id| id.is_nil())
                || crystals.len() != 4
                || crystals
                    .iter()
                    .enumerate()
                    .any(|(i, id)| id.is_nil() || crystals[..i].contains(id))
            {
                return Err(invalid("invalid dragon respawn state"));
            }
        } else if !crystals.is_empty() || self.respawn_time != 0 || self.ritual_id.is_some() {
            return Err(invalid("orphaned dragon respawn state"));
        }
        Ok(())
    }

    pub(in crate::world) fn read(folder: &Path, seed: u64) -> io::Result<DragonFight> {
        let mut fight = Self::read_state(folder, seed)?;
        // Shutdown can save an as-yet unvisited legacy End before the scan runs.
        if fight.needs_state_scanning && !fight.dragon_killed && fight.dragon_uuid.is_none() {
            fight.legacy.regions = saved_regions(folder, fight.origin.chunk_position())?;
        }
        Ok(fight)
    }

    fn read_state(folder: &Path, seed: u64) -> io::Result<DragonFight> {
        let path = folder.join(FILE);
        if !regular(&path)? {
            return Ok(DragonFight::new_with_seed(seed, BlockPos::new(0, 0, 0)));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("oversized End fight data"));
        }
        let s: Self = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        s.validate()?;
        let hint = s.dragon_chunk.map(|[x, z]| Vector2::new(x, z));
        Ok(DragonFight {
            dragon_chunks: super::chunks::DragonChunks::with_hint(hint),
            needs_state_scanning: s.needs_state_scanning,
            dragon_killed: s.dragon_killed,
            previously_killed: s.previously_killed,
            respawn_stage: s.respawn_stage,
            respawn_time: s.respawn_time,
            dragon_uuid: s.dragon_uuid,
            exit_portal_location: s.exit_portal_location.map(pos),
            gateways: s.gateways,
            pending_gateway: s.pending_gateway,
            respawn_crystals: s.respawn_crystals,
            ritual_id: s.ritual_id,
            ..DragonFight::new_with_seed(seed, pos(s.origin))
        })
    }

    pub(in crate::world) fn write(&self, folder: &Path) -> io::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("oversized End fight data"));
        }
        let path = folder.join(FILE);
        regular(&path)?;
        regular(&path.with_extension("tmp"))?;
        write_file_atomically(&path, &bytes, true)
    }
}

//! A raid owns its progress and roster. Entity chunks own the actual mobs,
//! their equipment, mounts and health. Never spawn replacements from this file.
use super::{BlockPos, Difficulty, Raid, RaidStatus, Raids, World};
use sculith_nbt::compound::NbtCompound;
use sculith_world::chunk::io::write_file_atomically;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::PoisonError,
};
use uuid::Uuid;

const FILE: &str = ".sculith-raids.json";
const FORMAT: u8 = 1;
const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(in crate::world) enum Storage {
    Active,
    Paused(HashSet<Uuid>),
    Damaged,
}

impl Storage {
    pub(in crate::world) fn open(folder: &Path, enabled: bool) -> (Self, Raids) {
        match Snapshot::read(folder) {
            Ok(Some(snapshot)) if enabled => (Self::Active, snapshot.restore()),
            Ok(None) if enabled => (Self::Active, Raids::default()),
            Ok(saved) => {
                // A disabled pack may still allow a pillager or its passenger.
                // Only a saved roster reserves a UUID. A legacy RaidId is not proof.
                let parked = saved
                    .into_iter()
                    .flat_map(|s| s.raids)
                    .flat_map(|r| r.members)
                    .map(|m| m.uuid)
                    .collect();
                (Self::Paused(parked), Raids::default())
            }
            Err(err) => {
                tracing::error!(%err, path = %folder.display(), "Raids disabled until their save is repaired");
                (Self::Damaged, Raids::default())
            }
        }
    }

    // Content::can_restore already checked the depth of the passenger tree.
    pub(in crate::world) fn parks(&self, record: &NbtCompound) -> bool {
        let member = match self {
            Self::Active => return false,
            Self::Paused(parked) if parked.is_empty() => return false,
            Self::Paused(parked) => record
                .get_uuid("UUID")
                .is_some_and(|id| parked.contains(&id)),
            Self::Damaged => record.get_int("RaidId").is_some(),
        };
        member
            || record
                .get_list("Passengers")
                .unwrap_or_default()
                .iter()
                .any(|passenger| {
                    passenger
                        .extract_compound()
                        .is_some_and(|child| self.parks(child))
                })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::world) struct Snapshot {
    version: u8,
    next_id: i32,
    raids: Vec<SavedRaid>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    uuid: Uuid,
    wave: i32,
    captain: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRaid {
    id: i32,
    center: [i32; 3],
    status: RaidStatus,
    ticks_active: u64,
    omen: i32,
    groups_spawned: i32,
    num_groups: i32,
    cooldown: i32,
    post_raid_ticks: i32,
    celebration_ticks: u32,
    total_health: f32,
    wave_spawn_pos: Option<[i32; 3]>,
    members: Vec<Member>,
    heroes: Vec<Uuid>,
}

const fn coords(pos: BlockPos) -> [i32; 3] {
    [pos.0.x, pos.0.y, pos.0.z]
}

const fn pos([x, y, z]: [i32; 3]) -> BlockPos {
    BlockPos::new(x, y, z)
}

fn valid_pos([x, y, z]: [i32; 3]) -> bool {
    x.unsigned_abs() <= 30_000_000 && z.unsigned_abs() <= 30_000_000 && (-2048..=2047).contains(&y)
}

impl From<&Raid> for SavedRaid {
    fn from(raid: &Raid) -> Self {
        let mut members = Vec::new();
        for (&wave, group) in &raid.group_raider_map {
            for &uuid in group {
                members.push(Member {
                    uuid,
                    wave,
                    captain: raid.group_to_leader_map.get(&wave) == Some(&uuid),
                });
            }
        }
        let heroes = raid.heroes_of_the_village.iter().copied().collect();
        Self {
            id: raid.id,
            center: coords(raid.center),
            status: raid.status,
            ticks_active: raid.ticks_active,
            omen: raid.raid_omen_level,
            groups_spawned: raid.groups_spawned,
            num_groups: raid.num_groups,
            cooldown: raid.raid_cooldown_ticks,
            post_raid_ticks: raid.post_raid_ticks,
            celebration_ticks: raid.celebration_ticks,
            total_health: raid.total_health,
            wave_spawn_pos: raid.wave_spawn_pos.map(coords),
            members,
            heroes,
        }
    }
}

impl SavedRaid {
    fn validate(&self, roster: &mut HashSet<Uuid>) -> io::Result<()> {
        if !valid_pos(self.center)
            || self.wave_spawn_pos.is_some_and(|p| !valid_pos(p))
            || !matches!(self.num_groups, 3 | 5 | 7)
            || !(0..=self.num_groups + 1).contains(&self.groups_spawned)
            || !(0..=Raid::MAX_RAID_OMEN_LEVEL).contains(&self.omen)
            || !(0..=300).contains(&self.cooldown)
            || !(0..=40).contains(&self.post_raid_ticks)
            || self.ticks_active >= 48_000
            || self.celebration_ticks >= 600
            || !self.total_health.is_finite()
            || self.total_health < 0.0
            || self.status == RaidStatus::Stopped
            || (self.status == RaidStatus::Victory
                && (!self.members.is_empty() || self.post_raid_ticks != 40))
            || (self.status == RaidStatus::Ongoing && self.celebration_ticks != 0)
        {
            return Err(invalid("invalid raid progress"));
        }
        let mut leaders = HashSet::new();
        for member in &self.members {
            if member.uuid.is_nil()
                || !roster.insert(member.uuid)
                || !(1..=self.groups_spawned).contains(&member.wave)
                || (member.captain && !leaders.insert(member.wave))
            {
                return Err(invalid("invalid raid member"));
            }
        }
        let mut credited = HashSet::new();
        if self
            .heroes
            .iter()
            .any(|hero| hero.is_nil() || !credited.insert(hero))
        {
            return Err(invalid("invalid raid hero"));
        }
        Ok(())
    }

    fn restore(self) -> Raid {
        let mut raid = Raid::new(self.id, pos(self.center), Difficulty::Normal);
        raid.status = self.status;
        raid.started = self.groups_spawned > 0;
        raid.ticks_active = self.ticks_active;
        raid.raid_omen_level = self.omen;
        raid.groups_spawned = self.groups_spawned;
        raid.num_groups = self.num_groups;
        raid.raid_cooldown_ticks = self.cooldown;
        raid.post_raid_ticks = self.post_raid_ticks;
        raid.celebration_ticks = self.celebration_ticks;
        raid.total_health = self.total_health;
        raid.wave_spawn_pos = self.wave_spawn_pos.map(pos);
        raid.heroes_of_the_village.extend(self.heroes);
        for member in self.members {
            raid.group_raider_map
                .entry(member.wave)
                .or_default()
                .insert(member.uuid);
            if member.captain {
                raid.group_to_leader_map.insert(member.wave, member.uuid);
            }
        }
        raid
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn regular(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(invalid("expected a regular raid file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

impl Snapshot {
    pub(in crate::world) fn capture(world: &World) -> io::Result<Option<Self>> {
        if !matches!(world.raid_storage, Storage::Active) {
            return Ok(None);
        }
        let state = world.raids.lock().unwrap_or_else(PoisonError::into_inner);
        if state.next_id == 0 && state.raid_map.is_empty() {
            return Ok(None);
        }
        // During a hook the live map is temporarily outside the lock. It is
        // unsafe to serialize the callback queue as a completed, empty raid.
        if state.deferred_deaths.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "raid tick is still publishing",
            ));
        }
        Ok(Some(Self {
            version: FORMAT,
            next_id: state.next_id,
            raids: state
                .raid_map
                .values()
                .filter(|raid| raid.is_active() && !raid.is_stopped())
                .map(SavedRaid::from)
                .collect(),
        }))
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != FORMAT || self.next_id < 0 {
            return Err(invalid("unsupported raid format or identifier"));
        }
        let mut ids = HashSet::new();
        let mut roster = HashSet::new();
        for raid in &self.raids {
            if !(1..=self.next_id).contains(&raid.id) || !ids.insert(raid.id) {
                return Err(invalid("invalid raid identifier"));
            }
            raid.validate(&mut roster)?;
        }
        Ok(())
    }

    fn restore(self) -> Raids {
        let mut raids = Raids {
            next_id: self.next_id,
            ..Raids::default()
        };
        for saved in self.raids {
            if saved.status == RaidStatus::Ongoing {
                raids.resuming.insert(saved.id);
            }
            raids.raid_map.insert(saved.id, saved.restore());
        }
        raids
    }

    fn read(folder: &Path) -> io::Result<Option<Self>> {
        let path = folder.join(FILE);
        if !regular(&path)? {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("oversized raid file"));
        }
        let saved: Self = serde_json::from_slice(&bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        saved.validate()?;
        Ok(Some(saved))
    }

    pub(in crate::world) fn write(mut self, folder: &Path) -> io::Result<()> {
        self.validate()?;
        if Self::read(folder)?.is_some_and(|previous| previous.next_id > self.next_id) {
            return Err(invalid("refusing to roll back raid identifiers"));
        }
        self.raids.sort_unstable_by_key(|raid| raid.id);
        for raid in &mut self.raids {
            raid.members.sort_unstable_by_key(|member| member.uuid);
            raid.heroes.sort_unstable();
        }
        let bytes = serde_json::to_vec(&self).map_err(io::Error::other)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("oversized raid file"));
        }
        let path = folder.join(FILE);
        regular(&path.with_extension("tmp"))?;
        write_file_atomically(&path, &bytes, true)
    }
}

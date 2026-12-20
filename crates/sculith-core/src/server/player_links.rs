//! A link shares player data only. Both authenticated network identities stay intact.
use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_config::AdvancedConfiguration;
use sculith_nbt::compound::NbtCompound;
use sculith_util::text::TextComponent;
use sculith_world::data::player_data::{PlayerDataError, PlayerDataStorage};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use uuid::Uuid;

use super::Server;
use crate::{entity::player::Player, net::ClientPlatform};

const MAX_LINKS: usize = 65_536;
const MAX_RECORD_BYTES: u64 = 512;
const OFFER_TTL: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Edition {
    Bedrock,
    Java,
}

impl Edition {
    pub(super) const fn of(client: &ClientPlatform) -> Self {
        match client {
            ClientPlatform::Bedrock(_) => Self::Bedrock,
            ClientPlatform::Java(_) => Self::Java,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    bedrock: Uuid,
    java: Uuid,
    keep: Edition,
    pub(super) shared: Uuid,
}

impl Link {
    const fn profile(self, edition: Edition) -> Uuid {
        match edition {
            Edition::Bedrock => self.bedrock,
            Edition::Java => self.java,
        }
    }

    fn write_pending(self, folder: &Path) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let mut record = tempfile::NamedTempFile::new_in(folder)?;
        serde_json::to_writer(record.as_file_mut(), &self)?;
        record.as_file().sync_all()?;
        record.persist_noclobber(folder.join(format!("{}.pending", self.shared)))?;
        Ok(())
    }

    /// Only the first login following *both* final saves may seed the new slot.
    /// Recover the data write before renaming the intent after an interrupted login.
    pub(super) fn load(self, storage: &PlayerDataStorage) -> Result<NbtCompound, PlayerDataError> {
        let root = storage.get_data_path().with_file_name("links");
        let pending = root.join(format!("{}.pending", self.shared));
        let committed = root.join(format!("{}.json", self.shared));
        let (exists, mut data) = storage.load_player_data(&self.shared)?;
        if exists && data.get_uuid("UUID") != Some(self.shared) {
            return Err(invalid("shared data does not match the link").into());
        }
        if pending.try_exists()? {
            if !exists {
                let owner = self.profile(self.keep);
                let (found, mut seed) = storage.load_player_data(&owner)?;
                if !found {
                    return Err(
                        io::Error::other("Missing source save for pending player link").into(),
                    );
                }
                if seed.get_uuid("UUID").is_some_and(|id| id != owner) {
                    return Err(invalid("source data does not match the selected profile").into());
                }
                seed.put_uuid("UUID", self.shared);
                storage.save_player_data(&self.shared, seed.clone())?;
                data = seed;
            }
            fs::rename(pending, committed)?;
        } else if !exists || !committed.try_exists()? {
            return Err(io::Error::other("Missing committed player link or shared save").into());
        }
        Ok(data)
    }
}

#[derive(Clone, Copy)]
struct Offer {
    to: Uuid,
    expires: Instant,
}

/// One lock covers admission, consent and the reservation made during disk I/O.
#[derive(Default)]
pub(super) struct Sessions {
    active: FxHashSet<Uuid>,
    saving: FxHashMap<Uuid, Arc<Notify>>,
    links: FxHashMap<Uuid, Link>,
    shared: FxHashSet<Uuid>,
    offers: FxHashMap<Uuid, Offer>,
    writing: FxHashSet<Uuid>,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Player links: {reason}"),
    )
}

pub(super) const fn authenticated(config: &AdvancedConfiguration) -> bool {
    let net = &config.networking;
    config.player_data.save_player_data
        && net.bedrock.online_mode
        && net.bedrock.authentication.enabled
        && net.java.online_mode
        && net.java.encryption
        && net.java.authentication.enabled
        && !net.proxy.enabled
}

impl Sessions {
    pub(super) fn open(world: &Path, secure: bool, allow_new: bool) -> io::Result<Self> {
        let mut sessions = Self::default();
        let files = match fs::read_dir(world.join("players/links")) {
            Ok(files) => Some(files),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        if let Some(files) = files {
            for entry in files {
                let entry = entry?;
                let path = entry.path();
                if !matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("pending" | "json")
                ) {
                    continue;
                }
                if !entry.file_type()?.is_file() || sessions.shared.len() >= MAX_LINKS {
                    return Err(invalid("invalid record or too many links"));
                }
                let mut bytes = Vec::new();
                File::open(&path)?
                    .take(MAX_RECORD_BYTES + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_RECORD_BYTES {
                    return Err(invalid("oversized record"));
                }
                let link: Link = serde_json::from_slice(&bytes)
                    .map_err(|err| invalid(&format!("{} ({err})", path.display())))?;
                if path.file_stem() != Some(std::ffi::OsStr::new(&link.shared.to_string())) {
                    return Err(invalid("file name does not match shared UUID"));
                }
                sessions.insert(link)?;
            }
        }
        if !secure && (allow_new || !sessions.shared.is_empty()) {
            return Err(invalid(
                "enable player saves, direct authenticated Bedrock and Java logins and Java encryption",
            ));
        }
        Ok(sessions)
    }

    pub(super) fn occupied(&self, id: Uuid) -> bool {
        self.links.contains_key(&id) || self.shared.contains(&id) || self.writing.contains(&id)
    }

    fn insert(&mut self, link: Link) -> io::Result<()> {
        let keys = [link.bedrock, link.java, link.shared];
        if keys
            .iter()
            .enumerate()
            .any(|(i, id)| id.is_nil() || self.occupied(*id) || keys[..i].contains(id))
        {
            return Err(invalid("duplicate or invalid UUID"));
        }
        self.shared.insert(link.shared);
        self.links.insert(link.bedrock, link);
        self.links.insert(link.java, link);
        Ok(())
    }

    pub(super) fn acquire(&mut self, id: Uuid, edition: Edition) -> Result<Option<Link>, ()> {
        let link = self.links.get(&id).copied();
        if self.writing.contains(&id)
            || self.shared.contains(&id)
            || link.is_some_and(|pair| {
                pair.profile(edition) != id
                    || self.active.contains(&pair.java)
                    || self.active.contains(&pair.bedrock)
            })
            || !self.active.insert(id)
        {
            return Err(());
        }
        Ok(link)
    }

    pub(super) fn begin_save(&mut self, id: Uuid) {
        if self.active.contains(&id) {
            self.saving.entry(id).or_default();
        }
    }

    /// A leave event can be visible before the final world phase and disk writes finish.
    /// Only wait for detached owners. A live connection still rejects duplicates immediately.
    pub(super) async fn reserve(
        sessions: &Mutex<Self>,
        id: Uuid,
        edition: Edition,
    ) -> Result<Option<Link>, ()> {
        let pending = {
            let mut state = sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if let Ok(link) = state.acquire(id, edition) {
                return Ok(link);
            }
            if state.writing.contains(&id) || state.shared.contains(&id) {
                return Err(());
            }
            let owners = match state.links.get(&id) {
                Some(link) if link.profile(edition) != id => return Err(()),
                Some(link) => [Some(link.java), Some(link.bedrock)],
                None => [Some(id), None],
            };
            // Subscribe under the lock so even a release before the first poll wakes us.
            let mut pending = Vec::with_capacity(2);
            for owner in owners.into_iter().flatten() {
                if state.active.contains(&owner) {
                    pending.push(state.saving.get(&owner).ok_or(())?.clone().notified_owned());
                }
            }
            pending
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            for saved in pending {
                saved.await;
            }
        })
        .await
        .map_err(|_| ())?;

        // Multiple reconnects may have woken together. Make a fresh exclusive reservation.
        sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire(id, edition)
    }

    pub(super) fn release(&mut self, id: Uuid) {
        self.active.remove(&id);
        if let Some(saved) = self.saving.remove(&id) {
            saved.notify_waiters();
        }
        self.offers.remove(&id);
        self.offers.retain(|_, offer| offer.to != id);
    }

    fn available(&self, first: Uuid, second: Uuid) -> bool {
        first != second
            && [first, second]
                .into_iter()
                .all(|id| !id.is_nil() && self.active.contains(&id) && !self.occupied(id))
    }

    fn offer(&mut self, from: Uuid, to: Uuid, now: Instant) -> bool {
        if !self.available(from, to)
            || self
                .offers
                .get(&from)
                .is_some_and(|offer| offer.expires > now)
        {
            return false;
        }
        self.offers.insert(
            from,
            Offer {
                to,
                expires: now + OFFER_TTL,
            },
        );
        true
    }

    fn accept(&mut self, from: Uuid, to: Uuid, keep: Edition, now: Instant) -> Option<Link> {
        if !self.available(from, to)
            || self.shared.len() + self.writing.len() / 3 >= MAX_LINKS
            || !self
                .offers
                .get(&from)
                .is_some_and(|offer| offer.to == to && now < offer.expires)
        {
            return None;
        }
        let shared = Uuid::new_v4();
        if self.occupied(shared) || self.active.contains(&shared) {
            return None;
        }
        self.writing.extend([from, to, shared]);
        self.offers
            .retain(|id, offer| ![from, to].contains(id) && ![from, to].contains(&offer.to));
        let (bedrock, java) = match keep {
            Edition::Bedrock => (from, to),
            Edition::Java => (to, from),
        };
        Some(Link {
            bedrock,
            java,
            keep,
            shared,
        })
    }

    fn finish(&mut self, link: Link, result: io::Result<()>) -> io::Result<()> {
        for id in [link.bedrock, link.java, link.shared] {
            self.writing.remove(&id);
        }
        result?;
        self.insert(link)
    }
}

impl Server {
    /// Uses the startup checks without opening or modifying the world.
    pub fn check_player_links(world: &Path, config: &AdvancedConfiguration) -> io::Result<usize> {
        Ok(Sessions::open(
            world,
            authenticated(config),
            config.player_data.allow_player_links,
        )?
        .shared
        .len())
    }
}

impl Server {
    pub(crate) fn cancel_player_link(&self, id: Uuid) -> bool {
        self.network_sessions
            .links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .offers
            .remove(&id)
            .is_some()
    }

    pub(crate) fn offer_player_link(&self, player: &Player, target: &Player) -> bool {
        if !self.can_link(player, target) {
            return false;
        }
        let offered = self
            .network_sessions
            .links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .offer(player.gameprofile.id, target.gameprofile.id, Instant::now());
        if offered {
            target.send_system_message(&TextComponent::text(format!(
                "{0} offered to share their saved world position, inventory and progress. Both accounts will use their save. If you own both accounts, type /sculith link use {0} within 90 seconds.",
                player.gameprofile.name
            )));
        }
        offered
    }

    pub(crate) fn accept_player_link(
        self: &Arc<Self>,
        player: &Arc<Player>,
        owner: &Arc<Player>,
    ) -> bool {
        if !self.can_link(player, owner) {
            return false;
        }
        let Some(link) = self
            .network_sessions
            .links
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .accept(
                owner.gameprofile.id,
                player.gameprofile.id,
                Edition::of(owner.client.as_ref()),
                Instant::now(),
            )
        else {
            return false;
        };
        let sessions = self.network_sessions.links.clone();
        let folder = self
            .player_data_storage
            .checkpoint_storage()
            .get_data_path()
            .with_file_name("links");
        let participants = [Arc::downgrade(player), Arc::downgrade(owner)];
        self.spawn_task(async move {
            let write = tokio::task::spawn_blocking(move || link.write_pending(&folder))
                .await.unwrap_or_else(|err| Err(io::Error::other(err)));
            let result = sessions.lock().unwrap_or_else(PoisonError::into_inner).finish(link, write);
            let message = match result {
                Ok(()) => "Linked. Sign out of both editions, then rejoin with one account to use your shared save. Permissions remain separate.",
                Err(err) => {
                    tracing::error!(%err, "Could not save player link");
                    "Link failed. Both accounts still use their individual saves."
                }
            };
            for viewer in participants.iter().filter_map(std::sync::Weak::upgrade) {
                viewer.send_system_message(&TextComponent::text(message));
            }
        });
        true
    }

    fn can_link(&self, player: &Player, other: &Player) -> bool {
        self.advanced_config.player_data.allow_player_links
            && authenticated(&self.advanced_config)
            && Edition::of(player.client.as_ref()) != Edition::of(other.client.as_ref())
            && [player, other].into_iter().all(|p| {
                !p.client.closed()
                    && self
                        .get_player_by_uuid(p.gameprofile.id)
                        .is_some_and(|current| std::ptr::eq(p, current.as_ref()))
            })
    }
}

#[cfg(test)]
mod tests;

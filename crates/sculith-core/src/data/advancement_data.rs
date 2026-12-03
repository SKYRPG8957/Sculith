use crate::entity::player::Player;
use crate::entity::player::advancement::{AdvancementDataError, PlayerAdvancement};
use sculith_data::Advancement;
use sculith_util::identifier::Identifier;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
use tracing::error;
use uuid::Uuid;

/// Manages player advancements, including data creation and saving.
pub struct AdvancementManager {
    pub advancement_path: PathBuf,
    pub enabled: bool,
    pub save_enabled: bool,
}

impl AdvancementManager {
    /// Creates a new instance of `AdvancementManager` using the player data path.
    pub fn new(player_data_path: impl Into<PathBuf>, enabled: bool, save_enabled: bool) -> Self {
        let path = player_data_path.into().join("advancements");
        if !path.exists()
            && let Err(e) = fs::create_dir_all(&path)
        {
            error!(
                "Failed to create player data directory at {}: {e}",
                path.display()
            );
        }
        Self {
            advancement_path: path,
            enabled,
            save_enabled: enabled && save_enabled,
        }
    }

    /// Retrieves the list of all available advancements in the game.
    #[must_use]
    #[inline]
    pub fn get_advancements(&self) -> Vec<Identifier> {
        Advancement::get_identifier_list().to_vec()
    }

    /// Creates and returns a new instance of `PlayerAdvancement` with the configured path.
    #[inline]
    #[must_use]
    pub fn new_player_advancement(self: Arc<Self>, owner: Uuid) -> PlayerAdvancement {
        PlayerAdvancement::new(self, owner)
    }

    /// Saves the advancements of all provided players.
    pub async fn save_all_players(
        &self,
        players: &[Arc<Player>],
    ) -> Result<(), AdvancementDataError> {
        self.save_players(players.to_vec(), None).await
    }

    pub(crate) async fn save_players(
        &self,
        players: Vec<Arc<Player>>,
        order: Option<OwnedMutexGuard<()>>,
    ) -> Result<(), AdvancementDataError> {
        if !self.save_enabled || players.is_empty() {
            return Ok(());
        }
        save_in_background(order, move || {
            let mut snapshots = Vec::with_capacity(players.len());
            for player in players {
                let guard = player
                    .advancements
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let json =
                    serde_json::to_string_pretty(&*guard).map_err(AdvancementDataError::Json)?;
                snapshots.push((guard.path.clone(), json));
            }
            for (path, json) in snapshots {
                write_json(&path, json.as_bytes()).map_err(AdvancementDataError::Io)?;
            }
            Ok(())
        })
        .await
    }

    /// Saves the advancements of a specific player.
    pub async fn save_player(&self, player: &Arc<Player>) -> Result<(), AdvancementDataError> {
        self.save_all_players(slice::from_ref(player)).await
    }
}

pub(crate) async fn save_advancement_json(
    path: PathBuf,
    json: String,
) -> Result<(), AdvancementDataError> {
    save_in_background(None, move || {
        write_json(&path, json.as_bytes()).map_err(AdvancementDataError::Io)
    })
    .await
}

async fn save_in_background(
    order: Option<OwnedMutexGuard<()>>,
    write: impl FnOnce() -> Result<(), AdvancementDataError> + Send + 'static,
) -> Result<(), AdvancementDataError> {
    tokio::task::spawn_blocking(move || {
        // A cancelled save request must leave the write ordered until it finishes.
        let _order = order;
        write()
    })
    .await
    .map_err(|error| AdvancementDataError::Io(io::Error::other(error)))?
}

fn write_json(path: &Path, json: &[u8]) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let directory = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    fs::create_dir_all(directory)?;
    let mut pending = tempfile::NamedTempFile::new_in(directory)?;
    pending.write_all(json)?;
    pending.as_file().sync_all()?;
    pending.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn advancement_manager_new() {
        let path = PathBuf::from("test_data");
        let manager = AdvancementManager::new(path, true, true);
        assert_eq!(
            manager.advancement_path,
            PathBuf::from("test_data/advancements")
        );
    }

    #[test]
    fn get_advancement_path() {
        let path = PathBuf::from("world/playerdata");
        let manager = AdvancementManager::new(path, true, true);
        let advancement_path = manager.advancement_path;
        assert!(advancement_path.ends_with("advancements"));
    }

    #[tokio::test]
    async fn cancelled_save_keeps_its_disk_write_ordered() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::sync::mpsc;
        use std::time::Duration;
        use tokio::sync::{Mutex, oneshot};

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("player.json");
        let order = Arc::new(Mutex::new(()));
        let before = br#"{"story/root":{"crafting_table":1}}"#;
        let after = b"{}";
        let (entered, started) = oneshot::channel();
        let (resume, release) = mpsc::channel();
        let older_path = path.clone();
        let older = tokio::spawn(save_in_background(
            Some(order.clone().lock_owned().await),
            move || {
                let _ = entered.send(());
                release
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|error| AdvancementDataError::Io(io::Error::other(error)))?;
                write_json(&older_path, before).map_err(AdvancementDataError::Io)
            },
        ));

        tokio::time::timeout(Duration::from_secs(5), started).await??;
        older.abort();
        assert!(older.await.is_err());
        assert!(order.try_lock().is_err());
        resume.send(())?;

        let order = tokio::time::timeout(Duration::from_secs(5), order.lock_owned()).await?;
        assert_eq!(fs::read(&path)?, before);
        let newer_path = path.clone();
        save_in_background(Some(order), move || {
            write_json(&newer_path, after).map_err(AdvancementDataError::Io)
        })
        .await?;
        assert_eq!(fs::read(&path)?, after);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacement_leaves_an_open_snapshot_readable() -> io::Result<()> {
        use std::io::Read;

        const BEFORE: &[u8] = br#"{"story/root":{"crafting_table":1}}"#;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("player.json");
        fs::write(&path, BEFORE)?;
        let mut previous = fs::File::open(&path)?;

        write_json(&path, b"{}")?;

        let mut bytes = [0; BEFORE.len()];
        previous.read_exact(&mut bytes)?;
        assert_eq!(&bytes, BEFORE);
        assert_eq!(fs::read(&path)?, b"{}");
        assert_eq!(fs::read_dir(folder.path())?.count(), 1);
        Ok(())
    }
}

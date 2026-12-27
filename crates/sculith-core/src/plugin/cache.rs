use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::task::spawn_blocking;
use tracing::warn;

const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
// Only the blocking read/modify/replace jobs take this lock. Prompts and
// plugin hooks can run for an arbitrary time and must stay outside it.
static WRITER: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PermissionCacheEntry {
    pub permissions_requested: Vec<String>,
    pub approved: bool,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct PermissionCache {
    pub entries: HashMap<String, PermissionCacheEntry>, // Key is the hex hash of the plugin
}

impl PermissionCache {
    // Persist next to the configured target. Replacing the link itself would
    // silently fork permission decisions on installations using a shared file.
    fn storage_path(path: PathBuf) -> io::Result<PathBuf> {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => path.canonicalize(),
            Ok(_) => Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(err) => Err(err),
        }
    }

    fn read(path: &Path) -> io::Result<Self> {
        let meta = match path.metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            other => other?,
        };
        if !meta.is_file() || meta.len() > MAX_CACHE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid plugin permission cache size or type",
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Plugin permission cache grew beyond the size limit",
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub(super) async fn try_load(path: &Path) -> io::Result<Self> {
        let path = path.to_owned();
        spawn_blocking(move || Self::read(&Self::storage_path(path)?))
            .await
            .map_err(io::Error::other)?
    }

    pub async fn load(path: &Path) -> Self {
        Self::try_load(path).await.unwrap_or_else(|err| {
            warn!("Failed to read plugin permission cache {path:?}: {err}");
            Self::default()
        })
    }

    fn publish(&self, path: &Path) -> io::Result<()> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut pending = tempfile::NamedTempFile::new_in(dir)?;
        {
            let mut writer = BufWriter::new(&mut pending);
            serde_json::to_writer_pretty(&mut writer, self).map_err(io::Error::other)?;
            writer.flush()?;
        };
        if pending.as_file().metadata()?.len() > MAX_CACHE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Plugin permission cache is full",
            ));
        }
        pending.as_file().sync_all()?;
        pending.persist(path).map_err(|err| err.error)?;
        Ok(())
    }

    pub async fn save(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        let cache = self.clone();
        spawn_blocking(move || {
            let _guard = WRITER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.publish(&Self::storage_path(path)?)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// A console load and the file watcher can both start from the same snapshot.
    /// Keep unrelated decisions. A denial wins in either completion order
    /// when two prompts for the same file and permissions overlap.
    pub(super) async fn remember(
        &mut self,
        path: &Path,
        hash: String,
        entry: PermissionCacheEntry,
    ) -> io::Result<bool> {
        let path = path.to_owned();
        let (current, decision) = spawn_blocking(move || -> io::Result<_> {
            let _guard = WRITER
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let path = Self::storage_path(path)?;
            let mut disk = Self::read(&path)?;
            if let Some(saved) = disk.entries.get(&hash)
                && saved.permissions_requested == entry.permissions_requested
                && (!saved.approved || entry.approved)
            {
                let approved = saved.approved;
                return Ok((disk, approved));
            }
            let approved = entry.approved;
            disk.entries.insert(hash, entry);
            disk.publish(&path)?;
            Ok((disk, approved))
        })
        .await
        .map_err(io::Error::other)??;
        *self = current;
        Ok(decision)
    }
}

pub async fn calculate_hash(path: &Path) -> tokio::io::Result<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || hash_reader(std::fs::File::open(path)?))
        .await
        .map_err(io::Error::other)?
}

fn hash_reader(mut file: impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(hex::encode(hasher.finalize())),
            Ok(count) => hasher.update(&buf[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[must_use]
pub fn calculate_hash_for_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::{Read, calculate_hash_for_bytes, hash_reader, io};

    use super::{PermissionCache, PermissionCacheEntry};

    fn decision(approved: bool) -> PermissionCacheEntry {
        PermissionCacheEntry {
            permissions_requested: vec!["probe:access".into()],
            approved,
        }
    }

    #[tokio::test]
    async fn stale_loads_keep_both_decisions_and_respect_a_concurrent_denial() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("permission_cache.json");
        let mut one = PermissionCache::try_load(&path).await?;
        let mut two = PermissionCache::try_load(&path).await?;
        let mut stale = PermissionCache::try_load(&path).await?;
        let first = calculate_hash_for_bytes(b"one");
        let second = calculate_hash_for_bytes(b"two");
        let (a, b) = tokio::join!(
            one.remember(&path, first.clone(), decision(false)),
            two.remember(&path, second.clone(), decision(true))
        );
        assert!(!a?);
        assert!(b?);
        assert!(!stale.remember(&path, first.clone(), decision(true)).await?);
        let found = PermissionCache::try_load(&path).await?;
        assert_eq!(found.entries.len(), 2);
        assert!(!found.entries[&first].approved);
        assert!(found.entries[&second].approved);
        assert!(
            !stale
                .remember(&path, second.clone(), decision(false))
                .await?
        );
        let mut changed = decision(true);
        changed.permissions_requested.push("probe:another".into());
        assert!(stale.remember(&path, first.clone(), changed).await?);
        let updated = PermissionCache::try_load(&path).await?;
        assert_eq!(updated.entries[&first].permissions_requested.len(), 2);
        assert!(!updated.entries[&second].approved);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacing_permissions_keeps_an_existing_link_to_the_cache() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let root = folder.path();
        let file = root.join("decisions");
        let link = root.join("permission_cache.json");
        std::os::unix::fs::symlink("decisions", &link)?;
        let mut cache = PermissionCache::default();
        assert!(cache.save(&link).await.is_err());
        assert!(PermissionCache::try_load(&link).await.is_err());
        cache.save(&file).await?;
        assert!(!cache.remember(&link, "one".into(), decision(false)).await?);
        assert!(link.is_symlink());
        assert!(!PermissionCache::try_load(&file).await?.entries["one"].approved);
        Ok(())
    }

    #[tokio::test]
    async fn a_broken_or_oversized_permissions_file_is_not_replaced() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("permission_cache.json");
        let mut cache = PermissionCache::default();
        std::fs::write(&path, b"{")?;
        assert!(
            cache
                .remember(&path, "id".into(), decision(true))
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path)?, b"{");
        let file = std::fs::File::create(&path)?;
        file.set_len(super::MAX_CACHE_BYTES + 1)?;
        drop(file);
        assert!(
            cache
                .remember(&path, "id".into(), decision(false))
                .await
                .is_err()
        );
        assert!(PermissionCache::try_load(&path).await.is_err());
        assert_eq!(path.metadata()?.len(), super::MAX_CACHE_BYTES + 1);
        Ok(())
    }
    struct FailOnce(Option<io::ErrorKind>);

    impl Read for FailOnce {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.take().map_or(Ok(0), |kind| Err(kind.into()))
        }
    }

    #[test]
    fn streamed_hash_retries_interrupts_but_rejects_incomplete_files() -> io::Result<()> {
        let bytes = vec![0xa5; 16_385];
        let stream = |kind| {
            bytes[..9000]
                .chain(FailOnce(Some(kind)))
                .chain(&bytes[9000..])
        };
        assert_eq!(
            hash_reader(stream(io::ErrorKind::Interrupted))?,
            calculate_hash_for_bytes(&bytes)
        );
        assert!(
            hash_reader(stream(io::ErrorKind::PermissionDenied))
                .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        );
        Ok(())
    }
}

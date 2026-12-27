use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::Path;
use tokio::fs;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PermissionCacheEntry {
    pub permissions_requested: Vec<String>,
    pub approved: bool,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct PermissionCache {
    pub entries: HashMap<String, PermissionCacheEntry>, // Key is the hex hash of the plugin
}

impl PermissionCache {
    pub async fn load(path: &Path) -> Self {
        fs::read_to_string(path).await.map_or_else(
            |_| Self::default(),
            |data| serde_json::from_str(&data).unwrap_or_default(),
        )
    }

    pub async fn save(&self, path: &Path) -> tokio::io::Result<()> {
        let data = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        fs::write(path, data).await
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

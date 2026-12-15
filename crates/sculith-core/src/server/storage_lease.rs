//! Shared startup/snapshot storage exclusion on Linux.

use std::{io, path::Path};

pub(super) struct StorageLease {
    #[cfg(target_os = "linux")]
    _file: std::fs::File,
}

impl StorageLease {
    #[cfg(target_os = "linux")]
    pub(super) fn acquire(root: &Path) -> io::Result<Self> {
        use std::{
            fs::{OpenOptions, TryLockError},
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };

        std::fs::create_dir_all(root)?;
        // Python snapshot tooling shares this inode via flock. Never unlink it on release.
        let path = root.join(".sculith-storage.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let opened = file.metadata()?;
        if !opened.is_file() {
            return Err(io::Error::other("Storage lease is not a regular file"));
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("Sculith storage is in use: {}", root.display()),
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let named = path.symlink_metadata()?;
        if !named.is_file() || (named.dev(), named.ino()) != (opened.dev(), opened.ino()) {
            return Err(io::Error::other("Storage lease changed while opening"));
        }
        Ok(Self { _file: file })
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(clippy::unnecessary_wraps)]
    pub(super) const fn acquire(_: &Path) -> io::Result<Self> {
        Ok(Self {})
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::StorageLease;
    use std::{fs, io, os::unix::fs::symlink};

    #[test]
    fn holds_until_lease_owner_drops() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("world");
        let first = StorageLease::acquire(&root)?;
        assert!(
            matches!(StorageLease::acquire(&root), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(first);
        let _second = StorageLease::acquire(&root)?;
        assert!(root.join(".sculith-storage.lock").is_file());
        Ok(())
    }

    #[test]
    fn refuses_symlink_without_touching_its_target() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let sentinel = dir.path().join("sentinel");
        fs::write(&sentinel, b"unchanged")?;
        symlink(&sentinel, dir.path().join(".sculith-storage.lock"))?;
        assert!(StorageLease::acquire(dir.path()).is_err());
        assert_eq!(fs::read(sentinel)?, b"unchanged");
        Ok(())
    }
}

use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

/// Stage a private file beside `path` and atomically replace the destination name.
/// When `sync` is set, flush the bytes before publication and sync the parent on
/// platforms with directory sync. This does not serialize higher-level transactions.
pub fn write_file_atomically(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    let stage = stage_file(path, bytes, sync)?;
    drop(stage.persist(path).map_err(|failure| failure.error)?);
    if sync {
        sync_parent(path)?;
    }
    Ok(())
}

/// Commit a journal once. Retry only the exact pending image so an unrelated
/// generation can never discard unmaterialized recovery data.
pub(crate) fn publish_committed_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if verify_identical_if_present(path, bytes)? {
        return sync_parent(path);
    }
    let stage = stage_file(path, bytes, true)?;
    match stage.persist_noclobber(path) {
        Ok(_) => sync_parent(path),
        Err(failure) if failure.error.kind() == io::ErrorKind::AlreadyExists => {
            if verify_identical_if_present(path, bytes)? {
                sync_parent(path)
            } else {
                Err(failure.error)
            }
        }
        Err(failure) => Err(failure.error),
    }
}

fn stage_file(path: &Path, bytes: &[u8], sync: bool) -> io::Result<tempfile::NamedTempFile> {
    let parent = parent_directory(path);
    fs::create_dir_all(parent)?;
    // A private unique name preserves abandoned files from previous versions
    // and avoids sharing a staging name with unrelated writes.
    let mut stage = tempfile::NamedTempFile::with_prefix_in(".sculith-stage-", parent)?;
    stage.write_all(bytes)?;
    if sync {
        stage.as_file().sync_data()?;
    }
    Ok(stage)
}

/// Open an authoritative recovery journal. The server storage lease/fence
/// must protect its containing directory against other cooperating writers.
pub(crate) fn open_committed_file(path: &Path) -> io::Result<Option<fs::File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::File::open(path).map(Some),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("recovery journal is not a regular file: {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn verify_identical_if_present(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let Some(mut file) = open_committed_file(path)? else {
        return Ok(false);
    };
    let conflict = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "a different recovery journal is still pending: {}",
                path.display()
            ),
        )
    };
    if file.metadata()?.len() != bytes.len() as u64 {
        return Err(conflict());
    }
    let mut buffer = [0u8; 8192];
    for expected in bytes.chunks(buffer.len()) {
        let actual = &mut buffer[..expected.len()];
        file.read_exact(actual)?;
        if actual != expected {
            return Err(conflict());
        }
    }
    if file.read(&mut buffer[..1])? != 0 {
        return Err(conflict());
    }
    Ok(true)
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(unix)]
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    fs::File::open(parent_directory(path))?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_file_atomically;
    use std::{
        fs, io,
        sync::{Arc, Barrier},
    };

    #[test]
    fn preserves_separate_same_stem_file() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("state.dat");
        let adjacent = dir.path().join("state.tmp");
        fs::write(&adjacent, b"adjacent data")?;
        write_file_atomically(&target, b"new checkpoint", true)?;
        assert_eq!(fs::read(target)?, b"new checkpoint");
        assert_eq!(fs::read(adjacent)?, b"adjacent data");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn old_tmp_symlink_does_not_redirect_new_data() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("state.dat");
        let adjacent = dir.path().join("state.tmp");
        let unrelated = dir.path().join("unrelated");
        fs::write(&unrelated, b"unrelated data")?;
        std::os::unix::fs::symlink(&unrelated, &adjacent)?;
        write_file_atomically(&target, b"new checkpoint", true)?;
        assert!(fs::symlink_metadata(adjacent)?.file_type().is_symlink());
        assert!(fs::symlink_metadata(&target)?.file_type().is_file());
        assert_eq!(fs::read(target)?, b"new checkpoint");
        assert_eq!(fs::read(unrelated)?, b"unrelated data");
        Ok(())
    }

    #[test]
    fn failed_publication_leaves_directory_and_no_orphan_stage() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("state.dat");
        fs::create_dir(&target)?;
        fs::write(target.join("inside"), b"untouched")?;
        assert!(write_file_atomically(&target, b"not published", true).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert_eq!(fs::read(target.join("inside"))?, b"untouched");
        fs::remove_dir_all(&target)?;
        write_file_atomically(&target, b"retry result", true)?;
        assert_eq!(fs::read(target)?, b"retry result");
        Ok(())
    }

    #[test]
    fn concurrent_same_stem_publications_do_not_mix_data() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let barrier = Arc::new(Barrier::new(6));
        let workers: Vec<_> = (0_u8..6)
            .map(|index| {
                let barrier = barrier.clone();
                let target = dir.path().join(format!("state.{index}"));
                std::thread::spawn(move || {
                    let expected = vec![index; 65_536];
                    barrier.wait();
                    write_file_atomically(&target, &expected, index % 2 == 0)?;
                    Ok::<_, io::Error>((target, expected))
                })
            })
            .collect();
        for worker in workers {
            let (path, expected) = worker
                .join()
                .map_err(|_| io::Error::other("test writer failed"))??;
            assert_eq!(fs::read(path)?, expected);
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 6);
        Ok(())
    }
}

#[cfg(test)]
mod committed_tests {
    use super::{open_committed_file, publish_committed_file};
    use std::{
        fs, io,
        sync::{Arc, Barrier},
    };

    #[test]
    fn replay_retry_is_idempotent_but_new_image_never_replaces_pending() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        let image = vec![7; 24_576];
        publish_committed_file(&path, &image)?;
        publish_committed_file(&path, &image)?;
        let mut conflicting = image.clone();
        conflicting[20_000] = 8;
        assert_eq!(
            publish_committed_file(&path, &conflicting)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&path)?, image);
        fs::remove_file(&path)?;
        publish_committed_file(&path, &conflicting)?;
        assert_eq!(fs::read(path)?, conflicting);
        Ok(())
    }

    #[test]
    fn concurrent_distinct_images_elect_one_recoverable_winner() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        let start = Arc::new(Barrier::new(4));
        let tasks: Vec<_> = (0_u8..4)
            .map(|id| {
                let start = start.clone();
                let path = path.clone();
                std::thread::spawn(move || {
                    let bytes = vec![id; 24_576];
                    start.wait();
                    (id, publish_committed_file(&path, &bytes))
                })
            })
            .collect();
        let mut winners = Vec::new();
        for task in tasks {
            let (id, result) = task
                .join()
                .map_err(|_| io::Error::other("test writer failed"))?;
            match result {
                Ok(()) => winners.push(id),
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::AlreadyExists),
            }
        }
        assert_eq!(winners.len(), 1);
        assert_eq!(fs::read(path)?, vec![winners[0]; 24_576]);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn committed_path_must_not_follow_a_symlink_even_when_target_matches() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        let target = dir.path().join("other");
        fs::write(&target, b"pending bytes")?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(publish_committed_file(&path, b"pending bytes").is_err());
        assert!(open_committed_file(&path).is_err());
        assert_eq!(fs::read(target)?, b"pending bytes");
        assert!(fs::symlink_metadata(path)?.file_type().is_symlink());
        Ok(())
    }

    #[test]
    fn missing_journal_is_distinct_from_invalid_journal_type() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        assert!(open_committed_file(&path)?.is_none());
        fs::create_dir(&path)?;
        assert!(open_committed_file(&path).is_err());
        assert!(publish_committed_file(&path, b"must not replace directory").is_err());
        Ok(())
    }
}

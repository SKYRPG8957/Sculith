use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// Stage a private file beside `path` and atomically replace the destination name.
/// When `sync` is set, flush the bytes before publication and sync the parent on
/// platforms with directory sync. This does not serialize higher-level transactions.
pub fn write_file_atomically(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    let parent = parent_directory(path);
    fs::create_dir_all(parent)?;
    // A private unique name preserves abandoned files from previous versions
    // and prevents writers of e.g. state.dat and state.json from sharing state.tmp.
    let mut stage = tempfile::NamedTempFile::with_prefix_in(".sculith-stage-", parent)?;
    stage.write_all(bytes)?;
    if sync {
        stage.as_file().sync_data()?;
    }
    drop(stage.persist(path).map_err(|failure| failure.error)?);
    if sync {
        sync_parent(path)?;
    }
    Ok(())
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

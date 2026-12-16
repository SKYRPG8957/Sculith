use std::{
    fs,
    io::{self, Read},
    path::Path,
};

/// Upper bound for the component file itself; independent of guest linear memory.
pub(crate) const MAX_PLUGIN_FILE_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn read_plugin_file(path: &Path, max_len: u64) -> io::Result<Vec<u8>> {
    let check = |metadata: &fs::Metadata| {
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "plugin path is not a regular file",
            ));
        }
        if metadata.len() > max_len {
            return Err(oversize(max_len));
        }
        Ok(())
    };
    // Inspect the path first to avoid opening ordinary special files and the
    // opened handle again so the size pertains to the bytes we will read.
    check(&fs::metadata(path)?)?;
    let mut file = fs::File::open(path)?;
    check(&file.metadata()?)?;
    read_bounded(&mut file, max_len)
}

fn oversize(max_len: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("plugin file exceeds the {max_len}-byte limit"),
    )
}

fn read_bounded(reader: &mut impl Read, max_len: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // File length can change after metadata checks. Limit the actual read too.
    reader.take(max_len).read_to_end(&mut bytes)?;
    match reader.read_exact(&mut [0]) {
        Ok(()) => Err(oversize(max_len)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(bytes),
        Err(error) => Err(error),
    }
}

/// Computes the signature verdict before the original component bytes are altered.
pub(crate) fn capture_signature<T>(
    bytes: &[u8],
    collect_metadata: bool,
    need_signature: bool,
    verify_with_metadata: impl FnOnce(&[u8]) -> (bool, Option<T>),
    verify_only: impl FnOnce(&[u8]) -> bool,
) -> (bool, Option<T>) {
    if collect_metadata {
        let (verified, metadata) = verify_with_metadata(bytes);
        (verified, if verified { metadata } else { None })
    } else {
        (need_signature && verify_only(bytes), None)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    // Keep tests runnable without the full engine and its generated assets.
    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new() -> io::Result<Self> {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "sculith-wasm-file-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rejects_oversized_file_without_reading_sparse_contents() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let file = fixture.0.join("big.wasm");
        fs::File::create(&file)?.set_len(65)?;
        assert!(matches!(read_plugin_file(&file, 64), Err(error)
            if error.kind() == io::ErrorKind::InvalidData));
        Ok(())
    }

    #[test]
    fn preserves_exact_bytes_at_limit() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let file = fixture.0.join("test.wasm");
        let bytes = b"\0asm\x0d\0\x01\0";
        fs::write(&file, bytes)?;
        assert_eq!(read_plugin_file(&file, 8)?, bytes);
        Ok(())
    }

    #[test]
    fn actual_read_checks_for_growth_beyond_preflight() -> io::Result<()> {
        let bytes = [7; 9];
        let mut reader = bytes.as_slice();
        assert!(matches!(read_bounded(&mut reader, 8), Err(error)
            if error.kind() == io::ErrorKind::InvalidData));
        assert_eq!(
            read_bounded(&mut bytes.as_slice(), MAX_PLUGIN_FILE_BYTES)?,
            bytes
        );
        Ok(())
    }

    #[test]
    fn candidate_keeps_the_signature_result_from_the_read_bytes() -> io::Result<()> {
        let fixture = Fixture::new()?;
        let file = fixture.0.join("test.wasm");
        fs::write(&file, b"first local revision")?;
        let bytes = read_plugin_file(&file, MAX_PLUGIN_FILE_BYTES)?;
        fs::write(&file, b"second local revision")?;
        let (verified, metadata) = capture_signature(
            &bytes,
            false,
            true,
            |_| (true, Some(3)),
            |candidate| candidate == b"first local revision",
        );
        assert!(verified);
        assert_eq!(metadata, None);
        Ok(())
    }

    #[test]
    fn optional_checks_preserve_metadata_without_duplicate_verification() {
        let (verified, metadata) =
            capture_signature(b"fixture", true, true, |_| (true, Some(3)), |_| false);
        assert!(verified);
        assert_eq!(metadata, Some(3));
        let (verified, metadata) =
            capture_signature(b"fixture", false, false, |_| (true, Some(3)), |_| true);
        assert!(!verified);
        assert_eq!(metadata, None);
    }

    #[test]
    fn rejects_non_regular_file() -> io::Result<()> {
        let fixture = Fixture::new()?;
        assert!(matches!(read_plugin_file(&fixture.0, 64), Err(error)
            if error.kind() == io::ErrorKind::InvalidInput));
        Ok(())
    }
}

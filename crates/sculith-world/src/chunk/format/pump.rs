use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use bytes::{Buf, BufMut, Bytes};
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_util::math::vector2::Vector2;
use tracing::warn;
use xxhash_rust::xxh64::xxh64;

use crate::chunk::{
    ChunkReadingError, ChunkSerializingError, ChunkWritingError,
    format::anvil::{CHUNK_COUNT, FreeRuns, SingleChunkDataSerializer},
    io::{RegionFile, read_exact_at, sync_parent, write_all_at, write_file_atomically},
};

use super::header_journal as journal;

/// Magic signature and format version (`"PUMP"` + version 1).
const SIGNATURE: [u8; 8] = *b"PUMP\x00\x00\x00\x01";

/// Magic prefix for a native `.pump` binary chunk payload.
pub const PUMP_CHUNK_MAGIC: [u8; 4] = *b"PCHK";

/// Per-chunk frame header: `u32` uncompressed byte length + `u64` `XXH64` checksum.
const CHUNK_FRAME_HEADER_BYTES: usize = 12;

/// Upper bound on a single decompressed chunk payload (64 MiB) to guard against corrupt headers.
const MAX_DECOMPRESSED_CHUNK_BYTES: usize = 64 * 1024 * 1024;

/// Sector alignment in bytes. 256-byte sectors keep 32-bit sector offsets able to address up to
/// 1 TiB per region file while wasting 16x less tail padding than Anvil's 4 KiB sectors.
const SECTOR_BYTES: usize = 256;

/// Sector 0 holds the 256-byte superblock; sectors 1..33 hold 1024 `(offset: u32, length: u32)`
/// entries (8192 bytes).
const HEADER_SECTORS: u32 = 33;
const HEADER_BYTES: usize = HEADER_SECTORS as usize * SECTOR_BYTES;

const fn sector_count(byte_len: u32) -> u32 {
    byte_len.div_ceil(SECTOR_BYTES as u32)
}

/// A `.pump` region file.
///
/// Staged chunks are compressed and written into free sectors before the header is published.
/// Opening the region replays a header publication interrupted by a process crash.
pub struct PumpFile {
    path: PathBuf,
    region: Vector2<i32>,
    file: Option<File>,
    file_len: u64,
    offsets: Box<[u32]>,
    lengths: Box<[u32]>,
    invalid_slots: FxHashSet<usize>,
    staged: FxHashMap<usize, Bytes>,
    unsynced: bool,
    recovery_needed: bool,
}

impl PumpFile {
    pub(crate) fn open_read_only(
        path: &Path,
        region: Vector2<i32>,
    ) -> Result<Self, ChunkReadingError> {
        Self::open_with_access(path, region, false)
    }

    fn open_with_access(
        path: &Path,
        region: Vector2<i32>,
        writable: bool,
    ) -> Result<Self, ChunkReadingError> {
        let mut this = Self {
            path: path.to_path_buf(),
            region,
            file: None,
            file_len: 0,
            offsets: vec![0; CHUNK_COUNT].into_boxed_slice(),
            lengths: vec![0; CHUNK_COUNT].into_boxed_slice(),
            invalid_slots: FxHashSet::default(),
            staged: FxHashMap::default(),
            unsynced: false,
            recovery_needed: false,
        };

        let Some(file) = journal::open_file(path, writable).map_err(ChunkReadingError::IoError)?
        else {
            return Ok(this);
        };
        let (header, file_len) = journal::read(path, region, &file, HEADER_BYTES, writable)
            .map_err(ChunkReadingError::IoError)?;
        this.load_header(&header, file_len)?;
        this.file = Some(file);
        Ok(this)
    }

    fn load_header(&mut self, header: &[u8], file_len: u64) -> Result<(), ChunkReadingError> {
        if file_len != 0
            && (file_len < HEADER_BYTES as u64 || header[..SIGNATURE.len()] != SIGNATURE)
        {
            return Err(ChunkReadingError::InvalidHeader);
        }
        self.offsets.fill(0);
        self.lengths.fill(0);
        self.invalid_slots.clear();
        let mut ranges = Vec::new();
        let max_len = zstd::zstd_safe::compress_bound(MAX_DECOMPRESSED_CHUNK_BYTES)
            + CHUNK_FRAME_HEADER_BYTES;
        self.file_len = file_len;
        let mut table = &header[SECTOR_BYTES..];
        for index in 0..CHUNK_COUNT {
            let offset = table.get_u32();
            let len = table.get_u32();
            if offset == 0 && len == 0 {
                continue;
            }
            let count = sector_count(len);
            let end_byte = u64::from(offset) * SECTOR_BYTES as u64 + u64::from(len);
            if offset < HEADER_SECTORS
                || !(CHUNK_FRAME_HEADER_BYTES..=max_len).contains(&(len as usize))
                || offset.checked_add(count).is_none()
                || end_byte > file_len
            {
                self.invalid_slots.insert(index);
                warn!(
                    "Pump region {} has an invalid entry at index {index}: offset {offset}, len {len}",
                    self.path.display()
                );
                continue;
            }
            self.offsets[index] = offset;
            self.lengths[index] = len;
            ranges.push((offset, offset + count, index));
        }

        // Keep the owner of the furthest endpoint, including nested
        // records. Neither side of an overlap may free the other's sectors.
        ranges.sort_unstable();
        let mut end = HEADER_SECTORS;
        let mut owner = 0;
        for (start, limit, index) in ranges {
            if start < end {
                self.invalid_slots.insert(owner);
                self.invalid_slots.insert(index);
            }
            if limit > end {
                owner = index;
                end = limit;
            }
        }
        Ok(())
    }

    fn recover_before_write(&mut self) -> io::Result<()> {
        if self.recovery_needed {
            let file = self
                .file
                .as_ref()
                .ok_or_else(|| io::Error::other("region file is not open"))?;
            let (header, file_len) =
                journal::read(&self.path, self.region, file, HEADER_BYTES, true)?;
            self.load_header(&header, file_len)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            self.recovery_needed = false;
        }
        if !self.invalid_slots.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cannot rewrite damaged region header {}",
                    self.path.display()
                ),
            ));
        }
        Ok(())
    }

    fn publish_header(
        &mut self,
        header: &[u8],
        sync: bool,
        sync_file: impl Fn(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("region file is not open"))?;
        journal::publish(
            &self.path,
            self.region,
            file,
            header,
            sync,
            sync_file,
            &mut self.recovery_needed,
        )
    }

    fn occupied_ranges(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.offsets
            .iter()
            .zip(self.lengths.iter())
            .filter(|&(&start, _)| start != 0)
            .map(|(&start, &len)| (start, start + sector_count(len)))
    }

    fn end_sector(&self) -> u32 {
        self.occupied_ranges()
            .map(|(_, end)| end)
            .max()
            .unwrap_or(HEADER_SECTORS)
    }

    fn flush_with_sync(
        &mut self,
        sync: bool,
        sync_file: impl Fn(&File) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        self.recover_before_write()?;
        if self.staged.is_empty() {
            if sync
                && self.unsynced
                && let Some(file) = &self.file
            {
                sync_file(file)?;
                sync_parent(&self.path)?;
                self.unsynced = false;
            }
            return Ok(());
        }

        let mut free_runs = FreeRuns::from_ranges(HEADER_SECTORS, self.occupied_ranges().collect());
        let mut offsets = self.offsets.clone();
        let mut lengths = self.lengths.clone();
        let mut writes = Vec::with_capacity(self.staged.len());

        let mut staged: Vec<_> = self.staged.iter().collect();
        staged.sort_unstable_by_key(|(index, _)| **index);
        for (&index, chunk) in staged {
            let len = u32::try_from(chunk.len()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk too large")
            })?;
            if len == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "encoded chunk cannot be empty",
                ));
            }
            let count = sector_count(len);
            let padded_len = count as usize * SECTOR_BYTES;
            let mut record = Vec::with_capacity(padded_len);
            record.extend_from_slice(chunk);
            record.resize(padded_len, 0);

            let offset = free_runs.allocate(count)?;
            offsets[index] = offset;
            lengths[index] = len;
            writes.push((offset, record));
        }

        writes.sort_unstable_by_key(|(offset, _)| *offset);
        let file = self.file()?;
        let mut file_end = 0;
        let mut run_start = 0;
        let mut run: Vec<u8> = Vec::new();
        for (offset, record) in writes {
            let position = u64::from(offset) * SECTOR_BYTES as u64;
            if !run.is_empty() && run_start + run.len() as u64 != position {
                write_all_at(file, &run, run_start)?;
                run.clear();
            }
            if run.is_empty() {
                run_start = position;
            }
            run.extend_from_slice(&record);
            file_end = position + record.len() as u64;
        }
        if !run.is_empty() {
            write_all_at(file, &run, run_start)?;
        }

        let header = self.header_bytes(&offsets, &lengths);
        self.publish_header(&header, sync, sync_file)?;
        self.offsets = offsets;
        self.lengths = lengths;
        self.file_len = self.file_len.max(file_end).max(HEADER_BYTES as u64);
        self.unsynced = !sync;
        self.truncate_unused_tail();
        self.staged.clear();
        Ok(())
    }

    fn truncate_unused_tail(&mut self) {
        let used_len = u64::from(self.end_sector()) * SECTOR_BYTES as u64;
        if used_len >= self.file_len {
            return;
        }
        let Some(file) = &self.file else {
            return;
        };
        match file.set_len(used_len) {
            Ok(()) => self.file_len = used_len,
            Err(err) => warn!("Failed to shrink {}: {err}", self.path.display()),
        }
    }

    fn header_bytes(&self, offsets: &[u32], lengths: &[u32]) -> Vec<u8> {
        let mut header = Vec::with_capacity(HEADER_BYTES);
        header.put_slice(&SIGNATURE);
        header.put_i32(self.region.x);
        header.put_i32(self.region.y);
        header.resize(SECTOR_BYTES, 0);
        for (offset, length) in offsets.iter().zip(lengths) {
            header.put_u32(*offset);
            header.put_u32(*length);
        }
        header
    }

    fn file(&mut self) -> std::io::Result<&File> {
        if self.file.is_none() || self.file_len == 0 {
            // A first save can be interrupted while writing its payloads. Publish an empty
            // header before those writes so the region can reopen even without a journal.
            self.file = None;
            let header = self.header_bytes(&self.offsets, &self.lengths);
            write_file_atomically(&self.path, &header, false)?;
            let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
            self.file_len = file.metadata()?.len();
            self.file = Some(file);
        }
        self.file
            .as_ref()
            .ok_or_else(|| std::io::Error::other("region file is not open"))
    }
}

impl RegionFile for PumpFile {
    type Config = ();
    type Encoded = Bytes;
    type Raw = Bytes;

    // Writes only touch the changed chunks, so there is nothing to gain from waiting.
    const FLUSH_DELAY: Duration = Duration::ZERO;
    const CACHE_CAPACITY: usize = 64;

    fn file_name(region: Vector2<i32>) -> String {
        format!("r.{}.{}.pump", region.x, region.y)
    }

    fn open(path: &Path, region: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::open_with_access(path, region, true)
    }

    fn has_chunk(&self, index: usize) -> bool {
        self.invalid_slots.contains(&index)
            || self.staged.contains_key(&index)
            || (self.offsets[index] != 0 && self.lengths[index] != 0)
    }

    fn delete_chunk(&mut self, index: usize) -> std::io::Result<bool> {
        self.recover_before_write()?;
        let offset = self.offsets[index];
        let len = self.lengths[index];
        if offset == 0 || len == 0 {
            return Ok(self.staged.remove(&index).is_some());
        }
        if self.file.is_some() {
            let mut offsets = self.offsets.clone();
            let mut lengths = self.lengths.clone();
            offsets[index] = 0;
            lengths[index] = 0;
            let header = self.header_bytes(&offsets, &lengths);
            self.publish_header(&header, false, File::sync_data)?;
            self.unsynced = true;
        }
        self.staged.remove(&index);
        self.offsets[index] = 0;
        self.lengths[index] = 0;
        self.truncate_unused_tail();
        Ok(true)
    }

    fn read_chunk(&self, index: usize) -> Result<Option<Bytes>, ChunkReadingError> {
        if self.invalid_slots.contains(&index) {
            return Err(ChunkReadingError::InvalidHeader);
        }
        if let Some(staged) = self.staged.get(&index) {
            return Ok(Some(staged.clone()));
        }
        let offset = self.offsets[index];
        let len = self.lengths[index];
        let Some(file) = &self.file else {
            return Ok(None);
        };
        if offset == 0 || len == 0 {
            return Ok(None);
        }

        let start = u64::from(offset) * SECTOR_BYTES as u64;
        let mut buf = vec![0; len as usize];
        read_exact_at(file, &mut buf, start).map_err(ChunkReadingError::IoError)?;
        Ok(Some(buf.into()))
    }

    fn decode_chunk(raw: Bytes) -> Result<Bytes, ChunkReadingError> {
        if raw.len() < CHUNK_FRAME_HEADER_BYTES {
            return Err(ChunkReadingError::IoError(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        let mut header = &raw[..CHUNK_FRAME_HEADER_BYTES];
        let uncompressed_len = header.get_u32() as usize;
        let expected_checksum = header.get_u64();
        if uncompressed_len > MAX_DECOMPRESSED_CHUNK_BYTES {
            return Err(ChunkReadingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("pump chunk uncompressed length {uncompressed_len} exceeds limit"),
            )));
        }

        // The region header, not the inner Zstandard frame, bounds the allocation.
        let decompressed =
            zstd::bulk::decompress(&raw[CHUNK_FRAME_HEADER_BYTES..], uncompressed_len)
                .map_err(ChunkReadingError::IoError)?;
        if decompressed.len() != uncompressed_len || xxh64(&decompressed, 0) != expected_checksum {
            return Err(ChunkReadingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "pump chunk checksum or length mismatch",
            )));
        }
        Ok(decompressed.into())
    }

    fn encode_chunk(nbt: Bytes, _config: &()) -> Result<Bytes, ChunkWritingError> {
        if nbt.len() > MAX_DECOMPRESSED_CHUNK_BYTES {
            return Err(ChunkWritingError::IoError(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pump chunk exceeds the maximum readable length",
            )));
        }
        let uncompressed_len = u32::try_from(nbt.len()).map_err(|_| {
            ChunkWritingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "chunk payload too large",
            ))
        })?;
        let checksum = xxh64(&nbt, 0);
        // Each Rayon worker reuses a context. Chunks remain independent Zstandard
        // frames so older readers can open the region and seek in any order.
        thread_local! {
            static ENCODER: RefCell<Option<zstd::bulk::Compressor<'static>>> = const { RefCell::new(None) };
        }
        let compressed = ENCODER
            .with_borrow_mut(|slot| {
                let encoder = match slot {
                    Some(encoder) => encoder,
                    None => slot.insert(zstd::bulk::Compressor::new(1)?),
                };
                encoder.compress(&nbt)
            })
            .map_err(ChunkWritingError::IoError)?;
        let mut out = Vec::with_capacity(CHUNK_FRAME_HEADER_BYTES + compressed.len());
        out.put_u32(uncompressed_len);
        out.put_u64(checksum);
        out.extend_from_slice(&compressed);
        Ok(out.into())
    }

    fn serialize_chunk<D: SingleChunkDataSerializer>(
        chunk: &D,
    ) -> Result<Bytes, ChunkSerializingError> {
        chunk.to_pump_bytes()
    }

    fn stage_chunk(&mut self, index: usize, chunk: Bytes) {
        self.staged.insert(index, chunk);
    }

    fn has_staged(&self) -> bool {
        !self.staged.is_empty() || self.recovery_needed
    }

    fn has_unsynced_writes(&self) -> bool {
        self.unsynced
    }

    fn flush(&mut self, sync: bool) -> std::io::Result<()> {
        self.flush_with_sync(sync, File::sync_data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn noise(seed: u64, len: usize) -> Bytes {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    fn assert_no_overlap(region: &PumpFile) {
        let mut taken = vec![false; region.end_sector() as usize];
        for index in 0..CHUNK_COUNT {
            let offset = region.offsets[index];
            let len = region.lengths[index];
            if offset == 0 {
                continue;
            }
            for sector in offset..offset + sector_count(len) {
                assert!(sector >= HEADER_SECTORS, "chunk inside the header");
                assert!(!taken[sector as usize], "sector {sector} used twice");
                taken[sector as usize] = true;
            }
        }
    }

    #[test]
    fn pump_file_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("r.0.0.pump");

        let mut pump_file = PumpFile::open(&file_path, Vector2::new(0, 0)).unwrap();
        let nbt = Bytes::from_static(&[1, 2, 3]);
        pump_file.stage_chunk(0, PumpFile::encode_chunk(nbt.clone(), &()).unwrap());
        pump_file.flush(false).unwrap();

        let read_file = PumpFile::open(&file_path, Vector2::new(0, 0)).unwrap();
        let raw = read_file.read_chunk(0).unwrap().unwrap();
        assert_eq!(PumpFile::decode_chunk(raw).unwrap(), nbt);
        assert!(read_file.read_chunk(1).unwrap().is_none());
    }

    #[test]
    fn pump_writer_rejects_payload_above_the_reader_limit() {
        let payload = Bytes::from(vec![0; MAX_DECOMPRESSED_CHUNK_BYTES + 1]);
        assert!(matches!(
            PumpFile::encode_chunk(payload, &()),
            Err(ChunkWritingError::IoError(err)) if err.kind() == io::ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn pump_frames_work_with_both_generations_of_the_codec()
    -> Result<(), Box<dyn std::error::Error>> {
        use ruzstd::{
            decoding::StreamingDecoder,
            encoding::{CompressionLevel, compress_to_vec},
        };
        use std::io::Read;

        for payload in [
            Bytes::from_static(b"PCHK\x01"),
            noise(17, 147_031),
            Bytes::from(vec![31; 240_000]),
            noise(39, 341),
        ] {
            let modern = PumpFile::encode_chunk(payload.clone(), &())?;
            let mut header = modern.as_ref();
            assert_eq!(header.get_u32() as usize, payload.len());
            assert_eq!(header.get_u64(), xxh64(&payload, 0));
            let mut restored = Vec::new();
            StreamingDecoder::new(header)?.read_to_end(&mut restored)?;
            assert_eq!(restored.as_slice(), payload.as_ref());

            let mut legacy = modern[..CHUNK_FRAME_HEADER_BYTES].to_vec();
            legacy.extend_from_slice(&compress_to_vec(
                payload.as_ref(),
                CompressionLevel::Fastest,
            ));
            assert_eq!(PumpFile::decode_chunk(legacy.into())?, payload);
            assert_eq!(PumpFile::decode_chunk(modern)?, payload);
        }
        Ok(())
    }

    #[test]
    fn pump_rejects_a_frame_larger_than_its_declared_size() -> Result<(), ChunkWritingError> {
        let mut data = PumpFile::encode_chunk(Bytes::from(vec![42; 4096]), &())?.to_vec();
        data[..4].copy_from_slice(&1u32.to_be_bytes());
        assert!(PumpFile::decode_chunk(data.into()).is_err());
        Ok(())
    }

    #[test]
    fn corrupt_chunk_payload_fails_checksum() {
        let payload = Bytes::from(vec![42u8; 256]);
        let mut encoded = PumpFile::encode_chunk(payload, &()).unwrap().to_vec();
        encoded[4] ^= 0xFF;
        assert!(PumpFile::decode_chunk(encoded.into()).is_err());
    }

    #[test]
    fn pump_rejects_invalid_slots_and_reads_neighbors_without_rewriting()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let path = dir.path().join("r.0.0.pump");
        let start = HEADER_SECTORS;
        let mut image = Vec::with_capacity(HEADER_BYTES + SECTOR_BYTES * 5);
        image.put_slice(&SIGNATURE);
        image.resize(SECTOR_BYTES, 0);
        let payload = Bytes::from_static(b"healthy neighbor");
        let encoded = PumpFile::encode_chunk(payload.clone(), &())?;
        for (offset, length) in [
            (start - 1, 16),
            (start, 700),
            (start + 1, 50),
            (start + 2, 30),
            (start + 3, encoded.len() as u32),
            (start + 4, SECTOR_BYTES as u32 + 1),
            (start + 4, 0),
        ] {
            image.put_u32(offset);
            image.put_u32(length);
        }
        image.resize(HEADER_BYTES + SECTOR_BYTES * 3, 0);
        image.extend_from_slice(&encoded);
        image.resize(HEADER_BYTES + SECTOR_BYTES * 5, 0);
        std::fs::write(&path, &image)?;

        let mut region = PumpFile::open(&path, Vector2::new(0, 0))?;
        for index in [0, 1, 2, 3, 5, 6] {
            assert!(region.has_chunk(index));
            assert!(region.read_chunk(index).is_err());
        }
        assert!(!region.has_chunk(7));
        assert!(region.read_chunk(7)?.is_none());
        let raw = region.read_chunk(4)?.ok_or("lost neighboring record")?;
        assert_eq!(PumpFile::decode_chunk(raw)?, payload);
        assert!(region.delete_chunk(4).is_err());
        region.stage_chunk(8, encoded);
        assert!(region.flush(true).is_err());
        assert_eq!(std::fs::read(&path)?, image);
        Ok(())
    }

    #[test]
    fn sparse_pump_ranges_bound_memory_and_refuse_a_wrapping_tail() -> io::Result<()> {
        let mut runs = FreeRuns::from_ranges(
            HEADER_SECTORS,
            vec![
                (u32::MAX - 3, u32::MAX),
                (HEADER_SECTORS + 1, HEADER_SECTORS + 2),
            ],
        );
        assert_eq!(runs.allocate(1)?, HEADER_SECTORS);
        assert_eq!(runs.allocate(2)?, HEADER_SECTORS + 2);
        assert!(runs.allocate(u32::MAX).is_err());
        assert_eq!(runs.allocate(1)?, HEADER_SECTORS + 4);
        Ok(())
    }

    #[test]
    fn sync_failure_keeps_live_sectors_allocated_for_retry() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let mut region = PumpFile::open(&path, Vector2::new(0, 0)).unwrap();
        region.stage_chunk(
            0,
            PumpFile::encode_chunk(Bytes::from(vec![1; 64]), &()).unwrap(),
        );
        region.flush(false).unwrap();
        let expected = Bytes::from(vec![2; 64]);
        region.stage_chunk(0, PumpFile::encode_chunk(expected.clone(), &()).unwrap());

        let syncs = std::cell::Cell::new(0);
        assert!(
            region
                .flush_with_sync(true, |file| {
                    syncs.set(syncs.get() + 1);
                    if syncs.get() == 2 {
                        Err(std::io::Error::other("header sync failed"))
                    } else {
                        file.sync_data()
                    }
                })
                .is_err()
        );
        assert!(region.has_staged());
        assert!(super::journal::path(&path).is_file());
        region.flush(false).unwrap();
        assert!(!super::journal::path(&path).exists());
        region.stage_chunk(
            1,
            PumpFile::encode_chunk(Bytes::from(vec![3; 64]), &()).unwrap(),
        );
        region.flush(false).unwrap();

        let reopened = PumpFile::open(&path, Vector2::new(0, 0)).unwrap();
        assert_eq!(
            PumpFile::decode_chunk(reopened.read_chunk(0).unwrap().unwrap()).unwrap(),
            expected
        );
        assert_no_overlap(&reopened);
    }

    #[test]
    fn an_interrupted_first_payload_leaves_a_readable_empty_header() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let pos = Vector2::new(0, 0);
        let mut region = PumpFile::open(&path, pos).unwrap();
        let file = region.file().unwrap();
        crate::chunk::io::write_all_at(file, b"unpublished payload", HEADER_BYTES as u64).unwrap();
        drop(region);

        let mut recovered = PumpFile::open(&path, pos).unwrap();
        assert!(recovered.read_chunk(0).unwrap().is_none());
        let expected = Bytes::from_static(b"committed payload");
        recovered.stage_chunk(0, PumpFile::encode_chunk(expected.clone(), &()).unwrap());
        recovered.flush(true).unwrap();
        assert_eq!(
            PumpFile::decode_chunk(recovered.read_chunk(0).unwrap().unwrap()).unwrap(),
            expected,
        );
    }

    #[test]
    fn rewritten_chunks_reuse_sectors_and_survive_reopening() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("r.-1.2.pump");
        let mut expected = vec![None; CHUNK_COUNT];
        let mut region = PumpFile::open(&path, Vector2::new(-1, 2)).unwrap();

        for round in 0..6u64 {
            for index in (0..CHUNK_COUNT).step_by(37) {
                let len = 100 + ((index as u64 * 7919 + round * 104_729) % 4_000) as usize;
                let nbt = noise(index as u64 ^ (round << 32), len);
                region.stage_chunk(index, PumpFile::encode_chunk(nbt.clone(), &()).unwrap());
                expected[index] = Some(nbt);
            }
            region.flush(false).unwrap();
            assert_no_overlap(&region);
        }
        let file_len = std::fs::metadata(&path).unwrap().len();

        let reopened = PumpFile::open(&path, Vector2::new(-1, 2)).unwrap();
        for (index, nbt) in expected.iter().enumerate() {
            let read = reopened
                .read_chunk(index)
                .unwrap()
                .map(|raw| PumpFile::decode_chunk(raw).unwrap());
            assert_eq!(read.as_ref(), nbt.as_ref(), "chunk {index}");
        }
        let live: u64 = expected.iter().flatten().map(|nbt| nbt.len() as u64).sum();
        assert!(
            file_len < live * 3,
            "file {file_len} bytes for {live} live bytes"
        );
    }
}

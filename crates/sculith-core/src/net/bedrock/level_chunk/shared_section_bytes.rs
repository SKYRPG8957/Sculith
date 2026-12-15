//! Intern identical, immutable Bedrock terrain payloads across chunk owners.
//! No mutable palette, actor data, world identity, or chunk is kept here.
use bytes::Bytes;
use std::{collections::VecDeque, sync::Mutex};

const SHARDS: usize = 32;
const MAX_SECTION_BYTES: usize = 4096;
const MAX_SHARD_BYTES: usize = 8192;
const MAX_SHARD_ENTRIES: usize = 16;

struct Entry {
    hash: u64,
    bytes: Bytes,
}

struct Shard {
    entries: VecDeque<Entry>,
    retained_bytes: usize,
}

/// The pool pins at most 256 KiB of payload and 512 entries process-wide.
/// Readers retaining an old frame are independent of its eviction here.
pub(super) struct SharedSectionBytes {
    shards: [Mutex<Shard>; SHARDS],
}

impl SharedSectionBytes {
    pub(super) const fn new() -> Self {
        Self {
            shards: [const {
                Mutex::new(Shard {
                    entries: VecDeque::new(),
                    retained_bytes: 0,
                })
            }; SHARDS],
        }
    }

    pub(super) fn intern(&self, hash: u64, data: Vec<u8>) -> Bytes {
        if data.is_empty() || data.len() > MAX_SECTION_BYTES {
            return owned(data);
        }

        // Exact interning is optional; never block a chunk encode on another
        // encoder. The protocol hash is an index, not a proof of equality.
        let Ok(mut shard) = self.shards[hash as usize % SHARDS].try_lock() else {
            return owned(data);
        };
        if let Some(entry) = shard
            .entries
            .iter()
            .find(|entry| entry.hash == hash && entry.bytes.as_ref() == data.as_slice())
        {
            return entry.bytes.clone();
        }

        while shard.entries.len() >= MAX_SHARD_ENTRIES
            || shard.retained_bytes > MAX_SHARD_BYTES - data.len()
        {
            let Some(oldest) = shard.entries.pop_front() else {
                break;
            };
            shard.retained_bytes -= oldest.bytes.len();
        }
        let bytes = owned(data);
        shard.retained_bytes += bytes.len();
        shard.entries.push_back(Entry {
            hash,
            bytes: bytes.clone(),
        });
        bytes
    }
}

fn owned(data: Vec<u8>) -> Bytes {
    Bytes::from(data.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn repeated_frame_payloads_share_one_backing_allocation() {
        let baseline: Vec<_> = (0..4096).map(|_| owned(vec![23; 128])).collect();
        let baseline_buffers: HashSet<_> = baseline.iter().map(|bytes| bytes.as_ptr()).collect();
        assert_eq!(baseline_buffers.len(), 4096);

        let pool = SharedSectionBytes::new();
        let retained: Vec<_> = (0..4096).map(|_| pool.intern(15, vec![23; 128])).collect();
        assert!(retained.iter().all(|bytes| bytes.as_ref() == [23; 128]));
        let distinct: HashSet<_> = retained.iter().map(|bytes| bytes.as_ptr()).collect();
        assert_eq!(distinct.len(), 1);
    }

    #[test]
    fn identical_hash_never_aliases_different_contents() {
        let pool = SharedSectionBytes::new();
        let first = pool.intern(11, vec![1, 2, 3]);
        let second = pool.intern(11, vec![1, 4, 3]);
        assert_eq!(first.as_ref(), [1, 2, 3]);
        assert_eq!(second.as_ref(), [1, 4, 3]);
        assert_eq!(first.as_ptr(), pool.intern(11, vec![1, 2, 3]).as_ptr());
        assert_eq!(second.as_ptr(), pool.intern(11, vec![1, 4, 3]).as_ptr());
    }

    #[test]
    fn eviction_respects_entry_and_byte_caps_without_touching_outstanding_frames()
    -> Result<(), &'static str> {
        let pool = SharedSectionBytes::new();
        let original = pool.intern(0, vec![1; MAX_SECTION_BYTES]);
        for i in 0..32 {
            pool.intern(0, vec![2 + i; MAX_SECTION_BYTES]);
        }
        {
            let shard = pool.shards[0].lock().map_err(|_| "poisoned test shard")?;
            assert!(shard.retained_bytes <= MAX_SHARD_BYTES);
            assert!(
                !shard
                    .entries
                    .iter()
                    .any(|entry| entry.bytes.as_ptr() == original.as_ptr())
            );
        }
        assert_eq!(original.as_ref(), vec![1; MAX_SECTION_BYTES]);
        for i in 0..32 {
            pool.intern(0, vec![i; 4]);
        }
        let shard = pool.shards[0].lock().map_err(|_| "poisoned test shard")?;
        assert_eq!(shard.entries.len(), MAX_SHARD_ENTRIES);
        assert_eq!(shard.retained_bytes, MAX_SHARD_ENTRIES * 4);
        Ok(())
    }

    #[test]
    fn oversized_or_busy_shard_falls_back_to_uncached_ownership() -> Result<(), &'static str> {
        let pool = SharedSectionBytes::new();
        let big = pool.intern(0, vec![4; MAX_SECTION_BYTES + 1]);
        let big_copy = pool.intern(0, vec![4; MAX_SECTION_BYTES + 1]);
        assert_eq!(big, big_copy);
        assert_ne!(big.as_ptr(), big_copy.as_ptr());
        let saved = pool.intern(0, vec![3; 32]);
        let shard = pool.shards[0].lock().map_err(|_| "poisoned test shard")?;
        let bypassed = pool.intern(0, vec![3; 32]);
        assert_eq!(saved, bypassed);
        assert_ne!(saved.as_ptr(), bypassed.as_ptr());
        assert_eq!(shard.entries.len(), 1);
        Ok(())
    }
}

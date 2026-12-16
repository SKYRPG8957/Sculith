use std::{
    collections::VecDeque,
    hash::Hasher,
    io::Error,
    sync::{LazyLock, Mutex},
};

use bytes::Bytes;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use sculith_protocol::bedrock::client::client_cache_miss_response::{
    CClientCacheMissResponse, MissingBlobData,
};

use super::level_chunk::ChunkBlob;

/// Maximum bytes retained per client for cached terrain.
pub(super) const MAX_BLOB_CACHE_BYTES: usize = 16 * 1024 * 1024;

const SHARED_REPLY_SHARDS: usize = 64;
const SHARED_REPLY_BYTES_PER_SHARD: usize = 128 * 1024;
const SHARED_REPLIES_PER_SHARD: usize = 4;
const MIN_SHARED_REPLY_PAYLOAD: usize = 8 * 1024;

struct SharedReply {
    fingerprint: u64,
    blobs: Vec<MissingBlobData>,
    frame: Bytes,
    retained_bytes: usize,
}

static SHARED_REPLIES: LazyLock<[Mutex<VecDeque<SharedReply>>; SHARED_REPLY_SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::default()));

/// Reuses raw responses before per-viewer packet events and compression.
pub(super) fn share_blob_reply(packet: CClientCacheMissResponse) -> Result<Bytes, Error> {
    let encode = || {
        let mut frame = Vec::new();
        super::BedrockClient::write_raw_packet(&packet, &mut frame)?;
        Ok(Bytes::from(frame.into_boxed_slice()))
    };
    let payload_bytes = packet
        .missing_blobs
        .iter()
        .map(|blob| blob.blob_data.len())
        .sum::<usize>();
    if !(MIN_SHARED_REPLY_PAYLOAD..=SHARED_REPLY_BYTES_PER_SHARD / 2).contains(&payload_bytes) {
        return encode();
    }
    let mut hasher = FxHasher::default();
    for blob in &packet.missing_blobs {
        hasher.write_u64(blob.blob_id);
    }
    let fingerprint = hasher.finish();
    let shard = &SHARED_REPLIES[fingerprint as usize % SHARED_REPLY_SHARDS];
    let find = |replies: &VecDeque<SharedReply>| {
        replies
            .iter()
            .find(|reply| {
                reply.fingerprint == fingerprint
                    && reply.blobs.len() == packet.missing_blobs.len()
                    && reply
                        .blobs
                        .iter()
                        .zip(&packet.missing_blobs)
                        .all(|(prior, current)| {
                            prior.blob_id == current.blob_id
                                && prior.blob_data.len() == current.blob_data.len()
                                && (prior.blob_data.as_ptr() == current.blob_data.as_ptr()
                                    || prior.blob_data == current.blob_data)
                        })
            })
            .map(|reply| reply.frame.clone())
    };
    {
        let replies = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(frame) = find(&replies) {
            return Ok(frame);
        }
    }

    let frame = encode()?;
    let retained_bytes = payload_bytes
        + frame.len()
        + packet.missing_blobs.capacity() * size_of::<MissingBlobData>();
    if retained_bytes > SHARED_REPLY_BYTES_PER_SHARD {
        return Ok(frame);
    }
    let mut replies = shard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(frame) = find(&replies) {
        return Ok(frame);
    }
    let mut size = retained_bytes
        + replies
            .iter()
            .map(|reply| reply.retained_bytes)
            .sum::<usize>();
    while size > SHARED_REPLY_BYTES_PER_SHARD || replies.len() >= SHARED_REPLIES_PER_SHARD {
        let Some(previous) = replies.pop_front() else {
            break;
        };
        size -= previous.retained_bytes;
    }
    replies.push_back(SharedReply {
        fingerprint,
        blobs: packet.missing_blobs,
        frame: frame.clone(),
        retained_bytes,
    });
    Ok(frame)
}

const REPEATED_MISS_LIMIT: u8 = 32;
const PROBE_EVERY_BATCHES: u8 = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Promise {
    New,
    Reoffered,
    Answered,
}

struct Entry {
    blob: Bytes,
    /// Identifies this insertion in the queues; older queue entries of the hash are stale.
    seq: u64,
    promise: Promise,
}

/// Chunk blobs a client may still request by hash. Only answered blobs can be evicted.
#[derive(Default)]
pub struct BlobCache {
    blobs: FxHashMap<u64, Entry>,
    /// `(hash, seq)` of blobs the client has not answered yet, oldest first.
    unanswered: VecDeque<(u64, u64)>,
    /// `(hash, seq)` of answered blobs, oldest first.
    answered: VecDeque<(u64, u64)>,
    next_seq: u64,
    bytes: usize,
    repeated_misses: u8,
    probe_batch: u8,
}

impl BlobCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Some clients request the same data even after receiving it. Send
    /// complete columns inline in that case, with occasional hash batches
    /// so a working client cache can resume without reconnecting.
    pub(super) const fn use_hashes_for_next_batch(&mut self) -> bool {
        if self.repeated_misses < REPEATED_MISS_LIMIT {
            return true;
        }
        self.probe_batch = (self.probe_batch + 1) % PROBE_EVERY_BATCHES;
        self.probe_batch == 0
    }

    pub fn insert(&mut self, hash: u64, blob: Bytes) {
        let entry = (hash, blob);
        if self.can_store(std::iter::once(&entry)) {
            self.store_promised([entry]);
        }
    }

    pub(super) fn can_store<'a>(&self, blobs: impl Iterator<Item = &'a ChunkBlob> + Clone) -> bool {
        let free = MAX_BLOB_CACHE_BYTES.saturating_sub(self.bytes);
        let new_bytes = |(hash, blob): &ChunkBlob| {
            if self.blobs.contains_key(hash) {
                0
            } else {
                blob.len()
            }
        };
        if blobs.clone().map(new_bytes).fold(0, usize::saturating_add) <= free {
            return true;
        }

        let mut promised = FxHashSet::default();
        let mut required = blobs
            .filter(|(hash, _)| promised.insert(*hash))
            .map(new_bytes)
            .fold(0, usize::saturating_add)
            .saturating_sub(free);
        if required == 0 {
            return true;
        }
        for &(hash, seq) in &self.answered {
            if !promised.contains(&hash)
                && let Some(entry) = self.blobs.get(&hash).filter(|entry| entry.seq == seq)
            {
                required = required.saturating_sub(entry.blob.len());
                if required == 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Caller checks room under the same cache guard before queueing the hashes.
    pub(super) fn store_promised(&mut self, blobs: impl IntoIterator<Item = ChunkBlob>) {
        for (hash, blob) in blobs {
            self.record_promise(hash, blob);
        }
        self.compact();
        self.evict_answered();
    }

    fn record_promise(&mut self, hash: u64, blob: Bytes) {
        let seq = self.take_seq();
        // Equal hash means equal content. A new chunk may get it requested again, so an
        // answered copy goes back to waiting for an answer
        if let Some(entry) = self.blobs.get_mut(&hash) {
            if entry.promise == Promise::Answered {
                entry.promise = Promise::Reoffered;
                entry.seq = seq;
                self.unanswered.push_back((hash, seq));
            }
            return;
        }
        self.bytes += blob.len();
        self.blobs.insert(
            hash,
            Entry {
                blob,
                seq,
                promise: Promise::New,
            },
        );
        self.unanswered.push_back((hash, seq));
    }

    #[must_use]
    pub fn get(&self, hash: u64) -> Option<&Bytes> {
        self.blobs.get(&hash).map(|entry| &entry.blob)
    }

    /// The client reported the blob as held (`Found Ids`), so it is not requested again.
    pub fn remove(&mut self, hash: u64) {
        if self.discard(hash) {
            self.repeated_misses = 0;
            self.probe_batch = 0;
        }
    }

    fn discard(&mut self, hash: u64) -> bool {
        if let Some(entry) = self.blobs.remove(&hash) {
            self.bytes -= entry.blob.len();
            return true;
        }
        false
    }

    /// The blob was served on a miss, so it is the first to go when the cache is full.
    pub fn mark_answered(&mut self, hash: u64) {
        let seq = self.take_seq();
        let Some(entry) = self.blobs.get_mut(&hash) else {
            return;
        };
        if entry.promise == Promise::Answered {
            return;
        }
        // Count a miss only after we advertised the same served hash again.
        // First visits and duplicate status packets are not evidence of cache loss.
        if entry.promise == Promise::Reoffered {
            self.repeated_misses = self.repeated_misses.saturating_add(1);
        }
        entry.promise = Promise::Answered;
        entry.seq = seq;
        self.answered.push_back((hash, seq));
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.blobs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blobs.is_empty()
    }

    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    const fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// Removed and re-queued hashes leave stale queue entries; drop them once they
    /// outnumber the live blobs, which leaves at most one entry per blob.
    fn compact(&mut self) {
        let limit = 2 * self.blobs.len() + 64;
        let blobs = &self.blobs;
        for queue in [&mut self.unanswered, &mut self.answered] {
            if queue.len() > limit {
                queue.retain(|&(hash, seq)| blobs.get(&hash).is_some_and(|e| e.seq == seq));
            }
        }
    }

    fn evict_answered(&mut self) {
        while self.bytes > MAX_BLOB_CACHE_BYTES {
            let Some((hash, seq)) = self.answered.pop_front() else {
                break;
            };
            if self.blobs.get(&hash).is_some_and(|e| e.seq == seq) {
                self.discard(hash);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(size: usize) -> Bytes {
        Bytes::from(vec![0; size])
    }

    #[test]
    fn blob_response_reuse_checks_the_actual_payload() {
        let frame = |byte| {
            let packet = CClientCacheMissResponse {
                missing_blobs: vec![MissingBlobData {
                    blob_id: 12_345,
                    blob_data: Bytes::from(vec![byte; MIN_SHARED_REPLY_PAYLOAD]),
                }],
            };
            share_blob_reply(packet).unwrap()
        };
        let first = frame(7);
        assert_eq!(first.as_ptr(), frame(7).as_ptr());
        assert_ne!(first, frame(8));
        assert_eq!(first.as_ptr(), frame(7).as_ptr());
    }

    #[test]
    fn only_repeated_misses_switch_to_inline_and_a_real_hit_restores_hashes() {
        let mut cache = BlobCache::new();
        let limit = u64::from(REPEATED_MISS_LIMIT);
        for hash in 0..limit {
            cache.insert(hash, blob(32));
            cache.mark_answered(hash);
            cache.mark_answered(hash);
        }
        assert!(cache.use_hashes_for_next_batch());
        cache.insert(limit, blob(24));
        for hash in 0..limit {
            assert!(cache.use_hashes_for_next_batch());
            cache.insert(hash, blob(32));
            cache.mark_answered(hash);
        }
        cache.remove(limit + 1);
        for _ in 1..PROBE_EVERY_BATCHES {
            assert!(!cache.use_hashes_for_next_batch());
        }
        assert!(cache.use_hashes_for_next_batch());
        assert_eq!(cache.get(limit).map(Bytes::len), Some(24));
        cache.insert(0, blob(32));
        cache.remove(0);
        for _ in 0..PROBE_EVERY_BATCHES {
            assert!(cache.use_hashes_for_next_batch());
        }
    }

    #[test]
    fn reinserted_blob_is_not_evicted_through_its_stale_queue_entry() {
        let mut cache = BlobCache::new();
        cache.insert(1, blob(1));
        cache.mark_answered(1);
        cache.remove(1);
        cache.insert(2, blob(MAX_BLOB_CACHE_BYTES - 1));
        cache.mark_answered(2);
        cache.insert(1, blob(1));

        // Over the cap: 2 is older than the new copy of 1 and goes first
        cache.insert(3, blob(1));

        assert!(cache.get(2).is_none());
        assert!(cache.get(1).is_some());
        assert!(cache.get(3).is_some());
    }

    #[test]
    fn full_cache_preserves_unanswered_promises() {
        let mut cache = BlobCache::new();
        cache.insert(1, blob(MAX_BLOB_CACHE_BYTES));
        let extra = [(2, blob(1))];

        assert!(!cache.can_store(extra.iter()));
        cache.insert(2, extra[0].1.clone());
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert_eq!(cache.bytes(), MAX_BLOB_CACHE_BYTES);

        cache.mark_answered(1);
        assert!(cache.can_store(extra.iter()));
        cache.store_promised(extra);
        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
    }

    #[test]
    fn admission_counts_repeated_hashes_once_and_preserves_renewed_promises() {
        let mut cache = BlobCache::new();
        let saved = blob(MAX_BLOB_CACHE_BYTES - 2);
        cache.insert(1, saved.clone());
        cache.mark_answered(1);
        let repeated = blob(2);
        let fits = [(2, repeated.clone()), (2, repeated)];
        assert!(cache.can_store(fits.iter()));
        cache.store_promised(fits);

        let combined = [(1, saved), (3, blob(1))];
        assert!(!cache.can_store(combined.iter()));
        assert!(cache.can_store(combined[1..].iter()));
    }

    #[test]
    fn answered_blobs_are_evicted_before_unanswered_ones() {
        let mut cache = BlobCache::new();
        cache.insert(1, blob(MAX_BLOB_CACHE_BYTES / 2));
        cache.insert(2, blob(MAX_BLOB_CACHE_BYTES / 2));
        cache.mark_answered(2);

        cache.insert(3, blob(1));

        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert_eq!(cache.bytes(), MAX_BLOB_CACHE_BYTES / 2 + 1);
    }

    #[test]
    fn answered_blob_sent_again_is_not_evicted_first() {
        let mut cache = BlobCache::new();
        cache.insert(1, blob(MAX_BLOB_CACHE_BYTES / 2));
        cache.insert(2, blob(MAX_BLOB_CACHE_BYTES / 2));
        cache.mark_answered(2);
        cache.mark_answered(1);
        // A new chunk references 2 again before the client answered for it
        cache.insert(2, blob(MAX_BLOB_CACHE_BYTES / 2));

        cache.insert(3, blob(1));

        assert!(cache.get(1).is_none());
        assert!(cache.get(2).is_some());
    }

    #[test]
    fn queues_stay_bounded_when_a_common_hash_cycles() {
        let mut cache = BlobCache::new();
        cache.insert(0, blob(1));
        for _ in 0..1000 {
            cache.insert(1, blob(1));
            cache.remove(1);
        }

        assert!(cache.unanswered.len() <= 2 * cache.len() + 64 + 1);
    }
}

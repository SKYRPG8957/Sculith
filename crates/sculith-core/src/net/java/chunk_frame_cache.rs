use std::sync::{Mutex, PoisonError};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use sculith_data::packet::{CURRENT_MC_VERSION, LOWEST_SUPPORTED_MC_VERSION};
use sculith_protocol::{
    CompressionLevel, CompressionThreshold, PacketEncodeError, codec::var_int::VarInt,
    java::packet_encoder::TCPNetworkEncoder, packet::MultiVersionJavaPacket,
};
use tokio::io::AsyncWrite;
use xxhash_rust::xxh64::xxh64;

use super::CChunkData;

const SHARDS: usize = 8;
const SHARD_BYTES: usize = 1024 * 1024;
const SHARD_ENTRIES: usize = 64;
const MIN_CHUNK_BYTES: usize = 4 * 1024;
const MAX_CHUNK_BYTES: usize = 256 * 1024;

static TERRAIN_FRAMES: [Mutex<FrameCache>; SHARDS] =
    [const { Mutex::new(FrameCache::new()) }; SHARDS];

#[derive(Clone, Copy, Eq, PartialEq)]
struct FrameKey {
    digest: u64,
    compression: (CompressionThreshold, CompressionLevel),
}

// The common one-byte packet id and two i32 coordinates vary even
// when the remaining terrain and lighting are identical. This split
// is only a storage optimization: both slices must match exactly.
const PREFIX: usize = 9;
const MAX_VARIANTS: usize = 128;

struct FrameEntry {
    key: FrameKey,
    tail: Box<[u8]>,
    variants: FxHashMap<[u8; PREFIX], Bytes>,
    bytes: usize,
}

struct FrameCache {
    entries: Vec<FrameEntry>,
    bytes: usize,
}

impl FrameCache {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: FrameKey, packet: &[u8]) -> Option<Bytes> {
        let (prefix, tail) = packet.split_first_chunk::<PREFIX>()?;
        let (index, frame) = self
            .entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, entry)| {
                if entry.key != key {
                    return None;
                }
                let frame = entry.variants.get(prefix)?;
                (entry.tail.as_ref() == tail).then(|| (i, frame.clone()))
            })?;
        let entry = self.entries.remove(index);
        self.entries.push(entry);
        Some(frame)
    }

    fn insert(&mut self, key: FrameKey, packet: &[u8], frame: &[u8]) {
        let Some((prefix, tail)) = packet.split_first_chunk::<PREFIX>() else {
            return;
        };
        let added = PREFIX + frame.len();
        if tail.len() + added > SHARD_BYTES || self.get(key, packet).is_some() {
            return;
        }
        let mut entry = if let Some(index) = self.entries.iter().rposition(|e| {
            e.key == key
                && e.variants.len() < MAX_VARIANTS
                && e.bytes + added <= SHARD_BYTES
                && e.tail.as_ref() == tail
        }) {
            let existing = self.entries.remove(index);
            self.bytes -= existing.bytes;
            existing
        } else {
            FrameEntry {
                key,
                // Avoid pinning a larger plugin-owned allocation.
                tail: tail.into(),
                variants: FxHashMap::default(),
                bytes: tail.len(),
            }
        };
        entry
            .variants
            .insert(*prefix, Bytes::copy_from_slice(frame));
        entry.bytes += added;
        while self.bytes + entry.bytes > SHARD_BYTES || self.entries.len() >= SHARD_ENTRIES {
            self.bytes -= self.entries.remove(0).bytes;
        }
        self.bytes += entry.bytes;
        self.entries.push(entry);
    }
}

fn frame_key(
    packet: &[u8],
    compression: (CompressionThreshold, CompressionLevel),
) -> (FrameKey, usize) {
    let digest = xxh64(&packet[PREFIX..], 0);
    // Spread different positions over the shards even for uniform terrain.
    let shard = (xxh64(&packet[..PREFIX], digest) % SHARDS as u64) as usize;
    (
        FrameKey {
            digest,
            compression,
        },
        shard,
    )
}

pub(super) fn frame_packet<W: AsyncWrite + Unpin>(
    writer: &mut TCPNetworkEncoder<W>,
    packet: &Bytes,
    out: &mut Vec<u8>,
    compression: (CompressionThreshold, CompressionLevel),
) -> Result<(), PacketEncodeError> {
    if !(MIN_CHUNK_BYTES..=MAX_CHUNK_BYTES).contains(&packet.len())
        || packet.len() < compression.0
        || !VarInt::decode(&mut packet.as_ref()).is_ok_and(|id| {
            id.0 == CChunkData::to_id(CURRENT_MC_VERSION)
                || id.0 == CChunkData::to_id(LOWEST_SUPPORTED_MC_VERSION)
        })
    {
        return writer.frame_packet(packet, out);
    }

    let (key, index) = frame_key(packet, compression);
    let shard = &TERRAIN_FRAMES[index];
    let cached = shard
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(key, packet);
    tracing::trace!(
        target: "sculith::terrain",
        edition = "java",
        phase = "frame",
        cache_hit = cached.is_some(),
        payload_bytes = packet.len(),
        "Framing compressed terrain"
    );
    if let Some(frame) = cached {
        out.extend_from_slice(&frame);
        return Ok(());
    }

    let start = out.len();
    writer.frame_packet(packet, out)?;
    // Frame bytes are still plaintext. Each writer encrypts its own stream.
    shard
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, packet, &out[start..]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_checks_payload_and_codec_and_evicts_by_bytes() {
        let key = FrameKey {
            digest: 0,
            compression: (256, 4),
        };
        let mut cache = FrameCache::new();
        let first = vec![1; SHARD_BYTES / 2];
        let second = vec![2; SHARD_BYTES / 2];
        cache.insert(key, &first, b"first frame");
        assert_eq!(cache.get(key, &first).as_deref(), Some(&b"first frame"[..]));
        assert!(cache.get(key, &second).is_none());
        assert!(
            cache
                .get(
                    FrameKey {
                        compression: (256, 6),
                        ..key
                    },
                    &first
                )
                .is_none()
        );
        cache.insert(key, &second, b"second frame");
        assert!(cache.get(key, &first).is_none());
        assert_eq!(
            cache.get(key, &second).as_deref(),
            Some(&b"second frame"[..])
        );
        assert!(cache.bytes <= SHARD_BYTES);
    }

    #[test]
    fn shared_terrain_keeps_distinct_frames_for_each_column_and_edit()
    -> Result<(), PacketEncodeError> {
        let compression = (256, 4);
        let mut cache = FrameCache::new();
        let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
        writer.set_compression(compression);
        let mut packet = Vec::new();
        VarInt(CChunkData::to_id(CURRENT_MC_VERSION))
            .encode(&mut packet)
            .map_err(|err| PacketEncodeError::Message(err.to_string()))?;
        packet.resize(52 * 1024, 0xff);
        let offset = packet.len() - 1;
        let mut expected = Vec::new();
        // Deliberately reuse the same digest for an edit at the same coordinates.
        let key = FrameKey {
            digest: 77,
            compression,
        };
        for (x, last) in [(-32i32, 0xff), (7, 0xff), (-32, 0x7f)] {
            packet[1..5].copy_from_slice(&x.to_be_bytes());
            packet[offset] = last;
            let data = Bytes::copy_from_slice(&packet);
            assert!(cache.get(key, &data).is_none());
            let mut frame = Vec::new();
            writer.frame_packet(&data, &mut frame)?;
            cache.insert(key, &data, &frame);
            expected.push((data, frame));
        }
        assert_eq!(cache.entries.len(), 2);
        let retained = 2 * (packet.len() - PREFIX)
            + expected
                .iter()
                .map(|(_, frame)| PREFIX + frame.len())
                .sum::<usize>();
        assert_eq!(cache.bytes, retained);
        for (data, frame) in expected.iter().rev().cycle().take(12) {
            assert_eq!(cache.get(key, data).as_deref(), Some(frame.as_slice()));
            cache.insert(key, data, frame);
        }
        assert_eq!(cache.bytes, retained);
        Ok(())
    }

    #[test]
    fn shared_columns_bound_groups_and_evict_old_positions() {
        let mut cache = FrameCache::new();
        let mut packet = vec![0; MIN_CHUNK_BYTES];
        let key = FrameKey {
            digest: 5,
            compression: (256, 4),
        };
        for n in 0..=MAX_VARIANTS * SHARD_ENTRIES {
            let coord = n.to_be_bytes();
            packet[..coord.len()].copy_from_slice(&coord);
            cache.insert(key, &packet, &coord);
        }
        assert_eq!(cache.entries.len(), SHARD_ENTRIES);
        assert!(
            cache
                .entries
                .iter()
                .all(|entry| entry.variants.len() <= MAX_VARIANTS)
        );
        assert!(cache.bytes <= SHARD_BYTES);
        assert!(cache.get(key, &packet).is_some());
        packet.fill(0);
        assert!(cache.get(key, &packet).is_none());
    }

    #[test]
    fn cached_terrain_preserves_wire_bytes_on_another_writer() -> Result<(), PacketEncodeError> {
        let mut packet = Vec::new();
        VarInt(CChunkData::to_id(CURRENT_MC_VERSION))
            .encode(&mut packet)
            .map_err(|error| PacketEncodeError::Message(error.to_string()))?;
        packet.resize(64 * 1024, 71);
        let packet = Bytes::from(packet);

        for compression in [(256, 4), (256, 6), (128 * 1024, 4)] {
            let mut reference = TCPNetworkEncoder::new(tokio::io::sink());
            reference.set_compression(compression);
            let mut expected = b"earlier packet".to_vec();
            reference.frame_packet(&packet, &mut expected)?;
            for _ in 0..2 {
                let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
                writer.set_compression(compression);
                let mut out = b"earlier packet".to_vec();
                frame_packet(&mut writer, &packet, &mut out, compression)?;
                assert_eq!(out, expected);
            }
            let (key, shard) = frame_key(&packet, compression);
            let cached = TERRAIN_FRAMES[shard]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key, &packet);
            assert_eq!(cached.is_some(), packet.len() >= compression.0);
        }
        Ok(())
    }
}

use std::sync::{Mutex, PoisonError};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use sculith_data::packet::{CURRENT_MC_VERSION, LOWEST_SUPPORTED_MC_VERSION};
use sculith_protocol::{
    CompressionLevel, CompressionThreshold, PacketEncodeError,
    codec::var_int::VarInt,
    java::packet_encoder::{SharedFrame, TCPNetworkEncoder},
    packet::MultiVersionJavaPacket,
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
// never authorizes a hit on a digest alone.
const PREFIX: usize = 9;
const MAX_VARIANTS: usize = 128;
const SHARE_AFTER: usize = 4;

enum Reuse {
    Exact(Bytes),
    Shared(SharedFrame<PREFIX>),
    Prepare,
    Miss,
}

struct FrameEntry {
    key: FrameKey,
    tail: Box<[u8]>,
    variants: FxHashMap<[u8; PREFIX], Bytes>,
    shared: Option<SharedFrame<PREFIX>>,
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

    fn find(&mut self, key: FrameKey, packet: &[u8], allow_shared: bool) -> Reuse {
        let Some((prefix, tail)) = packet.split_first_chunk::<PREFIX>() else {
            return Reuse::Miss;
        };
        let hit = self
            .entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, entry)| {
                if entry.key != key {
                    return None;
                }
                let exact = entry.variants.get(prefix);
                if exact.is_none() && (!allow_shared || entry.variants.len() < SHARE_AFTER) {
                    return None;
                }
                if entry.tail.as_ref() != tail {
                    return None;
                }
                let result = exact.cloned().map_or_else(
                    || entry.shared.clone().map_or(Reuse::Prepare, Reuse::Shared),
                    Reuse::Exact,
                );
                Some((i, result))
            });
        let Some((index, result)) = hit else {
            return Reuse::Miss;
        };
        let entry = self.entries.remove(index);
        self.entries.push(entry);
        result
    }

    fn get(&mut self, key: FrameKey, packet: &[u8]) -> Option<Bytes> {
        match self.find(key, packet, false) {
            Reuse::Exact(frame) => Some(frame),
            _ => None,
        }
    }

    fn lookup(&mut self, key: FrameKey, packet: &[u8]) -> Reuse {
        self.find(key, packet, true)
    }

    fn remember_shared(&mut self, key: FrameKey, tail: &[u8], shared: SharedFrame<PREFIX>) {
        // Another writer could have replaced the entry while we compressed.
        let added = shared.retained_bytes();
        let Some(index) = self.entries.iter().rposition(|entry| {
            entry.key == key
                && entry.shared.is_none()
                && entry.bytes + added <= SHARD_BYTES
                && entry.tail.as_ref() == tail
        }) else {
            return;
        };
        let mut entry = self.entries.remove(index);
        self.bytes -= entry.bytes;
        entry.bytes += added;
        entry.shared = Some(shared);
        self.retain(entry);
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
                shared: None,
                bytes: tail.len(),
            }
        };
        entry
            .variants
            .insert(*prefix, Bytes::copy_from_slice(frame));
        entry.bytes += added;
        self.retain(entry);
    }

    fn retain(&mut self, entry: FrameEntry) {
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
        || writer.compression_configuration() != Some(compression)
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
        .lookup(key, packet);
    tracing::trace!(
        target: "sculith::terrain",
        edition = "java",
        phase = "frame",
        cache_hit = matches!(cached, Reuse::Exact(_) | Reuse::Shared(_)),
        payload_bytes = packet.len(),
        "Framing compressed terrain"
    );
    if let Some((prefix, tail)) = packet.split_first_chunk::<PREFIX>() {
        match cached {
            Reuse::Exact(frame) => {
                out.extend_from_slice(&frame);
                return Ok(());
            }
            Reuse::Shared(frame) => {
                frame.append(prefix, out);
                return Ok(());
            }
            Reuse::Prepare => {
                if let Some(frame) = writer.shared_frame(tail) {
                    frame.append(prefix, out);
                    shard
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remember_shared(key, tail, frame);
                    return Ok(());
                }
            }
            Reuse::Miss => {}
        }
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
    fn shared_stream_is_limited_to_identical_terrain_and_codec()
    -> Result<(), Box<dyn std::error::Error>> {
        let compression = (256, 4);
        let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
        writer.set_compression(compression);
        let mut cache = FrameCache::new();
        let key = FrameKey {
            digest: 123,
            compression,
        };
        let mut packet = vec![54; MIN_CHUNK_BYTES];
        for n in 0..SHARE_AFTER {
            packet[1..5].copy_from_slice(&(n as i32).to_be_bytes());
            assert!(matches!(cache.lookup(key, &packet), Reuse::Miss));
            cache.insert(key, &packet, b"encoded");
        }
        packet[1..5].copy_from_slice(&(-1i32).to_be_bytes());
        assert!(matches!(cache.lookup(key, &packet), Reuse::Prepare));
        let tail = &packet[PREFIX..];
        let shared = writer.shared_frame(tail).ok_or("no shared frame")?;
        let before = cache.bytes;
        cache.remember_shared(key, tail, shared.clone());
        assert_eq!(cache.bytes, before + shared.retained_bytes());
        assert!(matches!(cache.lookup(key, &packet), Reuse::Shared(_)));
        assert!(matches!(
            cache.lookup(
                FrameKey {
                    compression: (256, 6),
                    ..key
                },
                &packet
            ),
            Reuse::Miss
        ));
        packet[PREFIX] ^= 1;
        assert!(matches!(cache.lookup(key, &packet), Reuse::Miss));
        // A slow compressor cannot install an old suffix for a replacement entry.
        let mut other = FrameCache::new();
        for n in 0..SHARE_AFTER {
            packet[1..5].copy_from_slice(&(n as i32).to_be_bytes());
            other.insert(key, &packet, b"other");
        }
        packet[PREFIX] ^= 1;
        other.remember_shared(key, &packet[PREFIX..], shared);
        assert!(other.entries.iter().all(|e| e.shared.is_none()));
        Ok(())
    }

    #[test]
    fn compressed_columns_decode_with_their_own_coordinates_and_light()
    -> Result<(), Box<dyn std::error::Error>> {
        use flate2::bufread::ZlibDecoder;
        use std::io::Read;

        let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
        let compression = (256, 4);
        writer.set_compression(compression);
        let mut packet = vec![0xff; 52_369];
        packet[0] = u8::try_from(CChunkData::to_id(CURRENT_MC_VERSION))?;
        let mut out = Vec::new();
        let mut shared = 0;
        for n in -64i32..64 {
            packet[1..5].copy_from_slice(&n.to_be_bytes());
            packet[5..9].copy_from_slice(&(-n).to_be_bytes());
            packet[321] = u8::from(n == 55);
            out.clear();
            frame_packet(
                &mut writer,
                &Bytes::copy_from_slice(&packet),
                &mut out,
                compression,
            )?;
            let mut wire = out.as_slice();
            let len = usize::try_from(VarInt::decode(&mut wire)?.0)?;
            assert_eq!(wire.len(), len);
            assert_eq!(usize::try_from(VarInt::decode(&mut wire)?.0)?, packet.len());
            if wire.get(2..7) == Some(&[0, 9, 0, 0xf6, 0xff]) {
                shared += 1;
            }
            let mut decoded = Vec::new();
            ZlibDecoder::new(&mut wire).read_to_end(&mut decoded)?;
            assert!(wire.is_empty());
            assert_eq!(decoded, packet);
        }
        assert!(shared > 0);
        Ok(())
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

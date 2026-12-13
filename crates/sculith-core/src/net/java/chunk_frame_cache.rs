use std::sync::{Mutex, PoisonError};

use bytes::Bytes;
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

struct FrameEntry {
    key: FrameKey,
    packet: Box<[u8]>,
    frame: Bytes,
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
        let index = self
            .entries
            .iter()
            .rposition(|entry| entry.key == key && entry.packet.as_ref() == packet)?;
        let entry = self.entries.remove(index);
        let frame = entry.frame.clone();
        self.entries.push(entry);
        Some(frame)
    }

    fn insert(&mut self, key: FrameKey, packet: &[u8], frame: &[u8]) {
        let bytes = packet.len() + frame.len();
        if bytes > SHARD_BYTES || self.get(key, packet).is_some() {
            return;
        }
        while self.bytes + bytes > SHARD_BYTES || self.entries.len() >= SHARD_ENTRIES {
            let oldest = self.entries.remove(0);
            self.bytes -= oldest.packet.len() + oldest.frame.len();
        }
        self.entries.push(FrameEntry {
            key,
            // Copy the slice so a plugin's Bytes cannot pin a larger allocation.
            packet: packet.into(),
            frame: Bytes::copy_from_slice(frame),
        });
        self.bytes += bytes;
    }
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

    let digest = xxh64(packet, 0);
    let key = FrameKey {
        digest,
        compression,
    };
    let shard = &TERRAIN_FRAMES[(digest % SHARDS as u64) as usize];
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
            let digest = xxh64(&packet, 0);
            let key = FrameKey {
                digest,
                compression,
            };
            let cached = TERRAIN_FRAMES[(digest % SHARDS as u64) as usize]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key, &packet);
            assert_eq!(cached.is_some(), packet.len() >= compression.0);
        }
        Ok(())
    }
}

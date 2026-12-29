use std::{
    cell::Cell,
    collections::VecDeque,
    hash::{BuildHasher, RandomState},
    io::{Error, ErrorKind, Write},
    sync::{LazyLock, Mutex},
};

use bytes::Bytes;
use flate2::{Compression, write::DeflateEncoder};
#[cfg(not(target_family = "wasm"))]
use libdeflater::{CompressionLvl, Compressor};
use sculith_data::bedrock_packet::{
    BIOME_DEFINITION_LIST, CLIENT_CACHE_MISS_RESPONSE, CRAFTING_DATA, CREATIVE_CONTENT,
    ITEM_REGISTRY, JIGSAW_STRUCTURE_DATA, LEVEL_CHUNK, PLAYER_LIST, REMOVE_ACTOR, VOXEL_SHAPES,
};
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Status, compress_bound};

use crate::{
    CompressionLevel, CompressionThreshold,
    bedrock::{BEDROCK_GAME_PACKET, SubClient},
    codec::var_uint::VarUInt,
    ser::NetworkWriteExt,
};

// Match the history window to the largest batch retained in the thread-local workspace.
const BATCH_WINDOW_BITS: i32 = 14;
const SMALL_BATCH_MIN_SIZE: usize = 256;
const SMALL_BATCH_MAX_SIZE: usize = 8 * 1024;
const MAX_SHARED_TERRAIN_FRAME: usize = 64 * 1024;
const MIN_SHARED_FRAME: usize = 8193;

fn canonical_frame_header(packet: &[u8]) -> Option<i32> {
    match packet {
        [id @ 0..=0x7f, ..] => Some(i32::from(*id)),
        [first @ 0x80..=0xff, high @ 1..=0x7f, ..] => {
            Some(i32::from(*first & 0x7f) | (i32::from(*high) << 7))
        }
        _ => None,
    }
}

/// Section updates have a two-byte header. Exclude subclient and
/// non-canonical headers before considering a shared world batch.
#[must_use]
pub fn is_section_update(frame: &[u8]) -> bool {
    canonical_frame_header(frame) == Some(sculith_data::bedrock_packet::UPDATE_SUB_CHUNK_BLOCKS)
}

/// A main-client removal contains only the one-byte header and a single
/// zigzag-encoded `VarLong`. Custom payloads and subclient headers keep their original path.
#[inline]
#[must_use]
pub fn is_canonical_actor_removal(frame: &[u8]) -> bool {
    use crate::codec::var_long::VarLong;

    let [id, continued @ .., last] = frame else {
        return false;
    };
    if i32::from(*id) != REMOVE_ACTOR {
        return false;
    }
    // Only bit 63 remains for the tenth byte. Shorter multi-byte values
    // end with a nonzero high group, and no byte before it may terminate.
    let valid_end = match frame.len() - 1 {
        1 => *last < 0x80,
        n if n < VarLong::MAX_SIZE.get() => (1..=0x7f).contains(last),
        n if n == VarLong::MAX_SIZE.get() => *last == 1,
        _ => false,
    };
    valid_end && continued.iter().all(|&byte| byte >= 0x80)
}

const fn shares_world_batch(header: i32) -> bool {
    use sculith_data::bedrock_packet::{
        ADD_ACTOR, MOVE_ACTOR_DELTA, MOVE_PLAYER, SET_ACTOR_MOTION, UPDATE_BLOCK,
        UPDATE_SUB_CHUNK_BLOCKS,
    };

    matches!(
        header,
        LEVEL_CHUNK
            | CLIENT_CACHE_MISS_RESPONSE
            | ADD_ACTOR
            | REMOVE_ACTOR
            | MOVE_PLAYER
            | MOVE_ACTOR_DELTA
            | SET_ACTOR_MOTION
            | UPDATE_BLOCK
            | UPDATE_SUB_CHUNK_BLOCKS
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchKind {
    Private,
    World,
    Actors,
    Roster,
}

/// Encodes outgoing Bedrock game packets and batches them into compressed frames.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BedrockBatchEncoder {
    // compression and compression threshold
    compression: Option<(CompressionThreshold, CompressionLevel)>,
    prefixed_compression: bool,
}

impl Default for BedrockBatchEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl BedrockBatchEncoder {
    /// Includes length prefixes. Keep large roster runs within the wide DEFLATE workspace.
    pub const MAX_ROSTER_BATCH_BYTES: usize = MAX_SHARED_TERRAIN_FRAME;

    /// Bound large runs of spawns to one ordinary DEFLATE history window.
    pub const MAX_ACTOR_BATCH_BYTES: usize = 1 << BATCH_WINDOW_BITS;

    /// Creates a new uncompressed batch encoder.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            compression: None,
            prefixed_compression: true,
        }
    }

    /// Sets the compression threshold and Deflate level for batched frames.
    pub const fn set_compression(
        &mut self,
        compression_info: (CompressionThreshold, CompressionLevel),
    ) {
        self.compression = Some(compression_info);
    }

    /// Sets whether compressed batch frames include the 1-byte compression method prefix (`1.20.60+`).
    pub const fn set_prefixed_compression(&mut self, prefixed: bool) {
        self.prefixed_compression = prefixed;
    }

    /// Encodes a raw packet payload with the 14-bit Bedrock game packet header into a batch frame.
    pub fn write_game_packet(
        &self,
        packet_id: u16,
        sub_client_sender: SubClient,
        sub_client_target: SubClient,
        packet_payload: &[u8],
        writer: impl Write,
    ) -> Result<(), Error> {
        self.write_game_packets(
            &[(packet_id, packet_payload)],
            sub_client_sender,
            sub_client_target,
            writer,
        )
    }

    /// Applies the negotiated threshold to the complete length-prefixed batch.
    pub fn write_game_packets<P: AsRef<[u8]>>(
        &self,
        packets: &[(u16, P)],
        sender: SubClient,
        target: SubClient,
        writer: impl Write,
    ) -> Result<(), Error> {
        let sub_clients = ((sender as u32) << 10) | ((target as u32) << 12);
        let header = |id: u16| VarUInt((u32::from(id) | sub_clients) & 0x3fff);
        let mut size = 0;
        for (id, data) in packets {
            let len =
                u32::try_from(data.as_ref().len() + header(*id).written_size()).map_err(|_| {
                    Error::new(ErrorKind::InvalidInput, "Bedrock game packet is too long")
                })?;
            size += len as usize + VarUInt(len).written_size();
        }
        let write_frames = |out: &mut dyn Write| -> Result<(), Error> {
            for (id, data) in packets {
                let head = header(*id);
                let bytes = data.as_ref();
                let mut field = [0u8; 10];
                let mut dst = &mut field[..];
                let len = VarUInt((head.written_size() + bytes.len()) as u32);
                dst.write_var_uint(&len).map_err(Error::other)?;
                dst.write_var_uint(&head).map_err(Error::other)?;
                out.write_all(&field[..len.written_size() + head.written_size()])?;
                out.write_all(bytes)?;
            }
            Ok(())
        };
        self.write_batch(size, BatchKind::Private, write_frames, writer)
    }

    /// Writes length prefixes around packets that already contain a canonical Bedrock
    /// header. Returns false without writing if a header needs decoding and normalizing.
    pub fn try_write_framed_game_packets<'a>(
        &self,
        packets: impl Iterator<Item = &'a [u8]> + Clone,
        writer: impl Write,
    ) -> Result<bool, Error> {
        let mut size = 0;
        let mut world_frames = true;
        let mut actor_frames = true;
        let mut roster_frames = true;
        let mut has_removals = false;
        for packet in packets.clone() {
            // A canonical 14-bit header occupies one byte, or two with a nonzero high part.
            let Some(header) = canonical_frame_header(packet) else {
                return Ok(false);
            };
            world_frames &= shares_world_batch(header);
            actor_frames &= header == sculith_data::bedrock_packet::ADD_ACTOR;
            has_removals |= header == REMOVE_ACTOR;
            roster_frames &= header == PLAYER_LIST;
            let len = u32::try_from(packet.len()).map_err(|_| {
                Error::new(ErrorKind::InvalidInput, "Bedrock game packet is too long")
            })?;
            size += packet.len() + VarUInt(len).written_size();
        }
        // Only small deflated batches share world frames. Do not parse
        // removal IDs when the batch cannot enter that cache.
        if world_frames && has_removals {
            world_frames = (SMALL_BATCH_MIN_SIZE..=SMALL_BATCH_MAX_SIZE).contains(&size)
                && packets.clone().all(|packet| {
                    packet.first() != Some(&(REMOVE_ACTOR as u8))
                        || is_canonical_actor_removal(packet)
                });
        }
        let kind = if actor_frames
            && (SMALL_BATCH_MAX_SIZE + 1..=Self::MAX_ACTOR_BATCH_BYTES).contains(&size)
            && packets.clone().nth(1).is_some()
        {
            BatchKind::Actors
        } else if world_frames {
            BatchKind::World
        } else if roster_frames && packets.clone().nth(1).is_some() {
            // Single skins already use LARGE_ROSTERS and the regular packet encoder.
            BatchKind::Roster
        } else {
            BatchKind::Private
        };
        self.write_batch(
            size,
            kind,
            |out| {
                let mut prefix = [0; 5];
                for packet in packets {
                    let len = VarUInt(packet.len() as u32);
                    prefix
                        .as_mut_slice()
                        .write_var_uint(&len)
                        .map_err(Error::other)?;
                    out.write_all(&prefix[..len.written_size()])?;
                    out.write_all(packet)?;
                }
                Ok(())
            },
            writer,
        )?;
        Ok(true)
    }

    /// Reuses encoded large terrain frames and blob responses for viewers with the same settings.
    /// Small game batches use the regular encoder. A miss follows that same wire path.
    pub fn try_share_large_terrain_frame(&self, frame: &[u8]) -> Result<Option<Bytes>, Error> {
        if !matches!(
            canonical_frame_header(frame),
            Some(LEVEL_CHUNK | CLIENT_CACHE_MISS_RESPONSE)
        ) {
            return Ok(None);
        }
        self.try_share_frame(frame, &LARGE_TERRAIN)
    }

    /// Reuses independently framed terrain, player lists and login data after packet translation.
    pub fn try_share_large_frame(&self, frame: &[u8]) -> Result<Option<Bytes>, Error> {
        if frame.len() < MIN_SHARED_FRAME {
            return Ok(None);
        }
        let cache = match canonical_frame_header(frame) {
            Some(LEVEL_CHUNK | CLIENT_CACHE_MISS_RESPONSE) => &*LARGE_TERRAIN,
            Some(PLAYER_LIST) => &*LARGE_ROSTERS,
            Some(
                BIOME_DEFINITION_LIST
                | CRAFTING_DATA
                | CREATIVE_CONTENT
                | ITEM_REGISTRY
                | JIGSAW_STRUCTURE_DATA
                | VOXEL_SHAPES,
            ) => &*LARGE_LOGIN_DATA,
            _ => return Ok(None),
        };
        self.try_share_frame(frame, cache)
    }

    fn try_share_frame(&self, frame: &[u8], cache: &LargeFrames) -> Result<Option<Bytes>, Error> {
        let Some((threshold, level)) = self.compression else {
            return Ok(None);
        };
        if threshold == 0
            || level == 0
            || !(MIN_SHARED_FRAME..=cache.max_frame).contains(&frame.len())
        {
            return Ok(None);
        }
        let batch_len = frame.len() + VarUInt(frame.len() as u32).written_size();
        if self.prefixed_compression && batch_len < threshold {
            return Ok(None);
        }
        // Pick a shard from the header and the start of the payload. A hit still
        // requires identical translated bytes and negotiated encoder settings.
        let index = cache.hasher.hash_one((frame.len(), &frame[..32])) as usize % cache.slots.len();
        let shard = &cache.slots[index];
        let cached_frame = |entries: &mut VecDeque<SharedFrame>| {
            let index = entries
                .iter()
                .position(|entry| entry.encoder == *self && entry.frame.as_ref() == frame)?;
            let entry = entries.remove(index)?;
            let encoded = entry.encoded.clone();
            entries.push_back(entry);
            Some(encoded)
        };
        let existing = {
            let mut entries = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cached_frame(&mut entries)
        };
        if let Some(encoded) = existing {
            return Ok(Some(encoded));
        }

        // Encoding can occupy this worker long enough to stall other viewers of the shard.
        let mut encoded = Vec::new();
        self.try_write_framed_game_packets(std::iter::once(frame), &mut encoded)?;
        let encoded = Bytes::from(encoded.into_boxed_slice());
        if encoded.len() <= cache.max_frame {
            let entry = SharedFrame {
                encoder: *self,
                frame: frame.into(),
                encoded: encoded.clone(),
            };
            let mut shard = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(encoded) = cached_frame(&mut shard) {
                return Ok(Some(encoded));
            }
            let mut size = entry.size() + shard.iter().map(SharedFrame::size).sum::<usize>();
            while (size > 2 * cache.max_frame || shard.len() >= LargeFrames::SHARD_ENTRIES)
                && let Some(evicted) = shard.pop_front()
            {
                size -= evicted.size();
            }
            shard.push_back(entry);
        }
        Ok(Some(encoded))
    }

    fn write_batch(
        &self,
        size: usize,
        kind: BatchKind,
        write_frames: impl FnOnce(&mut dyn Write) -> Result<(), Error>,
        mut writer: impl Write,
    ) -> Result<(), Error> {
        writer.write_all(&[BEDROCK_GAME_PACKET])?;
        let Some((threshold, level)) = self.compression else {
            return write_frames(&mut writer);
        };
        let compress = threshold > 0 && (size >= threshold || !self.prefixed_compression);
        if self.prefixed_compression {
            writer.write_all(&[if compress { 0 } else { 0xff }])?;
        }
        if !compress {
            return write_frames(&mut writer);
        }
        let wide = size > 1 << BATCH_WINDOW_BITS;
        if wide
            && (kind == BatchKind::Private
                || size > MAX_SHARED_TERRAIN_FRAME + VarUInt::MAX_SIZE.get())
        {
            let mut deflater = DeflateEncoder::new(writer, Compression::new(level.min(9)));
            write_frames(&mut deflater)?;
            deflater.finish()?;
            return Ok(());
        }
        // Raw DEFLATE streams must restart for every game batch. Reuse the
        // compressor workspace and coalesce small writes from a busy crowd.
        let small = level > 0 && (SMALL_BATCH_MIN_SIZE..=SMALL_BATCH_MAX_SIZE).contains(&size);
        thread_local! {
            #[cfg(not(target_family = "wasm"))]
            static SMALL_DEFLATER: Cell<Option<BatchDeflater>> = const { Cell::new(None) };
            static DEFLATER: Cell<Option<BatchDeflater>> = const { Cell::new(None) };
            static TERRAIN_DEFLATER: Cell<Option<BatchDeflater>> = const { Cell::new(None) };
        }
        let workspace = if wide { &TERRAIN_DEFLATER } else { &DEFLATER };
        #[cfg(not(target_family = "wasm"))]
        let workspace = if small { &SMALL_DEFLATER } else { workspace };
        workspace.with(|cache| {
            let mut d = match cache.take().filter(|d| d.level == level) {
                Some(d) => d,
                None => BatchDeflater {
                    level,
                    encoder: BatchCompressor::new(level, wide, small)?,
                    scratch: Vec::new(),
                    output: Vec::new(),
                },
            };
            d.scratch.clear();
            write_frames(&mut d.scratch)?;
            // The negotiated prefix and threshold were applied above. The raw
            // DEFLATE suffix depends only on these bytes and the chosen level.
            let slot = match kind {
                BatchKind::World if small => Some(SHARED_BATCHES.slot(level, &d.scratch)),
                BatchKind::Actors => Some(ACTOR_BATCHES.slot(level, &d.scratch)),
                BatchKind::Roster if size <= Self::MAX_ROSTER_BATCH_BYTES => {
                    Some(ROSTER_BATCHES.slot(level, &d.scratch))
                }
                _ => None,
            };
            if let Some(encoded) = slot.and_then(|s| s.get(level, &d.scratch)) {
                cache.set(Some(d));
                return writer.write_all(&encoded);
            }
            let written = d.compress()?;
            let encoded = &d.output[..written];
            if let Some(s) = slot {
                s.store(level, &d.scratch, encoded);
            }
            let result = writer.write_all(encoded);
            cache.set(Some(d));
            result
        })
    }

    /// Encodes a typed Bedrock clientbound packet into a batch frame and writes it.
    pub fn write_packet<P: crate::BClientPacket + ?Sized>(
        &self,
        packet: &P,
        writer: impl Write,
    ) -> Result<(), Error> {
        let mut packet_payload = Vec::new();
        packet.write_packet(&mut packet_payload)?;
        self.write_game_packet(
            P::PACKET_ID as u16,
            SubClient::Main,
            SubClient::Main,
            &packet_payload,
            writer,
        )
    }

    /// Serializes a typed Bedrock clientbound packet into an in-memory byte buffer.
    pub fn serialize_packet<P: crate::BClientPacket + ?Sized>(
        &self,
        packet: &P,
    ) -> Result<bytes::Bytes, Error> {
        let mut buf = Vec::new();
        self.write_packet(packet, &mut buf)?;
        Ok(buf.into())
    }
}

struct BatchDeflater {
    level: CompressionLevel,
    encoder: BatchCompressor,
    scratch: Vec<u8>,
    output: Vec<u8>,
}

enum BatchCompressor {
    #[cfg(not(target_family = "wasm"))]
    WholeBuffer(Compressor),
    Stream(Deflate),
}

impl BatchCompressor {
    fn new(level: CompressionLevel, wide: bool, small: bool) -> Result<Self, Error> {
        let level = level.min(9) as i32;
        #[cfg(not(target_family = "wasm"))]
        if small {
            let level = CompressionLvl::new(level).map_err(|_| {
                Error::new(ErrorKind::InvalidInput, "invalid Bedrock compression level")
            })?;
            return Ok(Self::WholeBuffer(Compressor::new(level)));
        }
        #[cfg(target_family = "wasm")]
        let _ = small;
        Ok(Self::Stream(Deflate::new_with_config(DeflateConfig {
            window_bits: if wide { -15 } else { -BATCH_WINDOW_BITS },
            level,
            mem_level: if wide { 8 } else { 6 },
            ..DeflateConfig::default()
        })))
    }
}

impl BatchDeflater {
    fn compress(&mut self) -> Result<usize, Error> {
        let input = &self.scratch;
        let output = &mut self.output;
        match &mut self.encoder {
            #[cfg(not(target_family = "wasm"))]
            BatchCompressor::WholeBuffer(encoder) => {
                let bound = encoder.deflate_compress_bound(input.len());
                output.resize(output.len().max(bound), 0);
                encoder
                    .deflate_compress(input, output)
                    .map_err(Error::other)
            }
            BatchCompressor::Stream(encoder) => {
                output.resize(output.len().max(compress_bound(input.len())), 0);
                let status = encoder
                    .compress(input, output, DeflateFlush::Finish)
                    .map_err(|e| Error::other(format!("Bedrock DEFLATE failed: {e:?}")))?;
                if status != Status::StreamEnd {
                    return Err(Error::other("incomplete Bedrock DEFLATE frame"));
                }
                let written = encoder.total_out() as usize;
                encoder.reset();
                Ok(written)
            }
        }
    }
}

struct SharedFrame {
    encoder: BedrockBatchEncoder,
    frame: Box<[u8]>,
    encoded: Bytes,
}

impl SharedFrame {
    fn size(&self) -> usize {
        self.frame.len() + self.encoded.len()
    }
}

struct LargeFrames {
    hasher: RandomState,
    slots: Box<[Mutex<VecDeque<SharedFrame>>]>,
    max_frame: usize,
}

impl LargeFrames {
    const SHARD_ENTRIES: usize = 4;

    fn new(shards: usize, max_frame: usize) -> Self {
        Self {
            hasher: RandomState::new(),
            slots: (0..shards).map(|_| Mutex::default()).collect(),
            max_frame,
        }
    }
}

// Separate limits keep a burst of player skins or login data from evicting terrain.
static LARGE_TERRAIN: LazyLock<LargeFrames> =
    LazyLock::new(|| LargeFrames::new(128, MAX_SHARED_TERRAIN_FRAME));
static LARGE_ROSTERS: LazyLock<LargeFrames> = LazyLock::new(|| LargeFrames::new(64, 64 * 1024));
static LARGE_LOGIN_DATA: LazyLock<LargeFrames> = LazyLock::new(|| LargeFrames::new(8, 1024 * 1024));

struct SharedBatch {
    level: CompressionLevel,
    plain: Box<[u8]>,
    deflated: Bytes,
}

#[derive(Default)]
struct BatchSlot(Mutex<Option<SharedBatch>>);

impl BatchSlot {
    fn get(&self, level: CompressionLevel, plain: &[u8]) -> Option<Bytes> {
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let batch = guard.as_ref()?;
        (batch.level == level && batch.plain.as_ref() == plain).then(|| batch.deflated.clone())
    }

    fn store(&self, level: CompressionLevel, plain: &[u8], encoded: &[u8]) {
        let batch = SharedBatch {
            level,
            plain: plain.into(),
            deflated: Bytes::copy_from_slice(encoded),
        };
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(batch);
    }
}

struct SharedBatches<const N: usize> {
    hasher: RandomState,
    slots: [BatchSlot; N],
}

impl<const N: usize> SharedBatches<N> {
    fn new() -> Self {
        Self {
            hasher: RandomState::new(),
            slots: std::array::from_fn(|_| BatchSlot::default()),
        }
    }

    fn slot(&self, level: CompressionLevel, plain: &[u8]) -> &BatchSlot {
        let index = self.hasher.hash_one((level, plain)) as usize % self.slots.len();
        &self.slots[index]
    }
}

// A burst of skins must not evict gameplay frames. Keep up to 256 × 8 KiB
// of world data and 64 × 64 KiB of player lists, plus their compressed bytes.
static SHARED_BATCHES: LazyLock<SharedBatches<256>> = LazyLock::new(SharedBatches::new);
static ROSTER_BATCHES: LazyLock<SharedBatches<64>> = LazyLock::new(SharedBatches::new);
// Keep burst traffic separate from player movement. Each entry retains at most
// one 16 KiB actor batch plus its compressed representation.
static ACTOR_BATCHES: LazyLock<SharedBatches<64>> = LazyLock::new(SharedBatches::new);

/// Encodes a typed Bedrock clientbound packet with default encoder settings.
pub fn write_packet<P: crate::BClientPacket + ?Sized>(
    packet: &P,
    writer: impl Write,
) -> Result<(), Error> {
    BedrockBatchEncoder::new().write_packet(packet, writer)
}

/// Serializes a typed Bedrock clientbound packet to bytes with default encoder settings.
pub fn serialize_packet<P: crate::BClientPacket + ?Sized>(
    packet: &P,
) -> Result<bytes::Bytes, Error> {
    BedrockBatchEncoder::new().serialize_packet(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bedrock::packet_decoder::BedrockBatchDecoder;
    use std::io::Cursor;

    #[test]
    fn large_login_frames_reuse_only_equal_translated_packets() -> Result<(), Error> {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let share = |encoder: &BedrockBatchEncoder, frame: &[u8]| {
            encoder
                .try_share_large_frame(frame)?
                .ok_or_else(|| Error::other("large login packet did not use the frame cache"))
        };

        for (id, payload_len) in [(PLAYER_LIST, 21_233), (CRAFTING_DATA, 839_061)] {
            let mut frame = Vec::new();
            frame
                .write_var_uint(&VarUInt(id as u32))
                .map_err(Error::other)?;
            let start = frame.len();
            frame.resize(start + payload_len, 0x51);
            let first = share(&encoder, &frame)?;
            assert_eq!(share(&encoder, &frame)?.as_ptr(), first.as_ptr());

            let mut ordinary = Vec::new();
            encoder.write_game_packet(
                id as u16,
                SubClient::Main,
                SubClient::Main,
                &frame[start..],
                &mut ordinary,
            )?;
            assert_eq!(first.as_ref(), ordinary);

            // A packet hook can edit bytes after the part used to choose a shard.
            frame[start + payload_len - 1] ^= 1;
            let edited = share(&encoder, &frame)?;
            assert_ne!(edited, first);
            assert_eq!(share(&encoder, &frame)?.as_ptr(), edited.as_ptr());

            let mut legacy = encoder;
            legacy.set_prefixed_compression(false);
            assert_eq!(share(&legacy, &frame)?[1..], edited[2..]);
        }
        Ok(())
    }

    #[test]
    fn simultaneous_terrain_misses_reuse_the_published_frame() {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let mut frame: Vec<u8> = (0..53_721).map(|i| (i % 211) as u8).collect();
        frame[0] = sculith_data::bedrock_packet::LEVEL_CHUNK as u8;
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        encoder
                            .try_share_large_terrain_frame(&frame)
                            .unwrap()
                            .unwrap()
                    })
                })
                .collect();
            let received: Vec<_> = callers
                .into_iter()
                .map(|call| call.join().unwrap())
                .collect();
            assert!(
                received
                    .iter()
                    .all(|data| data.as_ptr() == received[0].as_ptr())
            );
        });
    }

    #[test]
    fn large_terrain_reuses_only_identical_negotiated_frames() {
        let mut encoder = BedrockBatchEncoder::new();
        let mut chunk = vec![sculith_data::bedrock_packet::LEVEL_CHUNK as u8; 24824];
        assert!(
            encoder
                .try_share_large_terrain_frame(&chunk)
                .unwrap()
                .is_none()
        );
        for (threshold, level) in [(0, 4), (65536, 4), (1, 0)] {
            encoder.set_compression((threshold, level));
            assert!(
                encoder
                    .try_share_large_terrain_frame(&chunk)
                    .unwrap()
                    .is_none()
            );
        }
        for (size, level, prefixed) in [(9000, 1, true), (24824, 4, false), (65536, 9, true)] {
            chunk.resize(size, 43);
            encoder.set_compression((256, level));
            encoder.set_prefixed_compression(prefixed);
            let encode = |bytes: &[u8]| {
                let mut expected = Vec::new();
                encoder
                    .try_write_framed_game_packets(std::iter::once(bytes), &mut expected)
                    .unwrap();
                let actual = encoder
                    .try_share_large_terrain_frame(bytes)
                    .unwrap()
                    .unwrap();
                assert_eq!(actual.as_ref(), expected);
                actual
            };
            let original = encode(&chunk);
            assert_eq!(encode(&chunk).as_ptr(), original.as_ptr());
            *chunk.last_mut().unwrap() ^= 1;
            assert_ne!(encode(&chunk), original);
        }
        chunk[0] = 9;
        assert!(
            encoder
                .try_share_large_terrain_frame(&chunk)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn terrain_cache_keeps_two_revisions_in_one_shard() {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let original = vec![sculith_data::bedrock_packet::LEVEL_CHUNK as u8; 24824];
        let mut revised = original.clone();
        revised[20000] ^= 1;
        let encode = |raw: &[u8]| encoder.try_share_large_terrain_frame(raw).unwrap().unwrap();
        let first = encode(&original);
        let second = encode(&revised);
        assert_ne!(first, second);
        assert_eq!(encode(&original).as_ptr(), first.as_ptr());
        assert_eq!(encode(&revised).as_ptr(), second.as_ptr());
    }

    #[test]
    fn large_blob_response_reuses_complete_frame_with_two_byte_header() {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let mut frame = Vec::new();
        frame
            .write_var_uint(&VarUInt(CLIENT_CACHE_MISS_RESPONSE as u32))
            .unwrap();
        assert_eq!(frame.len(), 2);
        frame.resize(32 * 1024, 73);
        let mut ordinary = Vec::new();
        assert!(
            encoder
                .try_write_framed_game_packets(std::iter::once(frame.as_slice()), &mut ordinary)
                .unwrap()
        );
        let first = encoder
            .try_share_large_terrain_frame(&frame)
            .unwrap()
            .unwrap();
        let second = encoder
            .try_share_large_terrain_frame(&frame)
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), ordinary);
        assert_eq!(first.as_ptr(), second.as_ptr());
    }

    #[test]
    fn shared_slot_requires_exact_input_and_level_even_when_reused() {
        let slot = BatchSlot::default();
        slot.store(4, b"first actor", b"first result");
        let in_flight = slot.get(4, b"first actor").unwrap();
        assert!(slot.get(4, b"other actor").is_none());
        assert!(slot.get(5, b"first actor").is_none());
        slot.store(4, b"other actor", b"second result");
        assert_eq!(in_flight.as_ref(), b"first result");
        assert!(slot.get(4, b"first actor").is_none());
        assert_eq!(
            slot.get(4, b"other actor").unwrap().as_ref(),
            b"second result"
        );
    }

    #[test]
    fn reused_terrain_stream_matches_fresh_output_across_negotiated_thresholds() {
        let id = sculith_data::bedrock_packet::LEVEL_CHUNK as u16;
        let mut raw = vec![id as u8];
        raw.extend((0..768).map(|i| (i % 113) as u8));
        for level in [1, 4, 9] {
            for prefixed in [false, true] {
                for threshold in [0, 1, 256, 1024] {
                    let mut encoder = BedrockBatchEncoder::new();
                    encoder.set_compression((threshold, level));
                    encoder.set_prefixed_compression(prefixed);
                    let mut fresh = Vec::new();
                    encoder
                        .write_game_packet(
                            id,
                            SubClient::Main,
                            SubClient::Main,
                            &raw[1..],
                            &mut fresh,
                        )
                        .unwrap();
                    for _ in 0..2 {
                        let mut shared = Vec::new();
                        assert!(
                            encoder
                                .try_write_framed_game_packets(
                                    std::iter::once(raw.as_slice()),
                                    &mut shared
                                )
                                .unwrap()
                        );
                        assert_eq!(shared, fresh);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn bedrock_compression_cycle() -> Result<(), Box<dyn std::error::Error>> {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 6));

        let packet_id = 1;
        let payload = b"Hello Bedrock Compression!";
        let mut encoded_buf = Vec::new();

        encoder.write_game_packet(
            packet_id,
            SubClient::Main,
            SubClient::Main,
            payload,
            &mut encoded_buf,
        )?;

        let mut decoder = BedrockBatchDecoder::new();
        decoder.set_compression(256);

        let decompressed_payload = decoder.get_packet_payload(encoded_buf).await?;
        let mut cursor = Cursor::new(decompressed_payload);
        let raw_packet = decoder.get_game_packet(&mut cursor)?;

        assert_eq!(raw_packet.id, packet_id as i32);
        assert_eq!(raw_packet.payload.as_ref(), payload);
        Ok(())
    }

    #[tokio::test]
    async fn bedrock_unprefixed_compression_cycle() -> Result<(), Box<dyn std::error::Error>> {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 6));
        encoder.set_prefixed_compression(false);

        let packet_id = 300;
        let payload = b"Legacy pre-1.20.60 Bedrock batch";
        let mut encoded_buf = Vec::new();
        encoder.write_game_packet(
            packet_id,
            SubClient::Main,
            SubClient::Main,
            payload,
            &mut encoded_buf,
        )?;

        let mut decoder = BedrockBatchDecoder::new();
        decoder.set_compression(256);
        decoder.set_prefixed_compression(false);

        let decompressed_payload = decoder.get_packet_payload(encoded_buf).await?;
        let mut cursor = Cursor::new(decompressed_payload);
        let raw_packet = decoder.get_game_packet(&mut cursor)?;

        assert_eq!(raw_packet.id, i32::from(packet_id));
        assert_eq!(raw_packet.payload.as_ref(), payload);
        Ok(())
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use flate2::read::DeflateDecoder;
    use std::io::Read;

    #[test]
    fn mixed_block_and_motion_batches_can_share_compression() -> Result<(), Error> {
        use crate::{
            BClientPacket,
            bedrock::{
                client::{CSetActorMotion, update_block::CUpdateBlock},
                packet_decoder::BedrockBatchDecoder,
            },
            codec::var_ulong::VarULong,
        };
        use sculith_data::bedrock_packet::{NETWORK_STACK_LATENCY, SET_ACTOR_MOTION, UPDATE_BLOCK};
        use sculith_util::math::{position::BlockPos, vector3::Vector3};

        let mut update = vec![UPDATE_BLOCK as u8];
        CUpdateBlock::with_layer(BlockPos::new(15, 64, -16), 218, 1).write_packet(&mut update)?;
        let mut motion = vec![SET_ACTOR_MOTION as u8];
        CSetActorMotion {
            target_runtime_id: VarULong(384),
            motion: Vector3::new(0.0, -0.08, 0.0),
            tick: VarULong(0),
        }
        .write_packet(&mut motion)?;
        let mut batch = [motion.as_slice(); 24];
        batch[7] = update.as_slice();
        batch[13] = &[REMOVE_ACTOR as u8, 2];
        assert!(
            batch
                .iter()
                .all(|frame| canonical_frame_header(frame).is_some_and(shares_world_batch))
        );
        assert!(!shares_world_batch(NETWORK_STACK_LATENCY));

        let mut plain = Vec::new();
        BedrockBatchEncoder::new().write_game_packets(
            &batch.map(|frame| (u16::from(frame[0]), &frame[1..])),
            SubClient::Main,
            SubClient::Main,
            &mut plain,
        )?;
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let mut decoder = BedrockBatchDecoder::new();
        decoder.set_compression(256);
        for _ in 0..2 {
            let mut encoded = Vec::new();
            assert!(encoder.try_write_framed_game_packets(batch.into_iter(), &mut encoded)?);
            assert_eq!(&encoded[..2], &[BEDROCK_GAME_PACKET, 0]);
            let decoded = decoder
                .decode_nethernet_batch(Bytes::from(encoded).slice(1..))
                .map_err(Error::other)?;
            assert_eq!(decoded.as_ref(), &plain[1..]);
        }
        Ok(())
    }

    #[test]
    fn independent_deflate_streams_round_trip_at_batch_limits() {
        let mut seed = 37u32;
        let noise: Vec<u8> = (0..=MAX_SHARED_TERRAIN_FRAME + 5)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let mut enc = BedrockBatchEncoder::new();
        for level in 0..=9 {
            enc.set_compression((1, level));
            for (size, share) in [
                (255, false),
                (256, false),
                (SMALL_BATCH_MAX_SIZE, true),
                (SMALL_BATCH_MAX_SIZE + 1, true),
                (16 * 1024 - 1, false),
                (16 * 1024, false),
                (16 * 1024 + 1, true),
                (MAX_SHARED_TERRAIN_FRAME + 5, true),
                (MAX_SHARED_TERRAIN_FRAME + 6, true),
                (1, false),
            ] {
                let mut wire = Vec::new();
                let kind = if share {
                    BatchKind::World
                } else {
                    BatchKind::Private
                };
                enc.write_batch(size, kind, |out| out.write_all(&noise[..size]), &mut wire)
                    .unwrap();
                assert_eq!(&wire[..2], &[BEDROCK_GAME_PACKET, 0]);
                let mut decoded = Vec::new();
                DeflateDecoder::new(&wire[2..])
                    .read_to_end(&mut decoded)
                    .unwrap();
                assert_eq!(decoded, &noise[..size]);
            }
        }
    }

    #[test]
    fn roster_batches_preserve_every_frame_when_a_skin_changes() -> Result<(), Error> {
        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        let mut skins = vec![vec![0; 20_000]; 3];
        for (i, skin) in skins.iter_mut().enumerate() {
            skin[0] = PLAYER_LIST as u8;
            skin[1..4].copy_from_slice(&[1, 1, 0]);
            skin[4] = i as u8;
        }
        for colour in [11, 11, 22, 11] {
            skins[1][500] = colour;
            let mut expected = Vec::new();
            let mut encoded = Vec::new();
            let frames = skins.iter().map(Vec::as_slice);
            assert!(
                BedrockBatchEncoder::new()
                    .try_write_framed_game_packets(frames.clone(), &mut expected)?
            );
            assert!(encoder.try_write_framed_game_packets(frames, &mut encoded)?);
            assert_eq!(&encoded[..2], &[BEDROCK_GAME_PACKET, 0]);
            let mut decoded = Vec::new();
            DeflateDecoder::new(&encoded[2..]).read_to_end(&mut decoded)?;
            assert_eq!(decoded, &expected[1..]);
        }
        Ok(())
    }

    #[test]
    fn shared_frames_match_regular_batches_at_compression_boundaries() {
        let first = [0x7f, 0xaa];
        let second = [0x80, 1, 0xbb];
        let mut known = Vec::new();
        let plain = BedrockBatchEncoder::new();
        assert!(
            plain
                .try_write_framed_game_packets([&first[..], &second].into_iter(), &mut known)
                .unwrap()
        );
        assert_eq!(known, [0xfe, 2, 0x7f, 0xaa, 3, 0x80, 1, 0xbb]);

        for payload_len in [0, 125, 126, 127, 128, 17 * 1024] {
            let body: Vec<u8> = (0..payload_len).map(|index| index as u8).collect();
            let mut shared = vec![0xff, 0x7f];
            shared.extend_from_slice(&body);
            let frames = [&first[..], &shared];
            let packets = [(127, &first[1..]), (0x3fff, &body)];
            let size = 3 + shared.len() + VarUInt(shared.len() as u32).written_size();
            for prefixed in [false, true] {
                for threshold in [0, 1, size, size + 1] {
                    let mut encoder = BedrockBatchEncoder::new();
                    encoder.set_prefixed_compression(prefixed);
                    encoder.set_compression((threshold, 4));
                    let mut expected = Vec::new();
                    encoder
                        .write_game_packets(
                            &packets,
                            SubClient::Main,
                            SubClient::Main,
                            &mut expected,
                        )
                        .unwrap();
                    let mut actual = Vec::new();
                    assert!(
                        encoder
                            .try_write_framed_game_packets(frames.into_iter(), &mut actual)
                            .unwrap()
                    );
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn actor_batches_reuse_only_identical_ordered_frames() -> std::io::Result<()> {
        use crate::{
            BClientPacket,
            bedrock::client::{CAddActor, PropertySyncData, SyncedActorDataList},
            codec::{var_long::VarLong, var_ulong::VarULong},
        };
        use sculith_data::bedrock_packet::ADD_ACTOR;
        use sculith_util::math::{vector2::Vector2, vector3::Vector3};

        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        for count in [32, 192] {
            let mut frames = Vec::new();
            for id in 1..=count {
                let mut frame = vec![ADD_ACTOR as u8];
                CAddActor {
                    target_actor_id: VarLong(id),
                    target_runtime_id: VarULong(id as u64),
                    actor_type: "minecraft:arrow".into(),
                    position: Vector3::default(),
                    velocity: Vector3::default(),
                    rotation: Vector2::default(),
                    y_head_rotation: 0.0,
                    y_body_rotation: 0.0,
                    attributes_list: Vec::new(),
                    actor_data: SyncedActorDataList::new(),
                    synced_properties: PropertySyncData::default(),
                    actor_links: Vec::new(),
                    passenger_of_block: None,
                }
                .write_packet(&mut frame)?;
                frames.push(frame);
            }
            let bytes: usize = frames
                .iter()
                .map(|f| f.len() + VarUInt(f.len() as u32).written_size())
                .sum();
            assert_eq!(bytes > SMALL_BATCH_MAX_SIZE, count > 32);
            assert!(bytes <= BedrockBatchEncoder::MAX_ACTOR_BATCH_BYTES);
            assert!(shares_world_batch(ADD_ACTOR));
            for pass in 0..4 {
                match pass {
                    2 => frames.swap(0, 1),
                    3 => frames[12][2] = 77,
                    _ => {}
                }
                let packets: Vec<_> = frames
                    .iter()
                    .map(|frame| (ADD_ACTOR as u16, &frame[1..]))
                    .collect();
                let mut expected = Vec::new();
                encoder.write_game_packets(
                    &packets,
                    SubClient::Main,
                    SubClient::Main,
                    &mut expected,
                )?;
                let mut actual = Vec::new();
                assert!(encoder.try_write_framed_game_packets(
                    frames.iter().map(Vec::as_slice),
                    &mut actual
                )?);
                assert_eq!(actual, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn removal_batches_share_only_identical_ordered_actor_ids() -> Result<(), Error> {
        use crate::{
            BClientPacket, bedrock::client::remove_actor::CRemoveActor, codec::var_long::VarLong,
        };

        assert!(shares_world_batch(REMOVE_ACTOR));
        assert!(!shares_world_batch(REMOVE_ACTOR | (1 << 10)));
        assert!(!shares_world_batch(REMOVE_ACTOR | (1 << 12)));
        let removal = |id| -> Result<Vec<u8>, Error> {
            let mut frame = vec![REMOVE_ACTOR as u8];
            CRemoveActor::new(VarLong(id)).write_packet(&mut frame)?;
            Ok(frame)
        };
        // These 64 signed IDs each occupy two bytes. With the packet header
        // and length prefix this lands exactly on the 256-byte threshold.
        let mut frames = (64..128).map(removal).collect::<Result<Vec<_>, _>>()?;
        for pass in 0..4 {
            match pass {
                2 => frames.swap(0, 1),
                3 => frames[7] = removal(-128)?,
                _ => {}
            }
            let packets: Vec<_> = frames
                .iter()
                .map(|f| (REMOVE_ACTOR as u16, &f[1..]))
                .collect();
            for (prefixed, threshold) in [(true, 256), (true, 257), (false, 256)] {
                let mut encoder = BedrockBatchEncoder::new();
                encoder.set_prefixed_compression(prefixed);
                encoder.set_compression((threshold, 4));
                let mut expected = Vec::new();
                encoder.write_game_packets(
                    &packets,
                    SubClient::Main,
                    SubClient::Main,
                    &mut expected,
                )?;
                let mut actual = Vec::new();
                assert!(encoder.try_write_framed_game_packets(
                    frames.iter().map(Vec::as_slice),
                    &mut actual
                )?);
                assert_eq!(actual, expected);
                if prefixed {
                    assert_eq!(actual[1], if threshold == 256 { 0 } else { 0xff });
                }
            }
        }
        Ok(())
    }

    #[test]
    fn single_removal_requires_one_canonical_actor_id() -> Result<(), Error> {
        use crate::{
            BClientPacket, bedrock::client::remove_actor::CRemoveActor, codec::var_long::VarLong,
        };

        let id = REMOVE_ACTOR as u8;
        for invalid in [
            &[][..],
            &[id],
            &[id, 0x80],
            &[id, 0x80, 0],
            &[id, 0, 1],
            &[id | 0x80, 0, 2],
            &[id | 0x80, 8, 2],
            &[id | 0x80, 32, 2],
            &[id, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2],
            &[
                id, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
        ] {
            assert!(!is_canonical_actor_removal(invalid));
        }
        for actor in [0, 63, 64, -64, -65, i64::MIN, i64::MAX] {
            let mut frame = vec![id];
            CRemoveActor::new(VarLong(actor)).write_packet(&mut frame)?;
            assert!(is_canonical_actor_removal(&frame));
            let mut encoder = BedrockBatchEncoder::new();
            encoder.set_compression((256, 4));
            let mut actual = Vec::new();
            assert!(
                encoder.try_write_framed_game_packets(
                    std::iter::once(frame.as_slice()),
                    &mut actual
                )?
            );
            let mut expected = Vec::new();
            encoder.write_game_packets(
                &[(u16::from(id), &frame[1..])],
                SubClient::Main,
                SubClient::Main,
                &mut expected,
            )?;
            assert_eq!(actual, expected);
        }
        Ok(())
    }

    #[test]
    fn section_updates_share_only_identical_world_frames() -> Result<(), Error> {
        use crate::{
            BClientPacket,
            bedrock::client::{CUpdateSubChunkBlocks, SubChunkBlockChange},
        };
        use sculith_data::bedrock_packet::UPDATE_SUB_CHUNK_BLOCKS;
        use sculith_util::math::position::BlockPos;

        let mut encoder = BedrockBatchEncoder::new();
        encoder.set_compression((256, 4));
        assert!(shares_world_batch(UPDATE_SUB_CHUNK_BLOCKS));
        assert!(!shares_world_batch(UPDATE_SUB_CHUNK_BLOCKS | (1 << 10)));
        let mut previous = Vec::new();
        for water in [7, 8, 7] {
            let changes: Vec<_> = (0..128)
                .map(|n| SubChunkBlockChange {
                    position: BlockPos::new(-16 + n % 16, 80, n / 16),
                    primary: 300,
                    water,
                })
                .collect();
            let mut frame = Vec::new();
            frame
                .write_var_uint(&VarUInt(UPDATE_SUB_CHUNK_BLOCKS as u32))
                .map_err(Error::other)?;
            let header = frame.len();
            CUpdateSubChunkBlocks { changes: &changes }.write_packet(&mut frame)?;
            assert!(is_section_update(&frame));
            assert!(!is_section_update(&frame[..1]));
            let mut expected = Vec::new();
            encoder.write_game_packets(
                &[(UPDATE_SUB_CHUNK_BLOCKS as u16, &frame[header..])],
                SubClient::Main,
                SubClient::Main,
                &mut expected,
            )?;
            assert_ne!(previous, expected);
            for _ in 0..2 {
                let mut actual = Vec::new();
                assert!(encoder.try_write_framed_game_packets(
                    std::iter::once(frame.as_slice()),
                    &mut actual,
                )?);
                assert_eq!(actual, expected);
            }
            previous = expected;
        }
        Ok(())
    }

    #[test]
    fn single_shared_actor_frame_matches_regular_wire_bytes() -> std::io::Result<()> {
        use sculith_data::bedrock_packet::ADD_ACTOR;

        for payload_len in [2, 124, 125, 126, 253, 254, 255] {
            let mut frame = vec![ADD_ACTOR as u8];
            frame.extend((0..payload_len).map(|index| index as u8));
            let packets = [(ADD_ACTOR as u16, &frame[1..])];
            let frame_bytes = frame.len() + VarUInt(frame.len() as u32).written_size();
            for prefixed in [false, true] {
                for threshold in [0, frame_bytes, frame_bytes + 1] {
                    let mut encoder = BedrockBatchEncoder::new();
                    encoder.set_prefixed_compression(prefixed);
                    encoder.set_compression((threshold, 4));
                    let mut expected = Vec::new();
                    encoder.write_game_packets(
                        &packets,
                        SubClient::Main,
                        SubClient::Main,
                        &mut expected,
                    )?;
                    let mut actual = Vec::new();
                    assert!(encoder.try_write_framed_game_packets(
                        std::iter::once(frame.as_slice()),
                        &mut actual,
                    )?);
                    assert_eq!(actual, expected);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn shared_frames_request_fallback_before_writing_any_bytes() {
        for invalid_header in [&[][..], &[0x80], &[0x81, 0], &[0x80, 0x80, 1]] {
            let mut output = vec![0xaa];
            let frames = [&[0x13, 0x42][..], invalid_header];
            assert!(
                !BedrockBatchEncoder::new()
                    .try_write_framed_game_packets(frames.into_iter(), &mut output)
                    .unwrap()
            );
            assert_eq!(output, [0xaa]);
        }
    }

    #[test]
    fn threshold_covers_all_packets_including_their_headers() {
        let mut enc = BedrockBatchEncoder::new();
        enc.set_compression((8, 4));
        let packets = [(7, &[1, 2][..]), (9, &[3, 4][..])];
        let mut wire = Vec::new();
        enc.write_game_packets(&packets[..1], SubClient::Main, SubClient::Main, &mut wire)
            .unwrap();
        assert_eq!(wire, [0xfe, 0xff, 3, 7, 1, 2]);
        for _ in 0..2 {
            wire.clear();
            enc.write_game_packets(&packets, SubClient::Main, SubClient::Main, &mut wire)
                .unwrap();
            assert_eq!(&wire[..2], &[0xfe, 0]);
            let mut raw = Vec::new();
            DeflateDecoder::new(&wire[2..])
                .read_to_end(&mut raw)
                .unwrap();
            assert_eq!(raw, [3, 7, 1, 2, 3, 9, 3, 4]);
        }
        enc.set_compression((0, 4));
        wire.clear();
        enc.write_game_packets(&packets, SubClient::Main, SubClient::Main, &mut wire)
            .unwrap();
        assert_eq!(wire, [0xfe, 0xff, 3, 7, 1, 2, 3, 9, 3, 4]);
    }
}

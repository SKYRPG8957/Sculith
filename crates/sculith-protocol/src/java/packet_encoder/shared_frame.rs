use bytes::Bytes;
use tokio::io::AsyncWrite;
use zlib_rs::adler32::{adler32, adler32_combine};

use super::TCPNetworkEncoder;
use crate::{MAX_PACKET_DATA_SIZE, MAX_PACKET_SIZE, VarInt};

/// A compressed Java frame whose first N uncompressed bytes can vary.
/// The caller must match the remaining bytes and compression settings.
#[derive(Clone)]
pub struct SharedFrame<const N: usize> {
    header: Bytes,
    blocks: Bytes,
    tail_len: u64,
    tail_checksum: u32,
}

impl<const N: usize> SharedFrame<N> {
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.header.len() + self.blocks.len()
    }

    /// Write a complete independent zlib stream before connection encryption.
    pub fn append(&self, prefix: &[u8; N], out: &mut Vec<u8>) {
        let checksum = adler32_combine(adler32(1, prefix), self.tail_checksum, self.tail_len);
        out.extend_from_slice(&self.header);
        out.extend_from_slice(prefix);
        out.extend_from_slice(&self.blocks);
        out.extend_from_slice(&checksum.to_be_bytes());
    }
}

impl<W: AsyncWrite + Unpin> TCPNetworkEncoder<W> {
    /// Prepare the common suffix once. Fall back to ordinary framing when
    /// the prefix cannot fit a stored block or the frame would be too large.
    pub fn shared_frame<const N: usize>(&mut self, tail: &[u8]) -> Option<SharedFrame<N>> {
        let (threshold, level) = self.compression?;
        let prefix_len = u16::try_from(N).ok()?;
        let len = N.checked_add(tail.len())?;
        if len < threshold || len > MAX_PACKET_DATA_SIZE || tail.is_empty() {
            return None;
        }
        let data_size = VarInt::try_from(len).ok()?;
        let written = self.compress_packet_data(tail, level).ok()?;
        let (zlib, rest) = self
            .compression_scratch
            .get(..written)?
            .split_first_chunk::<2>()?;
        let (blocks, checksum) = rest.split_last_chunk::<4>()?;
        // RFC 1950 FDICT would place an extra dictionary id before the blocks.
        if zlib[1] & 0x20 != 0 || blocks.is_empty() {
            return None;
        }
        let frame_len = data_size.written_size() + written + 5 + N;
        let size = VarInt::try_from(frame_len).ok()?;
        if size.written_size() + frame_len > MAX_PACKET_SIZE as usize {
            return None;
        }
        let mut header = Vec::with_capacity(17);
        size.encode(&mut header).ok()?;
        data_size.encode(&mut header).ok()?;
        header.extend_from_slice(zlib);
        // RFC 1951 §3.2.4. A non-final stored block ends on a byte
        // boundary. The independently compressed tail needs no history.
        header.push(0);
        header.extend_from_slice(&prefix_len.to_le_bytes());
        header.extend_from_slice(&(!prefix_len).to_le_bytes());
        Some(SharedFrame {
            header: header.into(),
            blocks: Bytes::copy_from_slice(blocks),
            tail_len: tail.len() as u64,
            tail_checksum: u32::from_be_bytes(*checksum),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::bufread::ZlibDecoder;
    use std::io::Read;

    #[test]
    fn prefixed_frames_are_independent_and_end_at_their_own_checksum()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
        let mut stream = Vec::new();
        let mut expected = Vec::new();
        for (level, len) in [(0, 119), (1, 120), (4, 52_360), (9, 131_113)] {
            writer.set_compression((128, level));
            let tail: Vec<u8> = (0..len).map(|i: usize| i.wrapping_mul(73) as u8).collect();
            let frame = writer.shared_frame::<9>(&tail).ok_or("frame not built")?;
            for prefix in [[0; 9], [0xff; 9], [46, 255, 255, 255, 255, 0, 0, 0, 1]] {
                frame.append(&prefix, &mut stream);
                expected.push([prefix.as_slice(), &tail].concat());
            }
        }
        let mut remaining = stream.as_slice();
        for data in expected {
            let len = usize::try_from(VarInt::decode(&mut remaining)?.0)?;
            let (mut frame, next) = remaining.split_at_checked(len).ok_or("truncated frame")?;
            assert_eq!(usize::try_from(VarInt::decode(&mut frame)?.0)?, data.len());
            assert_eq!(&frame[2..7], &[0, 9, 0, 0xf6, 0xff]);
            let mut decoded = Vec::new();
            ZlibDecoder::new(&mut frame).read_to_end(&mut decoded)?;
            assert!(frame.is_empty());
            assert_eq!(decoded, data);
            remaining = next;
        }
        assert!(remaining.is_empty());
        Ok(())
    }

    #[test]
    fn shared_frames_require_compression_and_bounded_lengths() {
        let mut writer = TCPNetworkEncoder::new(tokio::io::sink());
        assert!(writer.shared_frame::<9>(&[0; 128]).is_none());
        writer.set_compression((128, 4));
        assert!(writer.shared_frame::<9>(&[0; 118]).is_none());
        assert!(writer.shared_frame::<65536>(&[0; 128]).is_none());
        assert!(
            writer
                .shared_frame::<9>(&vec![0; MAX_PACKET_DATA_SIZE])
                .is_none()
        );
    }
}

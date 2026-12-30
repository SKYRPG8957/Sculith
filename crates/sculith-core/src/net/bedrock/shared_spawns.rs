//! A full spawn group at the head of the FIFO has the same native bytes for
//! every viewer of that layout. Only the Bedrock batch is reusable. Encryption,
//! transport credit and delivery are always handled by each viewer's session.

use super::{
    BedrockBatchEncoder, BedrockClient, MAX_BATCH_FRAME_BYTES, MAX_BATCH_PACKETS, VarUInt,
    is_actor_spawn, outgoing_timing,
};
use bytes::Bytes;
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

pub(super) struct Spawns<A> {
    pub(super) frames: Arc<[A]>,
    pub(super) byte_len: usize,
    encoded: OnceLock<(BedrockBatchEncoder, Bytes)>,
}

impl Spawns<Bytes> {
    pub(super) fn prepare(frames: &Arc<[Bytes]>, byte_len: usize) -> Option<Arc<Self>> {
        // Use outgoing_frame's conservative prefix bound. Smaller broadcasts
        // may still be coalesced with gameplay or the following actor group.
        if byte_len <= MAX_BATCH_FRAME_BYTES
            || !(2..=MAX_BATCH_PACKETS).contains(&frames.len())
            || byte_len
                > BedrockBatchEncoder::MAX_ACTOR_BATCH_BYTES
                    - frames.len() * VarUInt::MAX_SIZE.get()
            || !frames.iter().all(|frame| is_actor_spawn(frame))
        {
            return None;
        }
        Some(Arc::new(Self {
            frames: Arc::clone(frames),
            byte_len,
            encoded: OnceLock::new(),
        }))
    }

    // The writer holds the group until send completes, so a cache hit needs
    // no extra shared reference to the encoded bytes.
    fn payload(&self, encoder: BedrockBatchEncoder) -> Result<Cow<'_, Bytes>, String> {
        if let Some((used, encoded)) = self.encoded.get()
            && *used == encoder
        {
            return Ok(Cow::Borrowed(encoded));
        }
        let mut buf = Vec::new();
        if !encoder
            .try_write_framed_game_packets(self.frames.iter().map(Bytes::as_ref), &mut buf)
            .map_err(|e| e.to_string())?
        {
            return Err("Noncanonical Bedrock actor spawn header".into());
        }
        let payload = Bytes::from(buf).slice(1..);
        // Writers can race on the first miss. Never wait on another connection,
        // and never reuse a frame compressed with different negotiated settings.
        if self.encoded.get().is_none() {
            let _ = self.encoded.set((encoder, payload.clone()));
        }
        Ok(Cow::Owned(payload))
    }
}

impl BedrockClient {
    pub(super) async fn send_spawns(
        &self,
        batch: &Spawns<Bytes>,
        viewer: Option<u64>,
    ) -> Result<(), String> {
        let timing = outgoing_timing::BatchTiming::sample_frames(
            self.id,
            viewer,
            batch.frames.iter().map(Bytes::as_ref),
        );
        let encoder = *self.network_writer.read().await;
        let payload = batch.payload(encoder)?;
        let prepared = timing.as_ref().map(|_| outgoing_timing::unix_ns());
        self.session.send(payload.as_ref()).await?;
        if let Some((sample, at)) = timing.zip(prepared) {
            sample.record_accepted(self, at, payload.len()).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        ActorDelivery, OutgoingPacket, frame_raw_packet, ordinary_pose, packet_queue,
    };
    use super::*;
    use sculith_data::bedrock_packet::ADD_ACTOR;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn frames(n: usize, len: usize) -> Arc<[Bytes]> {
        (0..n)
            .map(|i| {
                let mut data = vec![i as u8; len];
                data[0] = ADD_ACTOR as u8;
                Bytes::from(data)
            })
            .collect()
    }

    #[tokio::test]
    async fn ready_motion_shares_the_spawn_drain_and_preserves_the_next_group()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::bedrock_packet::SET_ACTOR_MOTION;

        let frames = frames(128, 100);
        let group = Spawns::prepare(&frames, 12800).ok_or("missing spawn group")?;
        let next = Spawns::prepare(&frames, 12800).ok_or("missing second group")?;
        let mut payload = [0; 14];
        payload[0] = 2;
        let motion = frame_raw_packet(SET_ACTOR_MOTION, &payload).ok_or("invalid velocity")?;
        let room = MAX_BATCH_PACKETS - frames.len();
        for n in [1, room, room + 1] {
            let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
            let mut delivery = ActorDelivery::begin(frames.len());
            tx.send_group(&frames, Some(&group), &mut delivery)?;
            for _ in 0..n {
                tx.send(OutgoingPacket::normal(motion.clone()))?;
            }
            tx.send_group(&frames, Some(&next), &mut delivery)?;
            drop(tx);

            let mut packets = Vec::new();
            let mut active = None;
            let count = rx.recv_writer(&mut packets, &mut active).await;
            assert_eq!(count, frames.len() + n.min(room));
            assert!(active.is_some_and(|batch| Arc::ptr_eq(&batch, &group)));
            assert_eq!(packets.len(), n.min(room));
            assert!(
                packets
                    .iter()
                    .all(|p| p.data == motion && ordinary_pose(p, Some(1)))
            );
            assert_eq!(rx.len(), frames.len() + n.saturating_sub(room));
            packets.clear();
            let mut active = None;
            let count = rx.recv_writer(&mut packets, &mut active).await;
            if n > room {
                // A leftover motion precedes the group, forcing the ordinary FIFO path.
                assert!(active.is_none());
                assert_eq!(count, frames.len() + 1);
                assert_eq!(packets[0].data, motion);
                assert!(packets[1..].iter().map(|p| &p.data).eq(frames.iter()));
            } else {
                assert_eq!(count, frames.len());
                assert!(active.is_some_and(|batch| Arc::ptr_eq(&batch, &next)));
                assert!(packets.is_empty());
            }
            assert!(rx.is_empty());
        }
        Ok(())
    }

    #[test]
    fn reuse_only_whole_native_spawns_for_the_same_encoder()
    -> Result<(), Box<dyn std::error::Error>> {
        for (count, len) in [(1, 9000), (128, 64), (128, 124), (257, 34)] {
            assert!(Spawns::prepare(&frames(count, len), count * len).is_none());
        }
        let mut mixed = frames(128, 100);
        Arc::make_mut(&mut mixed)[70] = Bytes::from(vec![0; 100]);
        assert!(Spawns::prepare(&mixed, 12800).is_none());

        let frames = frames(128, 100);
        let group = Spawns::prepare(&frames, 12800).ok_or("expected native spawn group")?;
        for (threshold, level, prefixed) in [
            (256, 4, true),
            (256, 4, false),
            (20000, 4, true),
            (256, 2, true),
            (256, 4, true),
        ] {
            let mut writer = BedrockBatchEncoder::new();
            writer.set_compression((threshold, level));
            writer.set_prefixed_compression(prefixed);
            let mut reference = Vec::new();
            assert!(
                writer.try_write_framed_game_packets(
                    frames.iter().map(Bytes::as_ref),
                    &mut reference
                )?
            );
            let actual = group.payload(writer)?;
            assert_eq!(&actual[..], &reference[1..]);
            if (threshold, level, prefixed) == (256, 4, true) {
                let cached = group.payload(writer)?;
                assert!(matches!(cached, Cow::Borrowed(_)));
                assert_eq!(actual.as_ptr(), cached.as_ptr());
            } else {
                assert!(matches!(actual, Cow::Owned(_)));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn whole_and_split_viewers_keep_fifo_and_independent_byte_budgets()
    -> Result<(), Box<dyn std::error::Error>> {
        let frames = frames(128, 100);
        let group = Spawns::prepare(&frames, 12800).ok_or("missing spawn group")?;
        for split in [false, true] {
            let (tx, rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
            let pending = AtomicUsize::new(2 * group.byte_len + 3 + 17);
            let mut writer = packet_queue::PendingWrites::new(rx, &pending);
            let (sent, done) = tokio::sync::oneshot::channel();
            let mut delivery = ActorDelivery::begin(frames.len());
            tx.send_group(&frames, Some(&group), &mut delivery)?;
            tx.send(OutgoingPacket::priority(Bytes::from_static(b"end"), sent))?;
            assert_eq!(writer.receiver.len(), 129);
            if split {
                let n = writer.receiver.recv_many(&mut writer.packets, 3).await;
                assert_eq!(n, 3);
                let n = writer
                    .receiver
                    .recv_writer(&mut writer.packets, &mut writer.spawns)
                    .await;
                assert_eq!(n, 126);
                assert!(writer.spawns.is_none());
                assert!(
                    writer.packets[..128]
                        .iter()
                        .map(|p| &p.data)
                        .eq(frames.iter())
                );
                assert!(writer.packets[128].completion.is_some());
            } else {
                let n = writer
                    .receiver
                    .recv_writer(&mut writer.packets, &mut writer.spawns)
                    .await;
                assert_eq!(n, 129);
                assert_eq!(writer.packets.len(), 1);
                assert_eq!(writer.packets[0].data, Bytes::from_static(b"end"));
                assert!(writer.packets[0].completion.is_some());
                assert!(writer.receiver.is_empty());
                assert!(
                    writer
                        .spawns
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, &group))
                );
            }
            // Cancellation returns both the active drain and a still queued group.
            tx.send_group(&frames, Some(&group), &mut delivery)?;
            assert_eq!(writer.receiver.len(), frames.len());
            drop(writer);
            assert_eq!(pending.load(Ordering::Acquire), 17);
            assert!(done.await.is_err());
        }
        Ok(())
    }
}

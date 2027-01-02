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
use std::time::Duration;
use tokio::time::Instant;

pub(super) struct Spawns<A> {
    pub(super) frames: Arc<[A]>,
    pub(super) byte_len: usize,
    pub(super) first_id: u64,
    queued: Instant,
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
            // Never let a pose pass a group that could contain its target.
            // IDs need not be consecutive or arrive in increasing order.
            first_id: frames
                .iter()
                .map(|frame| outgoing_timing::spawn_runtime_id(frame).unwrap_or_default())
                .min()
                .unwrap_or_default(),
            queued: Instant::now(),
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

// Only large, co-located, stationary summons enter this path. The first
// sends are spread over a window instead of waking every decoder together.
// Age is measured at publication, so a slow writer acquires no extra debt.
#[derive(Default)]
pub(super) struct SpawnPacer {
    next: Option<Instant>,
    next_motion: Option<Instant>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum SpawnOrder {
    ActorsFirst,
    MotionFirst,
    /// The timer is still running. Keep the same group until its deadline
    /// or a packet that must follow it in wire order.
    MotionOnly,
}

impl SpawnPacer {
    const INTERVAL: Duration = Duration::from_millis(8);
    const MOTION_GAP: Duration = Duration::from_millis(1);
    const MAX_AGE: Duration = Duration::from_millis(96);

    /// If `recv_writer` already took a tail, it follows this group. Never
    /// promote that tail or delay it behind another pacing interval.
    pub(super) async fn poll_motion(
        &mut self,
        batch: &Spawns<Bytes>,
        connection: u64,
        receiver: &mut super::packet_queue::PacketReceiver<super::OutgoingPacket, Bytes>,
        packets: &mut Vec<super::OutgoingPacket>,
        own_id: Option<u64>,
    ) -> SpawnOrder {
        if !packets.is_empty() {
            return SpawnOrder::ActorsFirst;
        }
        let next_motion = self.next_motion;
        let motion = async {
            receiver.gameplay_pending().await;
            // Send the first pose immediately. If more players move in the
            // same millisecond, reuse one deadline for the whole run.
            let Some(until) = next_motion.filter(|end| *end > Instant::now()) else {
                return;
            };
            let mut timer = std::pin::pin!(tokio::time::sleep_until(until));
            loop {
                let before = packets.len();
                receiver.collect_older_poses(packets, own_id, batch);
                // A hit, teleport or dependent actor cannot pass this group.
                if packets.len() == before || packets.len() == super::MAX_BATCH_PACKETS {
                    break;
                }
                tokio::select! {
                    biased;
                    () = &mut timer => break,
                    () = receiver.gameplay_pending() => {}
                }
            }
        };
        let due = tokio::select! {
            // A continuous stream of older poses must not starve a due group.
            biased;
            () = self.wait(batch, connection) => true,
            () = motion => false,
        };
        receiver.collect_older_poses(packets, own_id, batch);
        if packets.is_empty() {
            SpawnOrder::ActorsFirst
        } else if due {
            SpawnOrder::MotionFirst
        } else {
            self.next_motion = Some(Instant::now() + Self::MOTION_GAP);
            SpawnOrder::MotionOnly
        }
    }

    async fn wait(&mut self, batch: &Spawns<Bytes>, connection: u64) {
        let start = batch.queued + Duration::from_millis(4 + (connection.wrapping_mul(13) % 16));
        let due = self
            .next
            .map_or(start, |next| start.max(next))
            .min(batch.queued + Self::MAX_AGE);
        if due > Instant::now() {
            tokio::time::sleep_until(due).await;
        }
        self.next = Some(Instant::now() + Self::INTERVAL);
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
                // The remaining pose goes first without breaking the next shared encoding.
                assert!(active.is_none());
                assert_eq!(count, 1);
                assert_eq!(packets[0].data, motion);
                packets.clear();
                assert_eq!(
                    rx.recv_writer(&mut packets, &mut active).await,
                    frames.len()
                );
            } else {
                assert_eq!(count, frames.len());
            }
            assert!(active.is_some_and(|batch| Arc::ptr_eq(&batch, &next)));
            assert!(packets.is_empty());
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

    fn tracked_group() -> Result<Arc<Spawns<Bytes>>, Box<dyn std::error::Error>> {
        let frames: Arc<[Bytes]> = (0..96u8)
            .rev()
            .map(|index| {
                let mut data = vec![0; 96];
                data[..3].copy_from_slice(&[ADD_ACTOR as u8, 2, 32 + index]);
                Bytes::from(data)
            })
            .collect();
        let batch = Spawns::prepare(&frames, frames.len() * 96).ok_or("expected shared batch")?;
        assert_eq!(batch.first_id, 32);
        Ok(batch)
    }

    fn player_pose(id: u8) -> Result<Bytes, Box<dyn std::error::Error>> {
        let mut data = [0; 30];
        data[0] = id;
        frame_raw_packet(sculith_data::bedrock_packet::MOVE_PLAYER, &data)
            .ok_or_else(|| "invalid player pose".into())
    }

    fn contact_push(actor: u8, tick: u8) -> Result<Bytes, Box<dyn std::error::Error>> {
        let mut motion = [0; 14];
        motion[0] = actor;
        motion[13] = tick;
        frame_raw_packet(sculith_data::bedrock_packet::SET_ACTOR_MOTION, &motion)
            .ok_or_else(|| "invalid push".into())
    }

    #[tokio::test(start_paused = true)]
    async fn a_collision_push_keeps_the_spawn_timer_but_a_hit_interrupts_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut delivery = ActorDelivery::begin(batch.frames.len());
        tx.send_group(&batch.frames, Some(&batch), &mut delivery)?;
        let push = contact_push(1, 23)?;
        tx.send(OutgoingPacket::normal(player_pose(2)?))?;
        tx.send_collision_push(push.clone())?;
        tx.send(OutgoingPacket::normal(player_pose(3)?))?;
        let start = Instant::now();
        let mut pacer = SpawnPacer::default();
        let mut out = Vec::new();
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::MotionOnly
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].data, player_pose(2)?);
        assert_eq!(out[1].data, push);
        assert_eq!(out[2].data, player_pose(3)?);
        assert_eq!(start.elapsed(), Duration::ZERO);

        out.clear();
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert_eq!(start.elapsed(), Duration::from_millis(4));
        assert!(out.is_empty());

        // Equal bytes from the ordinary damage path are still a fence.
        let now = Instant::now();
        tx.send(OutgoingPacket::normal(push.clone()))?;
        tx.send_collision_push(contact_push(1, 24)?)?;
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert_eq!(now.elapsed(), Duration::ZERO);
        assert!(out.is_empty());
        let mut group = None;
        assert_eq!(
            rx.recv_writer(&mut out, &mut group).await,
            batch.frames.len() + 1
        );
        assert!(group.is_some_and(|g| Arc::ptr_eq(&g, &batch)));
        assert_eq!(out[0].data, push);
        assert_eq!(
            rx.recv().await.ok_or("missing push")?.data,
            contact_push(1, 24)?
        );
        Ok(())
    }

    #[test]
    fn queued_pushes_recheck_the_viewer_and_release_unsent_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        for (viewer, actor, tick) in [
            (None, 1, 1),
            (Some(1), 2, 1),
            (Some(1), 1, 0),
            (Some(32), 32, 1),
        ] {
            let push = contact_push(actor, tick)?;
            let (tx, rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
            let pending = AtomicUsize::new(push.len() + 5);
            let mut writer = packet_queue::PendingWrites::new(rx, &pending);
            tx.send_collision_push(push.clone())?;
            writer
                .receiver
                .collect_older_poses(&mut writer.packets, viewer, &batch);
            assert!(writer.packets.is_empty());
            drop(writer);
            assert_eq!(pending.load(Ordering::Acquire), 5);
            assert_eq!(
                tx.send_collision_push(push.clone())
                    .err()
                    .ok_or("queue accepted a closed push")?
                    .0
                    .data,
                push
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn dense_spawns_spread_first_writes_and_cap_debt()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let mut first = SpawnPacer::default();
        let mut second = SpawnPacer::default();
        let start = Instant::now();
        first.wait(&batch, 0).await;
        let a = start.elapsed();
        second.wait(&batch, 1).await;
        let b = start.elapsed();
        assert!(a > Duration::ZERO && b > a);
        first.wait(&batch, 0).await;
        assert!(start.elapsed() >= a + SpawnPacer::INTERVAL);
        tokio::time::advance(SpawnPacer::MAX_AGE).await;
        let ready = Instant::now();
        first.wait(&batch, 0).await;
        first.wait(&batch, 0).await;
        assert_eq!(Instant::now(), ready);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn gameplay_interrupts_a_dense_spawn_timer_without_promoting_its_own_actor()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut delivery = ActorDelivery::begin(batch.frames.len());
        for _ in 0..8 {
            tx.send_group(&batch.frames, Some(&batch), &mut delivery)?;
        }
        let mut group = None;
        let mut out = Vec::new();
        assert_eq!(
            rx.recv_writer(&mut out, &mut group).await,
            batch.frames.len()
        );
        let active = group.ok_or("missing initial group")?;
        let mut pacer = SpawnPacer::default();
        let start = Instant::now();
        let (first, sent) = tokio::join!(
            pacer.poll_motion(&active, 0, &mut rx, &mut out, Some(1)),
            async {
                tokio::time::sleep(Duration::from_millis(2)).await;
                tx.send(OutgoingPacket::normal(player_pose(7)?))?;
                tx.send(OutgoingPacket::normal(player_pose(32)?))?;
                tx.send(OutgoingPacket::normal(player_pose(3)?))?;
                Ok::<_, Box<dyn std::error::Error>>(())
            }
        );
        sent?;
        assert_eq!(first, SpawnOrder::MotionOnly);
        assert!(start.elapsed() <= Duration::from_millis(3));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, player_pose(7)?);
        out.clear();
        let ready = Instant::now();
        assert_eq!(
            pacer
                .poll_motion(&active, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert!(out.is_empty());
        for _ in 1..8 {
            let mut next = None;
            rx.recv_writer(&mut out, &mut next).await;
            let active = next.ok_or("lost spawn group")?;
            assert_eq!(
                pacer
                    .poll_motion(&active, 0, &mut rx, &mut out, Some(1))
                    .await,
                SpawnOrder::ActorsFirst
            );
        }
        assert_eq!(ready.elapsed(), Duration::ZERO);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, player_pose(32)?);
        assert_eq!(out[1].data, player_pose(3)?);
        assert!(rx.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn staggered_player_poses_share_a_write_and_a_hit_ends_the_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut pacer = SpawnPacer::default();
        let mut out = Vec::new();
        let start = Instant::now();
        tx.send_classified(OutgoingPacket::normal(player_pose(2)?), ordinary_pose)?;
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::MotionOnly
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, player_pose(2)?);
        out.clear();
        let hit = contact_push(1, 24)?;
        let flushed = {
            let mut next = pin!(pacer.poll_motion(&batch, 0, &mut rx, &mut out, Some(1)));
            let mut cx = Context::from_waker(Waker::noop());
            for id in 3..=20 {
                tx.send_classified(OutgoingPacket::normal(player_pose(id)?), ordinary_pose)?;
                assert!(next.as_mut().poll(&mut cx).is_pending());
            }
            tx.send(OutgoingPacket::normal(hit.clone()))?;
            next.as_mut().poll(&mut cx)
        };
        assert_eq!(flushed, Poll::Ready(SpawnOrder::MotionOnly));
        assert_eq!(out.len(), 18);
        for (pose, id) in out.iter().zip(3..=20) {
            assert_eq!(pose.data, player_pose(id)?);
        }
        out.clear();
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert!(out.is_empty());
        assert_eq!(rx.try_recv()?.data, hit);
        assert!(rx.is_empty());
        assert_eq!(start.elapsed(), Duration::ZERO);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_poses_flush_before_the_next_actor_without_resetting_its_timer()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut pacer = SpawnPacer::default();
        let mut out = Vec::new();
        let start = Instant::now();
        for id in 2..=3 {
            tx.send_classified(OutgoingPacket::normal(player_pose(id)?), ordinary_pose)?;
            assert_eq!(
                pacer
                    .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                    .await,
                SpawnOrder::MotionOnly
            );
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].data, player_pose(id)?);
            out.clear();
        }
        assert_eq!(start.elapsed(), Duration::from_millis(1));
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert_eq!(start.elapsed(), Duration::from_millis(4));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_actor_deadline_wins_a_tie_with_grouped_motion()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut pacer = SpawnPacer::default();
        let mut out = Vec::new();
        let start = Instant::now();
        tokio::time::advance(Duration::from_millis(3)).await;
        tx.send(OutgoingPacket::normal(player_pose(2)?))?;
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::MotionOnly
        );
        out.clear();
        tx.send(OutgoingPacket::normal(player_pose(3)?))?;
        assert_eq!(
            pacer
                .poll_motion(&batch, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::MotionFirst
        );
        assert_eq!(start.elapsed(), Duration::from_millis(4));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, player_pose(3)?);
        assert!(rx.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn early_poses_keep_the_group_and_cannot_starve_its_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let batch = tracked_group()?;
        let mut delivery = ActorDelivery::begin(batch.frames.len());
        tx.send_group(&batch.frames, Some(&batch), &mut delivery)?;
        let pending = AtomicUsize::new(batch.byte_len);
        let mut writer = packet_queue::PendingWrites::new(rx, &pending);
        writer
            .receiver
            .recv_writer(&mut writer.packets, &mut writer.spawns)
            .await;
        let active = writer.spawns.as_ref().ok_or("missing held group")?;
        assert!(Arc::ptr_eq(active, &batch));
        let mut pacer = SpawnPacer::default();
        for id in 2..=4 {
            tokio::time::advance(Duration::from_millis(1)).await;
            tx.send(OutgoingPacket::normal(player_pose(id)?))?;
            assert_eq!(
                pacer
                    .poll_motion(
                        active,
                        0,
                        &mut writer.receiver,
                        &mut writer.packets,
                        Some(1)
                    )
                    .await,
                SpawnOrder::MotionOnly
            );
            assert_eq!(writer.packets.len(), 1);
            assert_eq!(writer.packets[0].data, player_pose(id)?);
            writer.packets.clear();
            assert!(pacer.next.is_none());
        }
        tokio::time::advance(Duration::from_millis(48)).await;
        tx.send(OutgoingPacket::normal(player_pose(5)?))?;
        let due = Instant::now();
        assert_eq!(
            pacer
                .poll_motion(
                    active,
                    0,
                    &mut writer.receiver,
                    &mut writer.packets,
                    Some(1)
                )
                .await,
            SpawnOrder::MotionFirst
        );
        assert_eq!(Instant::now(), due);
        assert_eq!(pacer.next, Some(due + SpawnPacer::INTERVAL));
        assert_eq!(writer.packets.len(), 1);
        assert_eq!(writer.packets[0].data, player_pose(5)?);
        writer.packets.clear();
        assert!(writer.receiver.is_empty());
        assert_eq!(pending.load(Ordering::Relaxed), batch.byte_len);
        drop(writer);
        assert_eq!(pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_pose_cannot_pass_its_spawn_while_the_writer_holds_the_only_group()
    -> Result<(), Box<dyn std::error::Error>> {
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let group = tracked_group()?;
        let mut pacer = SpawnPacer::default();
        let mut out = Vec::new();
        tx.send(OutgoingPacket::normal(player_pose(32)?))?;
        assert_eq!(
            pacer
                .poll_motion(&group, 0, &mut rx, &mut out, Some(1))
                .await,
            SpawnOrder::ActorsFirst
        );
        assert!(out.is_empty());
        assert_eq!(rx.recv().await.ok_or("lost pose")?.data, player_pose(32)?);
        Ok(())
    }

    #[tokio::test]
    async fn old_player_poses_pass_stationary_groups_but_never_cross_a_fence()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let other = tracked_group()?;
        let mut teleport = player_pose(6)?.to_vec();
        teleport[26] = 2;
        let (signal, _done) = tokio::sync::oneshot::channel();
        for barrier in [
            OutgoingPacket::normal(player_pose(32)?),
            OutgoingPacket::normal(player_pose(1)?),
            OutgoingPacket::normal(Bytes::from(teleport)),
            OutgoingPacket::priority(player_pose(7)?, signal),
        ] {
            let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
            let mut delivery = ActorDelivery::begin(batch.frames.len());
            tx.send_group(&batch.frames, Some(&batch), &mut delivery)?;
            tx.send_group(&other.frames, Some(&other), &mut delivery)?;
            let fence = barrier.data.clone();
            for id in [3, 5] {
                tx.send(OutgoingPacket::normal(player_pose(id)?))?;
            }
            tx.send(barrier)?;
            tx.send(OutgoingPacket::normal(player_pose(4)?))?;
            let mut poses = Vec::new();
            rx.collect_older_poses(&mut poses, Some(1), &batch);
            assert_eq!(poses.len(), 2);
            assert_eq!(poses[0].data, player_pose(3)?);
            assert_eq!(poses[1].data, player_pose(5)?);
            poses.clear();
            rx.collect_older_poses(&mut poses, Some(1), &batch);
            assert!(poses.is_empty());
            let mut next = None;
            assert_eq!(
                rx.recv_writer(&mut poses, &mut next).await,
                batch.frames.len()
            );
            assert!(next.is_some_and(|group| Arc::ptr_eq(&group, &batch)));
            let mut next = None;
            assert_eq!(
                rx.recv_writer(&mut poses, &mut next).await,
                other.frames.len() + 2
            );
            assert!(next.is_some_and(|group| Arc::ptr_eq(&group, &other)));
            assert_eq!(poses[0].data, fence);
            assert_eq!(poses[1].data, player_pose(4)?);
            assert!(rx.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_motion_deadline_leaves_a_shared_spawn_intact()
    -> Result<(), Box<dyn std::error::Error>> {
        let batch = tracked_group()?;
        let (tx, mut rx) = packet_queue::channel::<OutgoingPacket, Bytes>();
        let mut delivery = ActorDelivery::begin(batch.frames.len());
        tx.send(OutgoingPacket::normal(player_pose(3)?))?;
        tx.send_group(&batch.frames, Some(&batch), &mut delivery)?;
        let mut poses = Vec::new();
        assert_eq!(rx.recv_motion(&mut poses, 128, Some(1)).await, 1);
        rx.finish_motion(&mut poses, 127);
        assert_eq!(poses.len(), 1);
        let mut next = None;
        assert_eq!(
            rx.recv_writer(&mut poses, &mut next).await,
            batch.frames.len()
        );
        assert!(next.is_some_and(|group| Arc::ptr_eq(&group, &batch)));
        assert_eq!(poses.len(), 1);
        Ok(())
    }
}

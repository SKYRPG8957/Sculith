//! A bounded trace of spawn queue and writer delays. The send boundary records
//! acceptance by the local transport. A client trace is needed for receipt time.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use sculith_protocol::{
    codec::{var_long::VarLong, var_ulong::VarULong},
    serial::PacketRead,
};

use super::{BedrockClient, OutgoingPacket, is_actor_spawn};

const TARGET: &str = "sculith::bedrock_outgoing";
const MAX_EVENTS_PER_KIND: usize = 4096;
static QUEUE_EVENTS: AtomicUsize = AtomicUsize::new(0);
static BATCH_EVENTS: AtomicUsize = AtomicUsize::new(0);

pub(super) fn enabled(connection: u64) -> bool {
    connection.is_multiple_of(16) && tracing::enabled!(target: TARGET, tracing::Level::TRACE)
}

fn reserve_event(events: &AtomicUsize) -> bool {
    events
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < MAX_EVENTS_PER_KIND).then_some(count + 1)
        })
        .is_ok()
}

pub(super) fn spawn_runtime_id(frame: &[u8]) -> Option<u64> {
    if !is_actor_spawn(frame) {
        return None;
    }
    let mut data = &frame[1..];
    VarLong::read(&mut data).ok()?;
    let VarULong(runtime_id) = VarULong::read(&mut data).ok()?;
    Some(runtime_id)
}

fn sampled_actor(frame: &[u8]) -> Option<u64> {
    spawn_runtime_id(frame).filter(|id| id.is_multiple_of(8))
}

pub(super) fn unix_ns() -> u128 {
    static CLOCK: OnceLock<(Instant, u128)> = OnceLock::new();
    // Anchor to the wall clock once for correlation with a client on the same
    // host. A wall clock adjustment cannot change measured server intervals.
    let (anchor, epoch_ns) = CLOCK.get_or_init(|| {
        (
            Instant::now(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        )
    });
    epoch_ns + anchor.elapsed().as_nanos()
}

pub(super) struct QueuedSpawn {
    runtime_id: u64,
    queued_ns: u128,
}

impl QueuedSpawn {
    pub(super) fn sample_enabled(frame: &[u8]) -> Option<Self> {
        let runtime_id = sampled_actor(frame)?;
        reserve_event(&QUEUE_EVENTS).then(|| Self {
            runtime_id,
            queued_ns: unix_ns(),
        })
    }

    pub(super) fn record_queued(self, connection: u64) {
        tracing::trace!(
            target: TARGET,
            connection,
            runtime_id = self.runtime_id,
            queued_ns = self.queued_ns,
            "Bedrock spawn queued"
        );
    }
}

/// One queue entry has one publication timestamp, even if the writer later
/// splits it across batches. Record only accepted groups, outside the queue lock.
#[cold]
pub(super) fn record_group(connection: u64, frames: &[bytes::Bytes], queued_ns: u128) {
    for runtime_id in frames.iter().filter_map(|frame| sampled_actor(frame)) {
        if !reserve_event(&QUEUE_EVENTS) {
            break;
        }
        QueuedSpawn {
            runtime_id,
            queued_ns,
        }
        .record_queued(connection);
    }
}

pub(super) struct BatchTiming {
    connection: u64,
    viewer_runtime_id: u64,
    first_runtime_id: u64,
    last_runtime_id: u64,
    packet_count: usize,
    batch_ns: u128,
}

impl BatchTiming {
    pub(super) fn sample(
        connection: u64,
        viewer_runtime_id: Option<u64>,
        group: &[OutgoingPacket],
    ) -> Option<Self> {
        Self::sample_frames(
            connection,
            viewer_runtime_id,
            group.iter().map(|packet| packet.data.as_ref()),
        )
    }

    pub(super) fn sample_frames<'a>(
        connection: u64,
        viewer_runtime_id: Option<u64>,
        group: impl DoubleEndedIterator<Item = &'a [u8]> + ExactSizeIterator,
    ) -> Option<Self> {
        let viewer_runtime_id = viewer_runtime_id?;
        if !enabled(connection) {
            return None;
        }
        let packet_count = group.len();
        let mut actors = group.filter_map(sampled_actor);
        let first_runtime_id = actors.next()?;
        reserve_event(&BATCH_EVENTS).then(|| Self {
            connection,
            viewer_runtime_id,
            first_runtime_id,
            last_runtime_id: actors.next_back().unwrap_or(first_runtime_id),
            packet_count,
            batch_ns: unix_ns(),
        })
    }

    pub(super) async fn record_accepted(
        self,
        client: &BedrockClient,
        prepared_ns: u128,
        bytes: usize,
    ) {
        // Sample only traced viewers. Querying the stream takes the WebRTC
        // core lock, so timestamp acceptance before awaiting its state.
        let accepted_ns = unix_ns();
        let pending_including_batch_bytes = client.pending_bytes.load(Ordering::Relaxed);
        let outstanding = client.session.reliable_outstanding_bytes().await;
        tracing::trace!(
            target: TARGET,
            connection = self.connection,
            viewer_runtime_id = self.viewer_runtime_id,
            first_runtime_id = self.first_runtime_id,
            last_runtime_id = self.last_runtime_id,
            packet_count = self.packet_count,
            bytes,
            batch_ns = self.batch_ns,
            prepared_ns,
            accepted_ns,
            pending_including_batch_bytes,
            outstanding_bytes = outstanding,
            sampled_ns = unix_ns(),
            "Bedrock spawn batch sent"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::bedrock_packet::ADD_ACTOR;

    #[test]
    fn spawn_timing_samples_the_runtime_id_of_a_canonical_frame() {
        let header = ADD_ACTOR as u8;
        assert_eq!(sampled_actor(&[header, 33, 0xa0, 1]), Some(160));
        assert_eq!(sampled_actor(&[header, 33, 0xa1, 1]), None);
        assert_eq!(sampled_actor(&[header, 33, 0x80]), None);
        assert_eq!(sampled_actor(&[header | 0x80, 0, 33, 0xa0, 1]), None);
    }
}

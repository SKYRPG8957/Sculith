use std::{
    future::Future,
    net::SocketAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::{BufMut, Bytes, BytesMut};
use sculith_auth::p384::PublicKey;
use sculith_protocol::MAX_PACKET_DATA_SIZE;
use tokio::sync::{Mutex, Notify, RwLock, mpsc};
use tracing::{debug, warn};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent},
    peer_connection::PeerConnection,
};

use super::super::CloseSignal;
use super::diagnostics::ConnectionLog;
use super::ice_router::Registration;

const RELIABLE_CHANNEL: &str = "ReliableDataChannel";
const UNRELIABLE_CHANNEL: &str = "UnreliableDataChannel";
pub(super) const VANILLA_SCTP_MESSAGE_SIZE: u32 = 256 * 1024;
const MAX_SEGMENTS: usize = 256;
// The batch decoder limits decoded data separately. Leave room for wire framing and Deflate overhead.
const MAX_ENCODED_BATCH_SIZE: usize = 2 * MAX_PACKET_DATA_SIZE;
const CHANNEL_SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const RELIABLE_FLUSH_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Channel {
    Reliable = 1,
    Unreliable = 2,
}

impl Channel {
    const fn claim(self, previous: u8) -> bool {
        // The second stream is optional. Either stream can be announced first,
        // and a queued message can arrive before the corresponding open event.
        matches!(self, Self::Reliable) && previous & Self::Reliable as u8 == 0
    }
}

pub(super) type IncomingSession = (Arc<NetherNetSession>, SocketAddr);

async fn wait_for_reliable_delivery<F, Fut>(
    timeout: Duration,
    mut outstanding_bytes: F,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<usize, String>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            match outstanding_bytes().await {
                Ok(0) => return Ok(()),
                Ok(_) => tokio::time::sleep(RELIABLE_FLUSH_POLL_INTERVAL).await,
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for reliable messages to be acknowledged".to_string())?
}

/// A WebRTC connection carrying complete Bedrock batch packets.
pub struct NetherNetSession {
    peer: Arc<dyn PeerConnection>,
    reliable: RwLock<Option<Arc<dyn DataChannel>>>,
    unreliable: RwLock<Option<Arc<dyn DataChannel>>>,
    fragments: Mutex<FragmentBuffer>,
    packets: Mutex<mpsc::Receiver<Bytes>>,
    packet_sender: mpsc::Sender<Bytes>,
    segment_payload_limit: AtomicUsize,
    open_channels: AtomicU8,
    accepted: AtomicBool,
    ready: Notify,
    closed: CloseSignal,
    client_public_key: Option<PublicKey>,
    address: SocketAddr,
    incoming: mpsc::Sender<IncomingSession>,
    ice_route: StdMutex<Option<Registration>>,
    log: ConnectionLog,
}

impl NetherNetSession {
    pub(super) fn new(
        peer: Arc<dyn PeerConnection>,
        client_public_key: Option<PublicKey>,
        address: SocketAddr,
        incoming: mpsc::Sender<IncomingSession>,
        log: ConnectionLog,
    ) -> Self {
        let (packet_sender, packets) = mpsc::channel(4096);
        Self {
            peer,
            reliable: RwLock::new(None),
            unreliable: RwLock::new(None),
            fragments: Mutex::new(FragmentBuffer::default()),
            packets: Mutex::new(packets),
            packet_sender,
            segment_payload_limit: AtomicUsize::new(0),
            open_channels: AtomicU8::new(0),
            accepted: AtomicBool::new(false),
            ready: Notify::new(),
            closed: CloseSignal::default(),
            client_public_key,
            address,
            incoming,
            ice_route: StdMutex::new(None),
            log,
        }
    }

    #[cfg(test)]
    pub(in crate::net::bedrock) async fn test_session(address: SocketAddr) -> Arc<Self> {
        use webrtc::peer_connection::{PeerConnectionBuilder, PeerConnectionEventHandler};

        struct NoopHandler;
        impl PeerConnectionEventHandler for NoopHandler {}

        let peer = Box::pin(
            PeerConnectionBuilder::new()
                .with_handler(Arc::new(NoopHandler))
                .with_udp_addrs(vec![address])
                .build(),
        )
        .await
        .expect("create a loopback peer");
        let (incoming, _) = mpsc::channel(1);
        Arc::new(Self::new(
            Arc::new(peer),
            None,
            address,
            incoming,
            ConnectionLog::default(),
        ))
    }

    pub(super) fn set_ice_route(&self, route: Registration) {
        let mut slot = self
            .ice_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.is_closed() {
            *slot = Some(route);
        }
    }

    pub(in crate::net::bedrock) fn stage(&self, name: &'static str) {
        self.log.record(format_args!("{name}"));
    }

    pub(in crate::net::bedrock) fn protocol(&self, value: i32) {
        self.log
            .record(format_args!("network_settings protocol={value}"));
    }

    pub(in crate::net::bedrock) fn idle_timeout(
        &self,
        idle: Duration,
        queued_bytes: usize,
        columns: Option<(usize, usize)>,
    ) {
        self.log
            .idle_timeout(idle.as_millis(), queued_bytes, columns);
    }

    pub(in crate::net::bedrock) fn disconnect(&self, reason: crate::net::DisconnectReason) {
        self.log
            .record(format_args!("disconnect reason={reason:?}"));
    }

    /// The WebRTC handler holds only a weak reference. Keep this session alive
    /// from the SDP reply until the listener or a channel task takes ownership.
    pub(super) fn watch_channel_setup(self: &Arc<Self>) {
        let session = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = session.ready.notified() => {}
                () = session.closed.wait() => {}
                () = tokio::time::sleep(CHANNEL_SETUP_TIMEOUT) => {
                    if !session.accepted.load(Ordering::Acquire) && !session.is_closed() {
                        session.stage("rejected reason=reliable_channel_timeout");
                        session.close().await;
                    }
                }
            }
        });
    }

    pub(super) async fn attach_channel(
        self: &Arc<Self>,
        channel: Arc<dyn DataChannel>,
    ) -> Result<(), String> {
        let label = channel.label().await.map_err(|e| e.to_string())?;
        let ordered = channel.ordered().await.map_err(|e| e.to_string())?;
        let protocol = channel.protocol().await.map_err(|e| e.to_string())?;
        let negotiated = channel.negotiated().await.map_err(|e| e.to_string())?;
        let max_packet_lifetime = channel
            .max_packet_life_time()
            .await
            .map_err(|e| e.to_string())?;
        let max_retransmits = channel.max_retransmits().await.map_err(|e| e.to_string())?;

        let kind = match label.as_str() {
            RELIABLE_CHANNEL => Channel::Reliable,
            UNRELIABLE_CHANNEL => Channel::Unreliable,
            _ => {
                self.stage("rejected reason=unknown_channel_label");
                return Err("unknown channel label".into());
            }
        };
        self.log.record(format_args!(
            "channel kind={kind:?} ordered={ordered} negotiated={negotiated} protocol_empty={} lifetime={max_packet_lifetime:?} retransmits={max_retransmits:?}",
            protocol.is_empty()
        ));
        let valid = protocol.is_empty()
            && !negotiated
            && max_packet_lifetime.is_none()
            && match kind {
                Channel::Reliable => ordered && max_retransmits.is_none(),
                Channel::Unreliable => !ordered && matches!(max_retransmits, None | Some(0)),
            };
        if !valid {
            self.stage("rejected reason=channel_parameters");
            return Err("invalid channel parameters".into());
        }
        let mut slot = match kind {
            Channel::Reliable => self.reliable.write().await,
            Channel::Unreliable => self.unreliable.write().await,
        };
        if slot.is_some() {
            self.stage("rejected reason=duplicate_channel");
            return Err("duplicate channel".into());
        }
        *slot = Some(channel.clone());
        drop(slot);
        let session = self.clone();
        tokio::spawn(async move {
            // A local close need not deliver a final channel event. It must
            // also release a reader waiting on a full inbound queue.
            tokio::select! {
                () = session.closed.wait() => {}
                result = session.read_channel(kind, channel) => {
                    if result.is_err() {
                        session.close().await;
                    }
                }
            }
        });
        Ok(())
    }

    async fn read_channel(
        self: &Arc<Self>,
        kind: Channel,
        channel: Arc<dyn DataChannel>,
    ) -> Result<(), ()> {
        let mut opened = false;
        let mut first = true;
        while let Some(event) = channel.poll().await {
            if !opened
                && matches!(
                    event,
                    DataChannelEvent::OnOpen | DataChannelEvent::OnMessage(_)
                )
            {
                opened = true;
                self.channel_opened(kind).await?;
            }
            match event {
                DataChannelEvent::OnMessage(msg) => {
                    if first {
                        first = false;
                        self.log.record(format_args!(
                            "first_message kind={kind:?} bytes={}",
                            msg.data.len()
                        ));
                    }
                    if let Err(error) = self.receive_segment(kind, msg.data.into()).await {
                        self.stage("rejected reason=invalid_segment");
                        warn!("Invalid NetherNet message from {}: {error}", self.address);
                        return Err(());
                    }
                }
                DataChannelEvent::OnClose => break,
                DataChannelEvent::OnError => {
                    self.log.record(format_args!("channel_error kind={kind:?}"));
                    warn!(address = %self.address, "Failed to read NetherNet data channel");
                    break;
                }
                _ => {}
            }
        }
        self.log
            .record(format_args!("channel_closed kind={kind:?}"));
        if kind == Channel::Reliable {
            return Err(());
        }
        self.open_channels
            .fetch_and(!(kind as u8), Ordering::AcqRel);
        self.unreliable.write().await.take();
        Ok(())
    }

    async fn channel_opened(self: &Arc<Self>, kind: Channel) -> Result<(), ()> {
        let previous = self.open_channels.fetch_or(kind as u8, Ordering::AcqRel);
        let open = previous | kind as u8;
        self.log.record(format_args!(
            "channel_open kind={kind:?} count={}",
            open.count_ones()
        ));
        if !kind.claim(previous) {
            return Ok(());
        }
        let payload_limit = match self.negotiated_segment_payload().await {
            Ok(limit) => limit,
            Err(error) => {
                self.stage("rejected reason=sctp_message_size");
                warn!(address = %self.address, %error, "Invalid NetherNet SCTP message size");
                return Err(());
            }
        };
        self.segment_payload_limit
            .store(payload_limit, Ordering::Release);
        let Ok(slot) = self.incoming.reserve().await else {
            self.stage("rejected reason=listener_closed");
            return Err(());
        };
        if self.is_closed() {
            return Err(());
        }
        self.accepted.store(true, Ordering::Release);
        self.log.record(format_args!(
            "accepted channels={} payload_limit={payload_limit}",
            open.count_ones()
        ));
        debug!(address = %self.address, payload_limit, "Accepted Bedrock NetherNet connection");
        slot.send((self.clone(), self.address));
        self.ready.notify_one();
        Ok(())
    }

    async fn negotiated_segment_payload(&self) -> Result<usize, String> {
        let sctp = self
            .peer
            .sctp()
            .await
            .ok_or_else(|| "SCTP transport is unavailable after channel open".to_string())?;
        let message_size = sctp
            .max_message_size()
            .await
            .map_err(|error| error.to_string())?;
        segment_payload_size(message_size).map_err(str::to_owned)
    }

    async fn receive_segment(&self, channel: Channel, data: Bytes) -> Result<(), String> {
        let (&remaining, payload) = data
            .split_first()
            .ok_or_else(|| "empty data-channel message".to_string())?;
        if payload.is_empty() {
            return Err("empty NetherNet packet segment".to_string());
        }
        let payload = data.slice(1..);
        if channel == Channel::Unreliable {
            if remaining != 0 {
                return Err("fragmented unreliable message".to_string());
            }
            self.packet_sender
                .send(payload)
                .await
                .map_err(|_| "connection is closed".to_string())?;
            return Ok(());
        }

        let packet = {
            let mut fragments = self.fragments.lock().await;
            fragments.push(remaining, payload)?
        };
        if let Some(packet) = packet {
            self.packet_sender
                .send(packet)
                .await
                .map_err(|_| "connection is closed".to_string())?;
        }
        Ok(())
    }

    pub async fn recv(&self) -> Option<Bytes> {
        let mut packets = self.packets.lock().await;
        tokio::select! {
            () = self.closed.wait() => None,
            packet = packets.recv() => packet,
        }
    }

    pub async fn send(&self, data: impl AsRef<[u8]>) -> Result<(), String> {
        if self.is_closed() {
            return Err("connection is closed".to_string());
        }
        let data = data.as_ref();
        let channel = self
            .reliable
            .read()
            .await
            .clone()
            .ok_or_else(|| "reliable channel is not open".to_string())?;
        let payload_limit = self.segment_payload_limit.load(Ordering::Acquire);
        // The Bedrock outgoing task sends each batch to completion before the next.
        for segment in reliable_segments(data, payload_limit)? {
            channel
                .send(segment)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub async fn send_unreliable(&self, data: Bytes) -> Result<(), String> {
        if self.is_closed() {
            return Err("connection is closed".to_string());
        }
        let payload_limit = self.segment_payload_limit.load(Ordering::Acquire);
        if payload_limit == 0 {
            return Err("SCTP message size is unavailable".to_string());
        }
        if data.len() > payload_limit {
            return Err("unreliable NetherNet packet is too large".to_string());
        }
        if self.open_channels.load(Ordering::Acquire) & Channel::Unreliable as u8 == 0 {
            return self.send(data).await;
        }
        let Some(channel) = self.unreliable.read().await.clone() else {
            return self.send(data).await;
        };
        if !data.is_empty() {
            channel
                .send(encode_segment(0, &data))
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Bytes accepted by the reliable stream that SCTP has not acknowledged yet.
    pub(in crate::net::bedrock) async fn reliable_outstanding_bytes(&self) -> Option<usize> {
        let channel = self.reliable.read().await.clone()?;
        channel.outstanding_bytes().await.ok()
    }

    /// Waits for reliable messages to be acknowledged; [`DataChannel::send`] only queues them,
    /// so closing immediately afterwards could discard the final message.
    pub(in crate::net::bedrock) async fn flush_reliable(
        &self,
        timeout: Duration,
    ) -> Result<(), String> {
        let channel = self
            .reliable
            .read()
            .await
            .clone()
            .ok_or_else(|| "reliable channel is not open".to_string())?;

        wait_for_reliable_delivery(timeout, || {
            let channel = channel.clone();
            async move {
                channel
                    .outstanding_bytes()
                    .await
                    .map_err(|error| error.to_string())
            }
        })
        .await
    }

    pub const fn client_public_key(&self) -> Option<&PublicKey> {
        self.client_public_key.as_ref()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_closed()
    }

    pub(super) fn mark_closed(&self) -> bool {
        if !self.closed.close() {
            return false;
        }
        self.log.record(format_args!(
            "closed accepted={} channels={}",
            self.accepted.load(Ordering::Acquire),
            self.open_channels.load(Ordering::Acquire).count_ones()
        ));
        self.ice_route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        true
    }

    pub async fn close(&self) {
        if self.mark_closed() {
            let _ = self.peer.close().await;
        }
    }
}

const fn segment_payload_size(message_size: u32) -> Result<usize, &'static str> {
    // The SCTP message limit includes NetherNet's remaining-segments byte.
    if message_size <= 1 {
        return Err("SCTP message size cannot fit a NetherNet packet segment");
    }
    Ok(message_size as usize - 1)
}

fn reliable_segments(
    data: &[u8],
    payload_limit: usize,
) -> Result<impl Iterator<Item = BytesMut> + '_, &'static str> {
    if payload_limit == 0 {
        return Err("SCTP message size is unavailable");
    }
    let count = data.len().div_ceil(payload_limit);
    if count > MAX_SEGMENTS {
        return Err("Bedrock batch is too large for NetherNet");
    }
    Ok(data
        .chunks(payload_limit)
        .enumerate()
        .map(move |(index, chunk)| encode_segment((count - index - 1) as u8, chunk)))
}

fn encode_segment(remaining: u8, payload: &[u8]) -> BytesMut {
    let mut segment = BytesMut::with_capacity(payload.len() + 1);
    segment.put_u8(remaining);
    segment.extend_from_slice(payload);
    segment
}

#[derive(Default)]
struct FragmentBuffer {
    next_remaining: Option<u8>,
    data: Vec<u8>,
}

impl FragmentBuffer {
    fn push(&mut self, remaining: u8, payload: Bytes) -> Result<Option<Bytes>, String> {
        let batch_size = self.data.len() + payload.len();
        if batch_size > MAX_ENCODED_BATCH_SIZE {
            self.next_remaining = None;
            self.data = Vec::new();
            return Err("encoded NetherNet batch exceeds the size limit".to_string());
        }
        match self.next_remaining {
            None if remaining > 0 => self.next_remaining = Some(remaining - 1),
            None => return Ok(Some(payload)),
            Some(expected) if expected == remaining => {
                self.next_remaining = remaining.checked_sub(1);
            }
            Some(expected) => {
                self.next_remaining = None;
                self.data.clear();
                return Err(format!(
                    "out-of-order fragment: expected {expected}, got {remaining}"
                ));
            }
        }
        if batch_size > self.data.capacity() {
            let capacity = (self.data.capacity() * 2)
                .max(batch_size)
                .min(MAX_ENCODED_BATCH_SIZE);
            self.data.reserve_exact(capacity - self.data.len());
        }
        self.data.extend_from_slice(&payload);
        if remaining == 0 {
            self.next_remaining = None;
            return Ok(Some(Bytes::from(std::mem::take(&mut self.data))));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn reliable_stream_admits_exactly_once_in_either_order() {
        use Channel::{Reliable, Unreliable};
        for (sequence, expected) in [
            (&[Reliable][..], Some(0)),
            (&[Unreliable][..], None),
            (&[Reliable, Unreliable][..], Some(0)),
            (&[Unreliable, Reliable][..], Some(1)),
            (&[Reliable, Reliable, Unreliable, Reliable][..], Some(0)),
        ] {
            let mut open = 0;
            let mut admitted = None;
            for (index, &kind) in sequence.iter().enumerate() {
                if kind.claim(open) {
                    assert!(admitted.replace(index).is_none());
                }
                open |= kind as u8;
            }
            assert_eq!(admitted, expected);
        }
    }

    #[test]
    fn operator_catalog_fits_one_sctp_message_at_the_vanilla_limit() -> Result<(), &'static str> {
        let payload = vec![0x6e; 10_552];
        let limit = segment_payload_size(VANILLA_SCTP_MESSAGE_SIZE)?;
        let segments: Vec<_> = reliable_segments(&payload, limit)?.collect();

        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].len(), 10_553);
        assert_eq!(segments[0][0], 0);
        assert_eq!(&segments[0][1..], payload.as_slice());
        Ok(())
    }

    #[test]
    fn negotiated_small_limit_includes_the_header() -> Result<(), &'static str> {
        let payload = vec![0x6e; 10_552];
        let limit = segment_payload_size(4096)?;
        let segments: Vec<_> = reliable_segments(&payload, limit)?.collect();

        assert_eq!(
            segments.iter().map(|s| (s[0], s.len())).collect::<Vec<_>>(),
            [(2, 4096), (1, 4096), (0, 2363)]
        );
        for (segment, original) in segments.iter().zip(payload.chunks(limit)) {
            assert_eq!(&segment[1..], original);
        }
        Ok(())
    }

    #[test]
    fn segment_count_does_not_wrap_header() -> Result<(), &'static str> {
        assert!(segment_payload_size(0).is_err());
        assert!(segment_payload_size(1).is_err());
        let limit = segment_payload_size(2)?;
        assert!(reliable_segments(&[0; 257], limit).is_err());

        let mut segments = reliable_segments(&[0; 256], limit)?;
        assert_eq!(segments.next().as_deref(), Some(&[255, 0][..]));
        assert_eq!(segments.last().as_deref(), Some(&[0, 0][..]));
        assert!(reliable_segments(&[], limit)?.next().is_none());
        Ok(())
    }

    #[test]
    fn oversized_fragmented_batch_releases_partial_data() -> Result<(), String> {
        let mut fragments = FragmentBuffer {
            next_remaining: Some(0),
            data: vec![0; MAX_ENCODED_BATCH_SIZE - 1],
        };
        assert_eq!(
            fragments
                .push(0, Bytes::from_static(b"x"))?
                .as_ref()
                .map(Bytes::len),
            Some(MAX_ENCODED_BATCH_SIZE)
        );

        fragments.next_remaining = Some(0);
        fragments.data = vec![0; MAX_ENCODED_BATCH_SIZE];
        assert!(fragments.push(0, Bytes::from_static(b"x")).is_err());
        assert_eq!(fragments.data.capacity(), 0);
        assert_eq!(fragments.next_remaining, None);
        let packet = Bytes::from_static(b"next batch");
        assert_eq!(fragments.push(0, packet.clone())?, Some(packet));
        Ok(())
    }

    #[tokio::test]
    async fn reliable_delivery_waits_until_no_bytes_are_outstanding() {
        let polls = Arc::new(AtomicUsize::new(0));
        let result = wait_for_reliable_delivery(Duration::from_secs(1), || {
            let polls = polls.clone();
            async move {
                let poll = polls.fetch_add(1, Ordering::Relaxed);
                Ok(usize::from(poll == 0))
            }
        })
        .await;

        assert!(result.is_ok());
        assert_eq!(polls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn reliable_delivery_wait_is_bounded() {
        let result = wait_for_reliable_delivery(Duration::from_millis(1), || async { Ok(1) }).await;

        assert_eq!(
            result.unwrap_err(),
            "timed out waiting for reliable messages to be acknowledged"
        );
    }

    #[test]
    fn fragments_round_trip() {
        let mut fragments = FragmentBuffer::default();
        assert!(
            fragments
                .push(2, Bytes::from_static(b"one"))
                .unwrap()
                .is_none()
        );
        assert!(
            fragments
                .push(1, Bytes::from_static(b"two"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fragments
                .push(0, Bytes::from_static(b"three"))
                .unwrap()
                .unwrap(),
            "onetwothree"
        );
    }

    #[test]
    fn rejects_out_of_order_fragments_and_recovers() {
        let mut fragments = FragmentBuffer::default();
        assert!(
            fragments
                .push(2, Bytes::from_static(b"one"))
                .unwrap()
                .is_none()
        );
        assert!(fragments.push(0, Bytes::from_static(b"three")).is_err());
        assert_eq!(
            fragments
                .push(0, Bytes::from_static(b"complete"))
                .unwrap()
                .unwrap(),
            "complete"
        );
    }
}

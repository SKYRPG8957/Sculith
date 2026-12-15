use std::{
    collections::HashMap,
    io::{Error, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Weak},
};

use super::direct_udp::DirectUdp;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::trace;
use webrtc::runtime::RecvMeta;

use super::discovery::{
    LanSignal, Packet as DiscoveryPacket, decode_packet, encode_discovery_response, encode_message,
};
use super::ice_socket::IceSocket;
use crate::server::Server;

enum Command {
    Register {
        ufrag: String,
        internal: SocketAddr,
        candidate: Option<SocketAddr>,
        ready: oneshot::Sender<()>,
    },
    Remove {
        ufrag: String,
        internal: SocketAddr,
    },
}

struct Route {
    ufrag: String,
    remote: Option<SocketAddr>,
}

struct DiscoveryIngress {
    server: Weak<Server>,
    network_id: u64,
    signals: mpsc::Sender<LanSignal>,
}

/// Routes every direct-IP peer through Sculith's one public Bedrock UDP socket.
pub(super) struct IceRouter {
    internal_addr: SocketAddr,
    public_addr: SocketAddr,
    commands: mpsc::UnboundedSender<Command>,
    pub(super) direct_udp: Arc<DirectUdp>,
    _stop: DropGuard,
}

pub(super) struct Registration {
    ufrag: String,
    internal: SocketAddr,
    commands: mpsc::UnboundedSender<Command>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Remove {
            ufrag: self.ufrag.clone(),
            internal: self.internal,
        });
    }
}

impl IceRouter {
    pub(super) async fn bind(
        public: IceSocket,
        server: Weak<Server>,
        server_guid: u64,
        stop: CancellationToken,
        signals: mpsc::Sender<LanSignal>,
    ) -> Result<Self, Error> {
        let public_addr = public.local_addr()?;
        let public = public.into_std()?;
        let internal = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        internal.set_nonblocking(true)?;
        let internal_addr = internal.local_addr()?;
        let (commands, receiver) = mpsc::unbounded_channel();
        let (started, ready) = oneshot::channel();
        let stop = stop.child_token();
        let guard = stop.clone().drop_guard();
        // Register both sockets on this thread's own reactor. A Handle to the game
        // runtime would still need a game worker to deliver socket readiness.
        std::thread::Builder::new()
            .name("sculith-bedrock-udp".into())
            .spawn(move || {
                let bound = (|| -> Result<_, Error> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_io()
                        .build()?;
                    let sockets = {
                        let _enter = runtime.enter();
                        (
                            IceSocket::from_std(public)?,
                            Arc::new(UdpSocket::from_std(internal)?),
                        )
                    };
                    Ok((runtime, sockets))
                })();
                let (runtime, (public, internal)) = match bound {
                    Ok(bound) => bound,
                    Err(error) => {
                        let _ = started.send(Err(error));
                        return;
                    }
                };
                let direct = Arc::new(DirectUdp::new(public.clone(), internal_addr));
                if started.send(Ok(direct.clone())).is_err() {
                    return;
                }
                runtime.spawn(send_outbound(
                    public.clone(),
                    internal.clone(),
                    direct.clone(),
                    stop.clone(),
                ));
                runtime.block_on(run(
                    public,
                    internal,
                    receiver,
                    DiscoveryIngress {
                        server,
                        network_id: server_guid,
                        signals,
                    },
                    stop,
                    direct,
                ));
            })?;
        let direct_udp = ready.await.map_err(Error::other)??;
        Ok(Self {
            internal_addr,
            public_addr,
            commands,
            direct_udp,
            _stop: guard,
        })
    }

    pub(super) const fn internal_addr(&self) -> SocketAddr {
        self.internal_addr
    }

    pub(super) const fn public_addr(&self) -> SocketAddr {
        self.public_addr
    }

    pub(super) async fn register(
        &self,
        ufrag: String,
        internal: SocketAddr,
        candidates: Vec<SocketAddr>,
    ) -> Result<Registration, String> {
        let (ready, registered) = oneshot::channel();
        self.commands
            .send(Command::Register {
                ufrag: ufrag.clone(),
                internal,
                candidate: candidates.first().copied(),
                ready,
            })
            .map_err(|_| "ICE listener closed".to_owned())?;
        registered
            .await
            .map_err(|_| "ICE listener closed".to_owned())?;
        Ok(Registration {
            ufrag,
            internal,
            commands: self.commands.clone(),
        })
    }
}

async fn send_outbound(
    public: IceSocket,
    socket: Arc<UdpSocket>,
    direct: Arc<DirectUdp>,
    stop: CancellationToken,
) {
    let mut buffer = vec![0; usize::from(u16::MAX)];
    loop {
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            result = socket.recv_from(&mut buffer) => result,
        };
        let Ok((len, internal)) = result else {
            continue;
        };
        if let Some(remote) = direct.target(internal)
            && let Err(error) = public.send_to(&buffer[..len], remote).await
        {
            trace!(%internal, %remote, %error, "Outbound ICE relay failed");
        }
    }
}

async fn run(
    public: IceSocket,
    internal: Arc<UdpSocket>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    discovery: DiscoveryIngress,
    stop: CancellationToken,
    direct: Arc<DirectUdp>,
) {
    const RECEIVE_BATCH: usize = 8;
    let advertisement_id = rand::random();
    let mut routes = HashMap::<SocketAddr, Route>::new();
    let mut by_ufrag = HashMap::<String, SocketAddr>::new();
    let mut by_remote = HashMap::<SocketAddr, SocketAddr>::new();
    let mut buffers: [_; RECEIVE_BATCH] = std::array::from_fn(|_| vec![0; usize::from(u16::MAX)]);
    let mut buffers = buffers.each_mut().map(|buffer| IoSliceMut::new(buffer));
    let mut meta = [RecvMeta::default(); RECEIVE_BATCH];
    loop {
        let received = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            command = commands.recv() => {
                match command {
                    Some(Command::Register { ufrag, internal, candidate, ready }) => {
                        if let Some(old) = routes.insert(internal, Route {ufrag: ufrag.clone(), remote: None}) {
                            by_ufrag.remove(&old.ufrag);
                            by_remote.retain(|_, route| *route != internal);
                        }
                        direct.set_target(internal, candidate);
                        by_ufrag.insert(ufrag, internal);
                        let _ = ready.send(());
                    }
                    Some(Command::Remove { ufrag, internal }) => {
                        if routes.get(&internal).is_some_and(|route| route.ufrag == ufrag) {
                            routes.remove(&internal);
                            by_ufrag.remove(&ufrag);
                            by_remote.retain(|_, route| *route != internal);
                            direct.set_target(internal, None);
                        }
                    }
                    None => return,
                }
                continue;
            }
            result = public.recv_datagrams(&mut buffers, &mut meta) => result,
        };
        let Ok(received) = received else { continue };
        for (buffer, info) in buffers.iter().zip(&meta).take(received) {
            let remote = info.addr;
            for packet in buffer[..info.len].chunks(info.stride.max(1)) {
                let destination = stun_username(packet)
                    .and_then(|username| {
                        username
                            .split(':')
                            .find_map(|frag| by_ufrag.get(frag).copied())
                    })
                    .or_else(|| by_remote.get(&remote).copied());
                if let Some(destination) = destination {
                    if let Some(route) = routes.get_mut(&destination)
                        && route.remote != Some(remote)
                    {
                        if let Some(previous) = route.remote.replace(remote)
                            && by_remote.get(&previous) == Some(&destination)
                        {
                            by_remote.remove(&previous);
                        }
                        direct.set_target(destination, Some(remote));
                        by_remote.insert(remote, destination);
                    }
                    if !direct.deliver(destination, packet)
                        && let Err(error) = internal.send_to(packet, destination).await
                    {
                        trace!(%remote, %destination, %error, "Inbound ICE relay failed");
                    }
                } else {
                    handle_unroutable(packet, remote, &public, &discovery, advertisement_id).await;
                }
            }
        }
    }
}

async fn handle_unroutable(
    packet: &[u8],
    remote: SocketAddr,
    public: &IceSocket,
    discovery: &DiscoveryIngress,
    advertisement_id: u64,
) {
    let Some(discovery_packet) = decode_packet(packet) else {
        trace!(%remote, length = packet.len(), "Dropped unroutable NetherNet ICE packet");
        return;
    };
    match discovery_packet {
        DiscoveryPacket::Request => {
            if let Some(server) = discovery.server.upgrade()
                && let Ok(response) =
                    encode_discovery_response(&server, discovery.network_id, advertisement_id)
            {
                trace!(%remote, "Received NetherNet discovery request on ICE UDP socket");
                let _ = public.send_to(&response, remote).await;
            }
        }
        DiscoveryPacket::Message {
            sender_id,
            recipient_id,
            data,
        } if recipient_id == discovery.network_id => {
            if data.eq_ignore_ascii_case("ping") {
                trace!(%remote, sender_id, "Received NetherNet Ping signal on ICE UDP socket");
                if let Ok(response) = encode_message(discovery.network_id, sender_id, "Pong") {
                    let _ = public.send_to(&response, remote).await;
                }
            } else {
                let _ = discovery.signals.try_send(LanSignal {
                    socket: public.clone(),
                    address: remote,
                    sender_id,
                    data,
                });
            }
        }
        DiscoveryPacket::Message { .. } => {}
    }
}

fn stun_username(packet: &[u8]) -> Option<&str> {
    if packet.len() < 20 || packet.get(4..8)? != [0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let attributes_length = usize::from(u16::from_be_bytes(packet.get(2..4)?.try_into().ok()?));
    let end = 20usize.checked_add(attributes_length)?;
    if end > packet.len() {
        return None;
    }

    let mut offset = 20usize;
    while offset.checked_add(4)? <= end {
        let attribute = u16::from_be_bytes(packet.get(offset..offset + 2)?.try_into().ok()?);
        let length = usize::from(u16::from_be_bytes(
            packet.get(offset + 2..offset + 4)?.try_into().ok()?,
        ));
        let value_start = offset + 4;
        let value_end = value_start.checked_add(length)?;
        if value_end > end {
            return None;
        }
        if attribute == 0x0006 {
            return std::str::from_utf8(packet.get(value_start..value_end)?).ok();
        }
        offset = value_start.checked_add(length.next_multiple_of(4))?;
    }
    None
}

pub(super) fn proxy_offer(sdp: &str, proxy: SocketAddr) -> (String, Vec<SocketAddr>) {
    let mut candidates = Vec::new();
    let sdp = rewrite_sdp_candidates(sdp, None, |fields| {
        if is_component_one_udp(fields) {
            if let Some(candidate) = candidate_address(fields) {
                candidates.push(candidate);
            }
            fields[4] = proxy.ip().to_string();
            fields[5] = proxy.port().to_string();
        }
    });
    (sdp, candidates)
}

pub(super) fn proxy_answer(
    sdp: &str,
    public_ip: Option<IpAddr>,
    public_port: u16,
    forwarded: bool,
) -> Result<(String, String, SocketAddr), String> {
    let ufrag = sdp
        .lines()
        .find_map(|line| line.strip_prefix("a=ice-ufrag:"))
        .map(str::to_owned)
        .ok_or_else(|| "WebRTC answer has no ICE username fragment".to_string())?;
    let candidate = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=candidate:"))
        .map(|candidate| {
            candidate
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .find(|fields| is_component_one_udp(fields))
        .and_then(|fields| candidate_address(&fields))
        .ok_or_else(|| "WebRTC answer has no UDP host candidate".to_string())?;
    let internal = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), candidate.port());
    let destination = public_ip.map(|ip| SocketAddr::new(ip, public_port));
    let answer = rewrite_sdp_candidates(sdp, destination, |fields| {
        if is_component_one_udp(fields) {
            if let Some(public_ip) = public_ip {
                fields[4] = public_ip.to_string();
            }
            fields[5] = public_port.to_string();
            if forwarded && fields[7] == "host" {
                // A forwarded socket is server-reflexive. Keep the local preference
                // and component, but do not expose the internal relay to clients.
                if let Ok(priority) = fields[3].parse::<u32>() {
                    fields[3] = ((100 << 24) | (priority & 0x00ff_ffff)).to_string();
                }
                fields[7] = "srflx".into();
                fields.splice(8..8, ["raddr", "0.0.0.0", "rport", "0"].map(str::to_owned));
            }
        }
    });
    Ok((answer, ufrag, internal))
}

fn rewrite_sdp_candidates(
    sdp: &str,
    destination: Option<SocketAddr>,
    mut rewrite: impl FnMut(&mut Vec<String>),
) -> String {
    let mut rewritten = String::with_capacity(sdp.len());
    let mut application = false;
    for line in sdp.lines() {
        if let Some(SocketAddr::V4(endpoint)) = destination {
            if line.starts_with("m=") {
                application = false;
                if let Some((port, description)) = line
                    .strip_prefix("m=application ")
                    .and_then(|m| m.split_once(' '))
                    && port != "0"
                {
                    application = true;
                    rewritten.push_str("m=application ");
                    rewritten.push_str(&endpoint.port().to_string());
                    rewritten.push(' ');
                    rewritten.push_str(description);
                    rewritten.push_str("\r\n");
                    continue;
                }
            } else if application && line.starts_with("c=IN IP4 ") {
                rewritten.push_str("c=IN IP4 ");
                rewritten.push_str(&endpoint.ip().to_string());
                rewritten.push_str("\r\n");
                continue;
            }
        }
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            let mut fields = candidate
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            rewrite(&mut fields);
            rewritten.push_str("a=candidate:");
            rewritten.push_str(&fields.join(" "));
        } else {
            rewritten.push_str(line);
        }
        rewritten.push_str("\r\n");
    }
    rewritten
}

fn is_component_one_udp(fields: &[String]) -> bool {
    fields.len() >= 8 && fields[1] == "1" && fields[2].eq_ignore_ascii_case("udp")
}

fn candidate_address(fields: &[String]) -> Option<SocketAddr> {
    Some(SocketAddr::new(
        fields.get(4)?.parse().ok()?,
        fields.get(5)?.parse().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_listener_releases_ports_with_a_live_registration() {
        let public = IceSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let (signals, _receiver) = mpsc::channel(1);
        let router = IceRouter::bind(public, Weak::new(), 1, CancellationToken::new(), signals)
            .await
            .unwrap();
        let public = router.public_addr();
        let internal = router.internal_addr();
        let _registration = router
            .register(
                "peer".into(),
                SocketAddr::from(([127, 0, 0, 1], 1)),
                Vec::new(),
            )
            .await
            .unwrap();
        drop(router);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if UdpSocket::bind(public).await.is_ok() && UdpSocket::bind(internal).await.is_ok()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn binding_request() -> Vec<u8> {
        let username = b"server:client";
        let mut packet = vec![0, 1, 0, 20, 0x21, 0x12, 0xa4, 0x42];
        packet.extend_from_slice(&[0; 12]);
        packet.extend_from_slice(&0x0006u16.to_be_bytes());
        packet.extend_from_slice(&(username.len() as u16).to_be_bytes());
        packet.extend_from_slice(username);
        packet.resize(packet.len().next_multiple_of(4), 0);
        packet
    }

    #[test]
    fn reads_stun_username() {
        assert_eq!(stun_username(&binding_request()), Some("server:client"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn routes_both_directions_while_the_game_executor_is_busy() {
        use std::{net::UdpSocket as StdUdpSocket, time::Duration};
        let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
        let remote = StdUdpSocket::bind(loopback).unwrap();
        let peer = StdUdpSocket::bind(loopback).unwrap();
        for socket in [&remote, &peer] {
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
        }
        let public = IceSocket::bind(loopback).await.unwrap();
        let (signals, _receiver) = mpsc::channel(1);
        let router = IceRouter::bind(public, Weak::new(), 1, CancellationToken::new(), signals)
            .await
            .unwrap();
        let _registration = router
            .register(
                "server".into(),
                peer.local_addr().unwrap(),
                vec![remote.local_addr().unwrap()],
            )
            .await
            .unwrap();

        // These synchronous waits occupy the game's only executor thread. The listener
        // must still forward the binding request, subsequent data, and the peer's reply.
        let request = binding_request();
        let mut buffer = [0; 128];
        for payload in [request.as_slice(), b"movement".as_slice()] {
            remote.send_to(payload, router.public_addr()).unwrap();
            let (len, source) = peer.recv_from(&mut buffer).unwrap();
            assert_eq!(source, router.internal_addr());
            assert_eq!(&buffer[..len], payload);
        }
        peer.send_to(b"reply", router.internal_addr()).unwrap();
        let (len, source) = remote.recv_from(&mut buffer).unwrap();
        assert_eq!(source, router.public_addr());
        assert_eq!(&buffer[..len], b"reply");
    }

    #[test]
    fn proxies_offer_and_answer_candidates() -> Result<(), String> {
        let offer =
            "v=0\r\na=ice-ufrag:client\r\na=candidate:1 1 udp 123 192.168.1.7 50000 typ host\r\n";
        let proxy = SocketAddr::from(([127, 0, 0, 1], 40000));
        let (offer, candidates) = proxy_offer(offer, proxy);
        assert!(offer.contains("127.0.0.1 40000 typ host"));
        assert_eq!(candidates, [SocketAddr::from(([192, 168, 1, 7], 50000))]);

        let answer =
            "v=0\r\na=ice-ufrag:server\r\na=candidate:2 1 udp 456 192.168.1.8 51000 typ host\r\n";
        let (answer, ufrag, internal) =
            proxy_answer(answer, Some([203, 0, 113, 7].into()), 19132, false)?;
        assert!(answer.contains("203.0.113.7 19132 typ host"));
        assert_eq!(ufrag, "server");
        assert_eq!(internal, SocketAddr::from(([127, 0, 0, 1], 51000)));
        Ok(())
    }

    #[test]
    fn forwarded_answer_keeps_the_local_relay_and_advertises_one_udp_endpoint() -> Result<(), String>
    {
        let answer = concat!(
            "v=0\r\n",
            "a=ice-ufrag:key\r\n",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
            "c=IN IP4 0.0.0.0\r\n",
            "a=candidate:2 1 UDP 2130706431 127.0.0.1 52345 typ host generation 0\r\n",
            "a=end-of-candidates\r\n"
        );
        let (wire, key, relay) =
            proxy_answer(answer, Some([198, 51, 100, 74].into()), 29132, true)?;
        assert_eq!(key, "key");
        assert_eq!(relay, SocketAddr::from(([127, 0, 0, 1], 52345)));
        assert!(wire.contains(
            "m=application 29132 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 198.51.100.74\r\n"
        ));
        assert!(wire.contains("a=candidate:2 1 UDP 1694498815 198.51.100.74 29132 typ srflx raddr 0.0.0.0 rport 0 generation 0\r\n"));
        assert!(!wire.contains("52345"));
        assert!(wire.ends_with("a=end-of-candidates\r\n"));
        assert_eq!(wire.matches("a=candidate:").count(), 1);
        Ok(())
    }
}

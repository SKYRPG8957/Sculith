use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Weak},
    time::Duration,
};

use async_trait::async_trait;
use rtc::peer_connection::configuration::setting_engine::SctpMaxMessageSize;
use rtc_ice::mdns::MulticastDnsMode;
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, trace, warn};
use webrtc::{
    data_channel::DataChannel,
    peer_connection::{
        PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfiguration,
        RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceCandidateType, RTCIceConnectionState,
        RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription,
        SettingEngineBuilder,
    },
};

use super::{
    diagnostics::ConnectionLog,
    ice_router::{proxy_answer, proxy_offer},
    identity::{add_server_identity, authenticate_client_offer},
    session::{NetherNetSession, VANILLA_SCTP_MESSAGE_SIZE},
    state::NetherNetState,
};

const fn requires_identity(online_mode: bool, direct_ip: bool, peer: IpAddr) -> bool {
    online_mode && (direct_ip || !is_local_network(peer))
}

/// Whether the address can only belong to this machine or its local network.
const fn is_local_network(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

pub(super) async fn negotiate(
    state: &NetherNetState,
    address: SocketAddr,
    offer: &str,
    candidates: Option<mpsc::Receiver<RTCIceCandidateInit>>,
) -> Result<(String, Arc<NetherNetSession>), String> {
    let log = state.diagnostics.connection();
    log.record(format_args!("offer transport=lan bytes={}", offer.len()));
    Box::pin(negotiate_inner(
        state, address, offer, candidates, None, &log,
    ))
    .await
    .inspect_err(|_| log.record(format_args!("rejected reason=negotiation")))
}

pub(super) async fn negotiate_direct(
    state: &NetherNetState,
    address: SocketAddr,
    offer: &str,
    advertised_ip: Option<IpAddr>,
    log: ConnectionLog,
) -> Result<(String, Arc<NetherNetSession>), String> {
    Box::pin(negotiate_inner(
        state,
        address,
        offer,
        None,
        advertised_ip,
        &log,
    ))
    .await
    .inspect_err(|_| log.record(format_args!("rejected reason=negotiation")))
}

#[expect(
    clippy::too_many_lines,
    reason = "Negotiation coordinates the complete peer lifecycle"
)]
async fn negotiate_inner(
    state: &NetherNetState,
    address: SocketAddr,
    offer: &str,
    candidates: Option<mpsc::Receiver<RTCIceCandidateInit>>,
    advertised_ip: Option<IpAddr>,
    log: &ConnectionLog,
) -> Result<(String, Arc<NetherNetSession>), String> {
    let signaling = if candidates.is_some() { "LAN" } else { "HTTP" };
    let direct_ip = candidates.is_none();
    let (offer, client_public_key) = {
        let offer = offer.to_string();
        // Clients on the local network join without an identity assertion. Discovery signals
        // also arrive on the public game port, where anyone could claim to be such a client.
        let require_identity =
            requires_identity(state.require_client_identity, direct_ip, address.ip());
        let server = state.server.upgrade();
        let oidc_verifier = if require_identity {
            if !offer.lines().any(|line| line.starts_with("a=identity:")) {
                return Err("SDP offer is missing its identity assertion".to_string());
            }
            let server = server.as_ref().ok_or("Bedrock server is stopping")?;
            Some(
                server
                    .bedrock_auth_keys()
                    .await
                    .map_err(|error| {
                        format!("Could not load Bedrock authentication keys: {error}")
                    })?
                    .clone(),
            )
        } else {
            state
                .oidc_verifier
                .as_ref()
                .and_then(|cell| cell.get())
                .cloned()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let compute_pool = server.map(|s| s.compute_pool.clone());
        let compute_task = move || {
            let res = authenticate_client_offer(&offer, require_identity, oidc_verifier.as_ref());
            let _ = tx.send(res);
        };
        if let Some(pool) = compute_pool {
            pool.spawn(compute_task);
        } else {
            rayon::spawn(compute_task);
        }
        rx.await.map_err(|_| "Task cancelled".to_string())?
    }?;

    log.record(format_args!(
        "offer_validated identity_key_present={}",
        client_public_key.is_some()
    ));
    let gathering_notify = Arc::new(tokio::sync::Notify::new());
    let handler = Arc::new(NetherNetEventHandler {
        session: Mutex::new(None),
        log: log.clone(),
        address,
        gathering_notify: gathering_notify.clone(),
    });

    let configuration = rtc_configuration(&state.stun_servers);

    let (offer, remote_candidates) = if direct_ip {
        proxy_offer(&offer, state.ice_router.internal_addr())
    } else {
        (offer, Vec::new())
    };
    let peer = Box::pin(build_peer(
        state,
        configuration,
        handler.clone(),
        direct_ip,
        advertised_ip,
    ))
    .await?;
    let session = Arc::new(NetherNetSession::new(
        peer.clone(),
        client_public_key,
        address,
        state.incoming.clone(),
        log.clone(),
    ));
    *handler.session.lock().await = Some(Arc::downgrade(&session));

    let mut candidate_task = None;
    let result: Result<String, String> = async {
        let offer = RTCSessionDescription::offer(offer).map_err(|error| error.to_string())?;
        peer.set_remote_description(offer)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(mut candidates) = candidates {
            let peer = peer.clone();
            candidate_task = Some(tokio::spawn(async move {
                while let Some(candidate) = candidates.recv().await {
                    if let Err(error) = peer.add_ice_candidate(candidate).await {
                        debug!("Failed to add NetherNet LAN ICE candidate: {error}");
                    }
                }
            }));
        }
        let answer = peer
            .create_answer(None)
            .await
            .map_err(|error| error.to_string())?;
        peer.set_local_description(answer)
            .await
            .map_err(|error| error.to_string())?;
        let _ = tokio::time::timeout(Duration::from_secs(2), gathering_notify.notified()).await;
        let answer = peer
            .local_description()
            .await
            .ok_or_else(|| "WebRTC did not produce a local description".to_string())?;
        let answer = remove_component_two_candidates(&answer.sdp);
        let answer = if direct_ip {
            let (answer, ufrag, internal) = proxy_answer(
                &answer,
                advertised_ip,
                state.advertisement.port,
                state.advertisement.forwarded,
            )?;
            session.set_ice_route(
                state
                    .ice_router
                    .register(ufrag, internal, remote_candidates)
                    .await?,
            );
            answer
        } else {
            answer
        };
        trace!(%address, signaling, "Completed NetherNet negotiation");

        let identity_key = state.identity_key.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let compute_pool = state.server.upgrade().map(|s| s.compute_pool.clone());
        let compute_task = move || {
            let res = add_server_identity(&answer, &identity_key);
            let _ = tx.send(res);
        };
        if let Some(pool) = compute_pool {
            pool.spawn(compute_task);
        } else {
            rayon::spawn(compute_task);
        }
        rx.await.map_err(|_| "Task cancelled".to_string())?
    }
    .await;

    match result {
        Ok(answer) => {
            log.record(format_args!("answer_ready"));
            session.watch_channel_setup();
            Ok((answer, session))
        }
        Err(error) => {
            if let Some(task) = candidate_task {
                task.abort();
            }
            *handler.session.lock().await = None;
            session.close().await;
            Err(error)
        }
    }
}

async fn build_peer(
    state: &NetherNetState,
    configuration: RTCConfiguration,
    handler: Arc<NetherNetEventHandler>,
    direct_ip: bool,
    advertised_ip: Option<IpAddr>,
) -> Result<Arc<dyn PeerConnection>, String> {
    let loopback_peer = handler.address.ip().is_loopback();
    let listen_ip = state.ice_local_addr.ip();
    let ice_bind_ip = if direct_ip || (loopback_peer && listen_ip.is_unspecified()) {
        // Direct ICE is relayed by the loopback router. For local LAN clients,
        // bind explicitly as wildcard ICE gathering skips loopback interfaces.
        state.ice_router.internal_addr().ip()
    } else {
        listen_ip
    };
    let mut setting_engine_builder = SettingEngineBuilder::default()
        .with_sctp_max_message_size(SctpMaxMessageSize::Bounded(VANILLA_SCTP_MESSAGE_SIZE));
    if direct_ip || loopback_peer {
        // The router rewrites direct offers to a numeric address. Local peers
        // use loopback, even on hosts with no multicast-capable interface.
        setting_engine_builder =
            setting_engine_builder.with_multicast_dns_mode(MulticastDnsMode::Disabled);
    }
    if direct_ip && let Some(external_ip) = advertised_ip {
        setting_engine_builder = setting_engine_builder
            .with_nat_1to1_ips(vec![external_ip.to_string()], RTCIceCandidateType::Host);
    }
    let setting_engine = setting_engine_builder.build();
    let mut builder = PeerConnectionBuilder::new();
    if direct_ip {
        // WebRTC shares these reactor threads across connections. Keep ICE,
        // DTLS and SCTP timers moving while world generation occupies game workers.
        let reactors =
            std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2).min(4));
        builder = builder
            .with_runtime(state.ice_router.direct_udp.clone())
            .with_dedicated_reactor_pool_size(reactors);
    }
    Ok(Arc::new(
        Box::pin(
            builder
                .with_configuration(configuration)
                .with_setting_engine(setting_engine)
                .with_handler(handler)
                .with_udp_addrs(vec![SocketAddr::new(ice_bind_ip, 0)])
                .build(),
        )
        .await
        .map_err(|error| error.to_string())?,
    ))
}

fn rtc_configuration(stun_servers: &[String]) -> RTCConfiguration {
    if stun_servers.is_empty() {
        RTCConfigurationBuilder::default().build()
    } else {
        RTCConfigurationBuilder::default()
            .with_ice_servers(vec![RTCIceServer {
                urls: stun_servers.to_vec(),
                ..Default::default()
            }])
            .build()
    }
}

struct NetherNetEventHandler {
    // The peer owns this handler, and the session owns the peer. A strong
    // reference here would retain both after a locally initiated close.
    session: Mutex<Option<Weak<NetherNetSession>>>,
    log: ConnectionLog,
    address: SocketAddr,
    gathering_notify: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl PeerConnectionEventHandler for NetherNetEventHandler {
    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let session = self.session.lock().await.as_ref().and_then(Weak::upgrade);
        if let Some(session) = session
            && let Err(error) = session.attach_channel(channel).await
        {
            self.log.record(format_args!("channel_setup_failed"));
            warn!("Rejected NetherNet data channel: {error}");
            tokio::spawn(async move { session.close().await });
        }
    }

    async fn on_connection_state_change(&self, connection_state: RTCPeerConnectionState) {
        self.log
            .record(format_args!("peer state={connection_state:?}"));
        trace!(?connection_state, address = %self.address, "NetherNet peer connection state changed");
        // ICE can recover from Disconnected. Removing its UDP route here would
        // also discard the very connectivity checks that restore the peer.
        if !matches!(
            connection_state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            return;
        }
        let Some(session) = self
            .session
            .lock()
            .await
            .take()
            .and_then(|peer| peer.upgrade())
        else {
            return;
        };
        if connection_state == RTCPeerConnectionState::Closed {
            session.mark_closed();
        } else {
            // close() can notify this handler again. Finish it outside the callback.
            tokio::spawn(async move {
                session.close().await;
            });
        }
    }

    async fn on_ice_connection_state_change(&self, connection_state: RTCIceConnectionState) {
        self.log
            .record(format_args!("ice state={connection_state:?}"));
        trace!(?connection_state, address = %self.address, "NetherNet ICE connection state changed");
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        trace!(?state, address = %self.address, "NetherNet ICE gathering state changed");
        if state == RTCIceGatheringState::Complete {
            self.gathering_notify.notify_waiters();
        }
    }
}

fn remove_component_two_candidates(sdp: &str) -> String {
    let mut filtered = String::with_capacity(sdp.len());
    for line in sdp.lines().filter(|line| {
        line.strip_prefix("a=candidate:")
            .and_then(|candidate| candidate.split_whitespace().nth(1))
            != Some("2")
    }) {
        filtered.push_str(line);
        filtered.push_str("\r\n");
    }
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_discovery_peers_may_join_without_an_identity()
    -> Result<(), std::net::AddrParseError> {
        for local in [
            "127.0.0.1",
            "192.168.0.7",
            "10.1.2.3",
            "172.16.0.9",
            "169.254.1.1",
            "::1",
            "fe80::1",
            "fd00::2",
            "::ffff:192.168.0.7",
        ] {
            let ip = local.parse()?;
            assert!(!requires_identity(true, false, ip), "{local}");
            assert!(requires_identity(true, true, ip), "{local}");
        }
        for remote in ["203.0.113.5", "172.32.0.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            let ip = remote.parse()?;
            assert!(requires_identity(true, false, ip), "{remote}");
            assert!(!requires_identity(false, false, ip), "{remote}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn local_close_releases_the_session_without_a_peer_callback()
    -> Result<(), Box<dyn std::error::Error>> {
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let handler = Arc::new(NetherNetEventHandler {
            session: Mutex::new(None),
            log: ConnectionLog::default(),
            address,
            gathering_notify: Arc::new(tokio::sync::Notify::new()),
        });
        let peer = Box::pin(
            PeerConnectionBuilder::new()
                .with_handler(handler.clone())
                .with_udp_addrs(vec![address])
                .build(),
        )
        .await?;
        let (incoming, _rx) = mpsc::channel(1);
        let session = Arc::new(NetherNetSession::new(
            Arc::new(peer),
            None,
            address,
            incoming,
            ConnectionLog::default(),
        ));
        let weak = Arc::downgrade(&session);
        *handler.session.lock().await = Some(weak.clone());
        session.watch_channel_setup();
        session.close().await;
        drop(session);
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak.strong_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(weak.upgrade().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn transient_disconnect_keeps_the_route_until_a_terminal_state() {
        for terminal in [
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
        ] {
            let address = SocketAddr::from(([127, 0, 0, 1], 0));
            let session = NetherNetSession::test_session(address).await;
            let handler = NetherNetEventHandler {
                session: Mutex::new(Some(Arc::downgrade(&session))),
                log: ConnectionLog::default(),
                address,
                gathering_notify: Arc::new(tokio::sync::Notify::new()),
            };
            for state in [
                RTCPeerConnectionState::Disconnected,
                RTCPeerConnectionState::Connected,
            ] {
                handler.on_connection_state_change(state).await;
                assert!(!session.is_closed());
                assert!(handler.session.lock().await.is_some());
            }
            handler.on_connection_state_change(terminal).await;
            assert!(
                tokio::time::timeout(Duration::from_secs(2), session.recv())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(handler.session.lock().await.is_none());
        }
    }

    #[test]
    fn data_channel_sdp_only_advertises_component_one() {
        let sdp = "v=0\r\na=candidate:1 1 udp 1 192.0.2.1 19134 typ host\r\na=candidate:1 2 udp 1 192.0.2.1 19134 typ host\r\na=end-of-candidates\r\n";
        assert_eq!(
            remove_component_two_candidates(sdp),
            "v=0\r\na=candidate:1 1 udp 1 192.0.2.1 19134 typ host\r\na=end-of-candidates\r\n"
        );
    }
}

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, Path, State, connect_info::Connected},
    http::{
        HeaderMap, HeaderValue, StatusCode, Uri,
        header::{CONTENT_TYPE, HOST},
        uri::Authority,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::IncomingStream,
};
use sculith_auth::{jwt::Jwks, p384::ecdsa::SigningKey};
use sculith_world::{CURRENT_BEDROCK_MC_PROTOCOL, CURRENT_BEDROCK_MC_VERSION};
use serde::Serialize;
use tokio::{
    net::TcpListener,
    sync::{Mutex, OnceCell, mpsc},
};
use tracing::{debug, info, trace, warn};

use crate::server::Server;

use super::ice_socket::IceSocket;
use super::state::NetherNetState;
use super::{
    advertisement::Advertisement,
    discovery::{LanSignaling, NetherNetDiscovery},
    ice_router::IceRouter,
    peer::negotiate_direct,
    session::IncomingSession,
};

const MAX_SDP_SIZE: usize = 1 << 20;

#[derive(Clone, Copy)]
struct SignalingConnection {
    remote_addr: SocketAddr,
    local_ip: Option<IpAddr>,
}

impl Connected<IncomingStream<'_, TcpListener>> for SignalingConnection {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            remote_addr: *stream.remote_addr(),
            // On a wildcard listener the accepted socket identifies the actual interface.
            local_ip: stream.io().local_addr().ok().map(|address| address.ip()),
        }
    }
}

/// Accepts Bedrock `NetherNet` connections negotiated through Mojang's HTTP endpoint.
pub struct NetherNetListener {
    incoming: Mutex<mpsc::Receiver<IncomingSession>>,
    local_addr: SocketAddr,
}

impl NetherNetListener {
    pub async fn bind(
        server: &Arc<Server>,
        identity_key: Arc<SigningKey>,
        oidc_verifier: Option<Arc<OnceCell<(String, Jwks)>>>,
        ice_socket: IceSocket,
    ) -> std::io::Result<Self> {
        let config = &server.advanced_config.networking.bedrock.nethernet;
        let address = config.address;
        let listener = TcpListener::bind(address).await?;
        let local_addr = listener.local_addr()?;
        let (lan_signals, lan_signal_rx) = mpsc::channel(128);
        let ice_router = Arc::new(
            IceRouter::bind(
                ice_socket,
                Arc::downgrade(server),
                server.server_guid,
                server.stop_token.clone(),
                lan_signals,
            )
            .await?,
        );
        let ice_local_addr = ice_router.public_addr();
        let (incoming, receiver) = mpsc::channel(128);
        let state = NetherNetState {
            server: Arc::downgrade(server),
            incoming,
            identity_key,
            require_client_identity: server.advanced_config.networking.bedrock.online_mode,
            oidc_verifier,
            stun_servers: config.stun_servers.clone().into(),
            ice_local_addr,
            advertisement: Advertisement::new(config, ice_local_addr).await,
            diagnostics: super::diagnostics::Diagnostics::start(config.diagnostics).await,
            ice_router,
            stop_token: server.stop_token.clone(),
        };
        let router = Router::new()
            .route("/v1/join", get(status))
            .route("/join", get(status))
            .route("/v1/ping", get(status))
            .route("/ping", get(status))
            .route("/status", get(status))
            .route("/v1/join/{network_id}", post(join))
            .fallback(unknown_request)
            .layer(DefaultBodyLimit::max(MAX_SDP_SIZE))
            .with_state(state.clone());

        let signaling = LanSignaling::default();
        tokio::spawn(
            signaling
                .clone()
                .receive_game_port(state.clone(), lan_signal_rx),
        );

        match NetherNetDiscovery::bind(local_addr, server.server_guid).await {
            Ok(discovery) => {
                if let Ok(address) = discovery.local_addr() {
                    info!("Bedrock NetherNet LAN discovery is listening on {address}");
                }
                let state = state.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 65_535];
                    loop {
                        tokio::select! {
                            () = state.stop_token.cancelled() => break,
                            result = discovery.receive(&state, &signaling, &mut buffer) => {
                                if let Err(error) = result {
                                    debug!("NetherNet LAN discovery packet failed: {error}");
                                }
                            }
                        }
                    }
                });
            }
            Err(error) => warn!("Failed to bind NetherNet LAN discovery: {error}"),
        }

        let stop_token = server.stop_token.clone();
        tokio::spawn(async move {
            let result = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SignalingConnection>(),
            )
            .with_graceful_shutdown(stop_token.cancelled_owned())
            .await;
            if let Err(error) = result {
                warn!("NetherNet signaling server stopped: {error}");
            }
        });

        info!("Bedrock NetherNet signaling is listening on {local_addr}");
        info!("Bedrock NetherNet ICE is listening on {ice_local_addr}");
        Ok(Self {
            incoming: Mutex::new(receiver),
            local_addr,
        })
    }

    pub async fn accept(&self) -> Option<IncomingSession> {
        self.incoming.lock().await.recv().await
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

async fn unknown_request(
    ConnectInfo(connection): ConnectInfo<SignalingConnection>,
    uri: Uri,
) -> Response {
    let address = connection.remote_addr;
    debug!(%address, %uri, "Unhandled NetherNet signaling request");
    (StatusCode::NOT_FOUND, "Unknown NetherNet endpoint").into_response()
}

/// Server description returned by `GET /v1/join`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetherNetStatus<'a> {
    name: &'a str,
    protocol: u32,
    version: &'static str,
    level: &'a str,
    players: u32,
    max_players: u32,
    game_type: u8,
}

async fn status(
    State(state): State<NetherNetState>,
    ConnectInfo(connection): ConnectInfo<SignalingConnection>,
) -> Response {
    let address = connection.remote_addr;
    let Some(server) = state.server.upgrade() else {
        warn!(%address, "Rejected NetherNet status request because the server is stopping");
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let players = u32::try_from(server.get_player_count()).unwrap_or(u32::MAX);
    let game_type = server
        .defaultgamemode
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .gamemode as u8;
    let status = NetherNetStatus {
        name: &server.advanced_config.networking.bedrock.motd,
        protocol: CURRENT_BEDROCK_MC_PROTOCOL,
        version: CURRENT_BEDROCK_MC_VERSION,
        level: &server.basic_config.default_level_name,
        players,
        max_players: server.advanced_config.networking.bedrock.max_players,
        game_type,
    };
    let Ok(body) = serde_json::to_vec(&status) else {
        warn!(%address, "Failed to encode NetherNet server status");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = (StatusCode::OK, body).into_response();
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    trace!(
        %address,
        players,
        max_players = status.max_players,
        protocol = status.protocol,
        "Sent NetherNet server status"
    );
    response
}

async fn join(
    State(state): State<NetherNetState>,
    ConnectInfo(connection): ConnectInfo<SignalingConnection>,
    Path(network_id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    offer: Bytes,
) -> Response {
    let address = connection.remote_addr;
    let log = state.diagnostics.connection();
    log.record(format_args!("offer transport=http bytes={}", offer.len()));
    trace!(%address, %network_id, length = offer.len(), "Received NetherNet SDP offer");
    if offer.is_empty() {
        log.record(format_args!("rejected reason=empty_offer"));
        debug!(%address, %network_id, "Rejected empty NetherNet SDP offer");
        return (StatusCode::BAD_REQUEST, "Missing SDP offer").into_response();
    }
    let Ok(offer) = String::from_utf8(offer.to_vec()) else {
        log.record(format_args!("rejected reason=invalid_utf8"));
        debug!(%address, %network_id, "Rejected non-UTF-8 NetherNet SDP offer");
        return (StatusCode::BAD_REQUEST, "SDP offer must be UTF-8").into_response();
    };

    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let uri_authority = uri.authority().map(Authority::as_str);
    let numeric = numeric_host(host).or_else(|| numeric_host(uri_authority));
    let advertised_ip = match state
        .advertisement
        .for_join(numeric, connection.local_ip.and_then(ice_ipv4))
    {
        Ok(ip) => ip,
        Err(reason) => {
            log.record(format_args!("rejected reason=public_dns_unavailable"));
            return (StatusCode::SERVICE_UNAVAILABLE, reason).into_response();
        }
    };
    trace!(
        ?host,
        ?uri_authority,
        local_ip = ?connection.local_ip,
        ?advertised_ip,
        advertised_port = state.advertisement.port,
        "Resolved NetherNet advertised address"
    );
    log.record(format_args!(
        "route numeric_host={} forwarded={} private_udp={}",
        numeric.is_some(),
        state.advertisement.forwarded,
        matches!(advertised_ip, Some(IpAddr::V4(ip)) if ip.is_private())
    ));
    match Box::pin(negotiate_direct(
        &state,
        address,
        &offer,
        advertised_ip,
        log,
    ))
    .await
    {
        Ok((answer, _session)) => {
            trace!(%address, %network_id, length = answer.len(), "Returning NetherNet SDP answer");
            let mut response = (StatusCode::OK, answer).into_response();
            response
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
            response
        }
        Err(error) => {
            warn!("NetherNet negotiation with {address} failed: {error}");
            (StatusCode::BAD_REQUEST, error).into_response()
        }
    }
}

fn numeric_host(authority: Option<&str>) -> Option<IpAddr> {
    authority
        .and_then(|authority| authority.parse::<Authority>().ok())
        .and_then(|authority| {
            let host = authority.host();
            let address = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host);
            address.parse().ok()
        })
        .and_then(ice_ipv4)
}

fn ice_ipv4(address: IpAddr) -> Option<IpAddr> {
    // The public ICE socket currently carries IPv4 datagrams, including on dual-stack listeners.
    let address = address.to_canonical();
    address.is_ipv4().then_some(address)
}

#[cfg(test)]
mod tests {
    use super::{Advertisement, ice_ipv4, numeric_host};
    use sculith_config::networking::bedrock::NetherNetConfig;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    const LOCAL: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);
    const HOST: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 21));

    #[tokio::test]
    async fn numeric_http_authority_takes_priority_over_the_socket() -> Result<(), &'static str> {
        let config = NetherNetConfig::default();
        let public = Advertisement::new(&config, config.address).await;
        assert_eq!(public.port, 19132);
        assert!(!public.forwarded);
        for authority in ["198.51.100.21:19132", "[::ffff:198.51.100.21]:19132"] {
            assert_eq!(
                public.for_join(numeric_host(Some(authority)), Some(IpAddr::V4(LOCAL)))?,
                Some(HOST)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn unusable_authority_falls_back_to_the_accepted_socket() -> Result<(), &'static str> {
        let config = NetherNetConfig::default();
        let public = Advertisement::new(&config, config.address).await;
        for authority in [
            None,
            Some("bedrock.example:19132"),
            Some("invalid host"),
            Some("[2001:db8::1]:19132"),
        ] {
            assert_eq!(
                public.for_join(numeric_host(authority), Some(IpAddr::V4(LOCAL)))?,
                Some(IpAddr::V4(LOCAL))
            );
        }
        assert_eq!(
            ice_ipv4(IpAddr::V6(LOCAL.to_ipv6_mapped())),
            Some(IpAddr::V4(LOCAL))
        );
        assert_eq!(ice_ipv4(IpAddr::V6(Ipv6Addr::LOCALHOST)), None);
        assert_eq!(public.for_join(None, None)?, None);
        Ok(())
    }
}

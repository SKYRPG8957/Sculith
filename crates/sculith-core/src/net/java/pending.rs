use std::{
    net::SocketAddr,
    num::NonZero,
    sync::{Arc, Weak},
};

use bytes::Bytes;
use sculith_config::networking::compression::CompressionInfo;
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_protocol::{
    ClientPacket, ConnectionState, PacketDecodeError, RawPacket, ServerPacket,
    codec::var_int::VarInt,
    java::{
        client::config::CConfigDisconnect,
        client::login::CLoginDisconnect,
        client::play::CPlayDisconnect,
        packet_decoder::TCPNetworkDecoder,
        packet_encoder::TCPNetworkEncoder,
        server::config::{
            SAcceptCodeOfConduct, SAcknowledgeFinishConfig, SClientInformationConfig,
            SConfigCookieResponse, SConfigPong, SConfigResourcePack, SKeepAlive, SKnownPacks,
            SPluginMessage,
        },
    },
    packet::MultiVersionJavaPacket,
    ser::{NetworkReadExt, NetworkReadSliceExt, NetworkWriteExt, ReadingError},
};
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::{Hand, text::TextComponent, version::JavaMinecraftVersion};
use tokio::{
    io::{BufReader, BufWriter},
    net::TcpStream,
};
use tracing::{debug, error, warn};

use crate::net::ConnectionClose;
use crate::{
    entity::player::ChatMode,
    net::{
        EncryptionError, GameProfile, PacketHandlerResult, PacketRateLimiter, PlayerConfig,
        can_not_join,
    },
    plugin::server::packet::{JavaConnectionPacketReceivedEvent, JavaConnectionPacketSentEvent},
    server::Server,
};

use super::{JavaClient, JavaReadHalf, JavaWriteHalf};

const BRAND_CHANNEL_PREFIX: &str = "minecraft:brand";

/// How long a connection may stay silent before login finishes.
///
/// Once a player is in game, [`JavaClient::progress_player_packets`] keeps the
/// connection honest with keep-alives. Nothing plays that role beforehand, and
/// accepted sockets have no TCP keep-alive either, so a peer that stops talking
/// without closing would otherwise hold its descriptor for the lifetime of the
/// server. The timer covers silence rather than the whole handshake: it is reset
/// on every packet, so a slow but progressing login is never cut off.
const HANDSHAKE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const CONFIG_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const RESOURCE_PACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Copy, Debug)]
pub(super) enum ConfigurationStage {
    Initial,
    ResourcePack {
        id: uuid::Uuid,
        since: std::time::Instant,
    },
    KnownPacks,
    Finished,
}

pub struct PendingConnection {
    pub id: u64,
    pub address: SocketAddr,
    pub server_address: String,
    pub server_port: u16,
    pub(super) configuration_stage: ConfigurationStage,
    pub(super) jukebox_song_count: u32,
    pub(super) biome_registry: Option<super::chunk_data::biomes::BiomeRegistry>,
    pub(super) offered_pack: Option<Arc<dyn crate::resource_pack::java::JavaArchive>>,
    config_keepalive: Option<(i64, std::time::Instant)>,
    next_config_keepalive: std::time::Instant,
    pub version: AtomicCell<JavaMinecraftVersion>,
    pub connection_state: AtomicCell<ConnectionState>,
    pub close_token: ConnectionClose,
    pub network_writer: TCPNetworkEncoder<BufWriter<JavaWriteHalf>>,
    pub network_reader: TCPNetworkDecoder<BufReader<JavaReadHalf>>,
    pub gameprofile: Option<GameProfile>,
    pub config: Option<PlayerConfig>,
    pub brand: Option<String>,
    pub packet_limiter: PacketRateLimiter,
    pub verify_token: Option<[u8; 4]>,
    pub(super) negotiation: Option<super::login::key_exchange::Negotiation>,
    pub vine_challenge: Option<[u8; 16]>,
    pub velocity_message_id: Option<i32>,
    /// Whether a login was started. Used to reject a second `SLoginStart`, which
    /// would otherwise replace an already authenticated profile.
    pub login_started: bool,
    /// Whether `CLoginSuccess` has been sent, mirroring vanilla's
    /// `State::PROTOCOL_SWITCHING`. Login acknowledgement is only valid after it.
    pub login_success_sent: bool,
    /// For the connection packet events.
    server: Weak<Server>,
}

impl PendingConnection {
    #[must_use]
    pub fn new(
        tcp_stream: TcpStream,
        address: SocketAddr,
        id: u64,
        packet_limiter: PacketRateLimiter,
        server: Weak<Server>,
    ) -> Self {
        let (read, write) = tcp_stream.into_split();
        Self::from_transport(
            Box::new(read),
            Box::new(write),
            address,
            id,
            packet_limiter,
            server,
        )
    }

    /// A connection over any byte stream, such as the in-memory pipe of an integrated server.
    #[must_use]
    pub fn from_transport(
        read: JavaReadHalf,
        write: JavaWriteHalf,
        address: SocketAddr,
        id: u64,
        packet_limiter: PacketRateLimiter,
        server: Weak<Server>,
    ) -> Self {
        Self {
            id,
            address,
            server_address: String::new(),
            server_port: 0,
            configuration_stage: ConfigurationStage::Initial,
            jukebox_song_count: 0,
            biome_registry: None,
            offered_pack: None,
            config_keepalive: None,
            next_config_keepalive: std::time::Instant::now() + CONFIG_KEEPALIVE_INTERVAL,
            version: AtomicCell::new(CURRENT_MC_VERSION),
            connection_state: AtomicCell::new(ConnectionState::HandShake),
            close_token: ConnectionClose::new(),
            network_writer: TCPNetworkEncoder::new(BufWriter::new(write)),
            network_reader: TCPNetworkDecoder::new(BufReader::new(read)),
            gameprofile: None,
            config: None,
            brand: None,
            packet_limiter,
            login_started: false,
            login_success_sent: false,
            verify_token: None,
            negotiation: None,
            vine_challenge: None,
            velocity_message_id: None,
            server,
        }
    }

    pub fn close(&self) {
        self.close_token.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.close_token.is_cancelled()
    }

    pub async fn await_close_interrupt(&self) {
        self.close_token.cancelled().await;
    }

    pub fn set_encryption(&mut self, shared_secret: &[u8]) -> Result<(), EncryptionError> {
        let crypt_key: [u8; 16] = shared_secret
            .try_into()
            .map_err(|_| EncryptionError::SharedWrongLength)?;
        self.network_reader
            .set_encryption(&crypt_key)
            .map_err(|_| EncryptionError::AlreadyEncrypted)?;
        self.network_writer
            .set_encryption(&crypt_key)
            .map_err(|_| EncryptionError::AlreadyEncrypted)?;
        Ok(())
    }

    pub fn set_compression(&mut self, compression: &CompressionInfo) {
        if compression.level > 9 {
            error!("Invalid compression level! Clients will not be able to read this!");
        }

        self.network_reader
            .set_compression(compression.threshold as usize);

        self.network_writer
            .set_compression((compression.threshold as usize, compression.level));
    }

    pub async fn get_packet(&mut self) -> Option<RawPacket> {
        if self
            .config_keepalive
            .is_some_and(|(_, sent)| sent.elapsed() >= HANDSHAKE_IDLE_TIMEOUT)
        {
            debug!(
                "Client {} did not acknowledge its configuration keepalive",
                self.id
            );
            return None;
        }
        let resource_since = match self.configuration_stage {
            ConfigurationStage::ResourcePack { since, .. } => Some(since),
            _ => None,
        };
        let resource_deadline =
            resource_since.unwrap_or_else(std::time::Instant::now) + RESOURCE_PACK_TIMEOUT;
        let context = (
            self.translating_server(),
            self.id,
            self.version.load(),
            self.connection_state.load(),
        );
        let packet_result = {
            // Recreating this future on each heartbeat loses partially read frame bytes.
            let packet = self.network_reader.get_raw_packet();
            tokio::pin!(packet);
            let idle = tokio::time::sleep(HANDSHAKE_IDLE_TIMEOUT);
            tokio::pin!(idle);
            loop {
                tokio::select! {
                    () = self.close_token.cancelled() => return None,
                    () = &mut idle => {
                        debug!("Client {} stalled before completing login", self.id);
                        return None;
                    },
                    () = tokio::time::sleep_until(resource_deadline.into()), if resource_since.is_some() => {
                        debug!("Client {} exceeded the resource pack deadline", self.id);
                        return None;
                    },
                    result = &mut packet => break result,
                    () = tokio::time::sleep_until(self.next_config_keepalive.into()), if resource_since.is_some() => {
                        let now = std::time::Instant::now();
                        self.next_config_keepalive = now + CONFIG_KEEPALIVE_INTERVAL;
                        if let Some((_, sent)) = self.config_keepalive {
                            if sent.elapsed() >= HANDSHAKE_IDLE_TIMEOUT {
                                return None;
                            }
                            continue;
                        }
                        let id = rand::random::<i64>();
                        let keepalive = sculith_protocol::java::client::config::CConfigKeepAlive::new(id);
                        let mut bytes = Vec::new();
                        if let Err(error) = JavaClient::write_packet_for_version(&keepalive, CURRENT_MC_VERSION, &mut bytes) {
                            warn!("Cannot encode configuration keepalive: {error}");
                            return None;
                        }
                        let (payload, extras) = Self::translate_outgoing_for(
                            context.0.clone(), context.1, context.2, context.3, bytes.into()
                        ).await;
                        if let Some(payload) = payload
                            && let Err(error) = self.network_writer.write_packet(payload).await
                        {
                            debug!("Cannot send configuration keepalive: {error}");
                            return None;
                        }
                        for extra in extras {
                            if self.network_writer.write_packet(extra).await.is_err() {
                                return None;
                            }
                        }
                        if self.network_writer.flush().await.is_err() {
                            return None;
                        }
                        self.config_keepalive = Some((id, now));
                    },
                }
            }
        };

        match packet_result {
            Ok(packet) => Some(packet),
            Err(err) => {
                if !matches!(err, PacketDecodeError::ConnectionClosed) {
                    debug!("Failed to decode packet from client {}: {}", self.id, err);
                    let text = format!("Error while reading incoming packet {err}");
                    self.kick(TextComponent::text(text)).await;
                }
                None
            }
        }
    }

    /// Packet observers and translators can subscribe for every supported version.
    fn translating_server(&self) -> Option<Arc<Server>> {
        self.server.upgrade()
    }

    /// Encoded for the negotiated native protocol. `JavaConnectionPacketSentEvent` can rewrite it.
    pub async fn send_packet_now<P: ClientPacket>(&mut self, packet: &P) {
        let mut packet_buf = Vec::new();
        if let Err(err) = JavaClient::write_packet_for_version(
            packet,
            self.version.load().native_codec(),
            &mut packet_buf,
        ) {
            error!("Failed to write packet: {err:?}");
            return;
        }
        let (payload, extras) = self.translate_outgoing(Bytes::from(packet_buf)).await;
        if let Some(payload) = payload
            && let Err(err) = self.network_writer.write_packet(payload).await
        {
            warn!("Failed to send packet to client {}: {}", self.id, err);
        }
        for extra in extras {
            if let Err(err) = self.network_writer.write_packet(extra).await {
                warn!("Failed to send extra packet to client {}: {}", self.id, err);
            }
        }
        let _ = self.network_writer.flush().await;
    }

    fn frame_raw_packet(packet_id: i32, payload: &[u8]) -> Option<Bytes> {
        let mut framed = Vec::with_capacity(5 + payload.len());
        framed.write_var_int(&VarInt(packet_id)).ok()?;
        framed.extend_from_slice(payload);
        Some(framed.into())
    }

    /// `JavaConnectionPacketSentEvent` with the native packet. `(None, extras)` when cancelled.
    async fn translate_outgoing(&self, packet_data: Bytes) -> (Option<Bytes>, Vec<Bytes>) {
        Self::translate_outgoing_for(
            self.translating_server(),
            self.id,
            self.version.load(),
            self.connection_state.load(),
            packet_data,
        )
        .await
    }

    async fn translate_outgoing_for(
        server: Option<Arc<Server>>,
        id: u64,
        version: JavaMinecraftVersion,
        state: ConnectionState,
        packet_data: Bytes,
    ) -> (Option<Bytes>, Vec<Bytes>) {
        let Some(server) = server else {
            return (Some(packet_data), Vec::new());
        };
        if !server
            .plugin_manager
            .has_handlers::<JavaConnectionPacketSentEvent>()
        {
            return (Some(packet_data), Vec::new());
        }

        let mut reader = &packet_data[..];
        let Ok(packet_id) = reader.get_var_int() else {
            return (Some(packet_data), Vec::new());
        };
        let payload = packet_data.slice(packet_data.len() - reader.len()..);
        let mut event =
            JavaConnectionPacketSentEvent::new(id, version, state, packet_id.0, payload);
        server.plugin_manager.fire(&server, &mut event).await;
        let extras = event
            .extra_packets
            .iter()
            .filter_map(|(id, payload)| Self::frame_raw_packet(*id, payload))
            .collect();
        if event.cancelled {
            return (None, extras);
        }

        (
            Self::frame_raw_packet(event.packet_id, &event.payload),
            extras,
        )
    }

    /// `JavaConnectionPacketReceivedEvent` with the client's packet; handlers rewrite it to 26.3.
    /// `None` when cancelled.
    async fn translate_incoming(&self, packet: &RawPacket) -> Option<RawPacket> {
        let unchanged = || RawPacket {
            id: packet.id,
            payload: packet.payload.clone(),
        };
        let Some(server) = self.translating_server() else {
            return Some(unchanged());
        };
        if !server
            .plugin_manager
            .has_handlers::<JavaConnectionPacketReceivedEvent>()
        {
            return Some(unchanged());
        }

        let mut event = JavaConnectionPacketReceivedEvent::new(
            self.id,
            self.version.load(),
            self.connection_state.load(),
            packet.id,
            packet.payload.clone(),
        );
        server.plugin_manager.fire(&server, &mut event).await;
        (!event.cancelled).then(|| RawPacket {
            id: event.packet_id,
            payload: event.payload,
        })
    }

    pub async fn kick(&mut self, reason: TextComponent) {
        match self.connection_state.load() {
            ConnectionState::Login => {
                self.send_packet_now(&CLoginDisconnect::new(
                    serde_json::to_string(&reason.0).unwrap_or_else(|_| String::new()),
                ))
                .await;
            }
            ConnectionState::Config => {
                self.send_packet_now(&CConfigDisconnect::new(&reason.get_text()))
                    .await;
            }
            ConnectionState::Play => {
                self.send_packet_now(&CPlayDisconnect::new(&reason)).await;
            }
            _ => {}
        }
        debug!("Closing connection for {}", self.id);
        self.close();
    }

    async fn read_haproxy_header(&mut self) -> bool {
        let Some(reader) = self.network_reader.reader_mut() else {
            return false;
        };
        let close_token = self.close_token.clone();
        let result = tokio::select! {
            () = close_token.cancelled() => {
                debug!("Canceling pending connection HAProxy header read");
                return false;
            },
            () = tokio::time::sleep(HANDSHAKE_IDLE_TIMEOUT) => {
                debug!(
                    "Client {} sent no HAProxy header for {}s, dropping it",
                    self.id,
                    HANDSHAKE_IDLE_TIMEOUT.as_secs()
                );
                return false;
            },
            res = crate::net::proxy::haproxy::read_header(reader) => res,
        };

        match result {
            Ok(Some(address)) => {
                debug!("Updated address from HAProxy header for client {}", self.id);
                self.address = address;
                true
            }
            Ok(None) => true,
            Err(err) => {
                debug!(
                    "Failed to read HAProxy header from client {}: {}",
                    self.id, err
                );
                false
            }
        }
    }

    pub async fn handle_login_sequence(&mut self, server: &Arc<Server>) -> PacketHandlerResult {
        if server.advanced_config.networking.proxy.enabled
            && server.advanced_config.networking.proxy.haproxy.enabled
            && !self.read_haproxy_header().await
        {
            return PacketHandlerResult::Stop;
        }

        while let Some(packet) = self.get_packet().await {
            if !self.packet_limiter.check_packet() {
                warn!(
                    "Pending client {} exceeded packet rate limit (rate: {}/s)",
                    self.id,
                    self.packet_limiter.max_rate()
                );
                self.kick(TextComponent::text(
                    server
                        .advanced_config
                        .networking
                        .java
                        .packet_limiter
                        .kick_message
                        .clone(),
                ))
                .await;
                return PacketHandlerResult::Stop;
            }

            match self.handle_packet(server, &packet).await {
                Ok(result) => {
                    if let Some(result) = result {
                        return result;
                    }
                }
                Err(error) => {
                    let text = format!("Error while reading incoming packet {error}");
                    debug!(
                        "Failed to read incoming packet with id {}: {}",
                        packet.id, error
                    );
                    self.kick(TextComponent::text(text)).await;
                }
            }
        }
        PacketHandlerResult::Stop
    }

    pub async fn handle_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        let Some(packet) = self.translate_incoming(packet).await else {
            return Ok(None);
        };
        let packet = &packet;
        match self.connection_state.load() {
            ConnectionState::HandShake => self.handle_handshake_packet(server, packet).await,
            ConnectionState::Status => self.handle_status_packet(server, packet).await,
            ConnectionState::Login | ConnectionState::Transfer => {
                self.handle_login_packet(server, packet).await
            }
            ConnectionState::Config => self.handle_config_packet(server, packet).await,
            ConnectionState::Play => Ok(None),
        }
    }

    async fn handle_handshake_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling handshake group");
        let mut payload = &packet.payload[..];
        match packet.id {
            0 => {
                self.handle_handshake(
                    server,
                    sculith_protocol::java::server::handshake::SHandShake::read(
                        &mut payload,
                        &CURRENT_MC_VERSION,
                    )?,
                )
                .await;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Handshake State",
                packet.id
            ))),
        }
    }

    async fn handle_status_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling status group");
        let mut payload = &packet.payload[..];
        let version = self.version.load().native_codec();

        match packet.id {
            id if id == sculith_protocol::java::server::status::SStatusRequest::to_id(version) => {
                self.handle_status_request(server).await;
                Ok(None)
            }
            id if id
                == sculith_protocol::java::server::status::SStatusPingRequest::to_id(version) =>
            {
                self.handle_ping_request(
                    sculith_protocol::java::server::status::SStatusPingRequest::read(
                        &mut payload,
                        &version,
                    )?,
                )
                .await;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle java client packet id {} in Status State",
                packet.id
            ))),
        }
    }

    async fn handle_login_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        use sculith_protocol::java::server::login::{SKeyExchange, SOptionsApplied};
        debug!("Handling login group");
        let mut payload = &packet.payload[..];
        let version = self.version.load().native_codec();

        match packet.id {
            id if id == sculith_protocol::java::server::login::SLoginStart::to_id(version) => {
                Ok(self
                    .handle_login_start(
                        server,
                        sculith_protocol::java::server::login::SLoginStart::read(
                            &mut payload,
                            &version,
                        )?,
                    )
                    .await)
            }
            id if version.uses_26_4_layout() && id == SKeyExchange::to_id(version) => {
                let key = SKeyExchange::read(&mut payload, &version)?;
                Ok(self.handle_key_exchange(server, &key).await)
            }
            id if version.uses_26_4_layout() && id == SOptionsApplied::to_id(version) => {
                SOptionsApplied::read(&mut payload, &version)?;
                Ok(self.handle_options_applied(server).await)
            }
            id if id
                == sculith_protocol::java::server::login::SEncryptionResponse::to_id(version) =>
            {
                Ok(self
                    .handle_encryption_response(
                        server,
                        sculith_protocol::java::server::login::SEncryptionResponse::read(
                            &mut payload,
                            &version,
                        )?,
                    )
                    .await)
            }
            id if id
                == sculith_protocol::java::server::login::SLoginPluginResponse::to_id(version) =>
            {
                Ok(self
                    .handle_plugin_response(
                        server,
                        sculith_protocol::java::server::login::SLoginPluginResponse::read(
                            &mut payload,
                            &version,
                        )?,
                    )
                    .await)
            }
            id if id
                == sculith_protocol::java::server::login::SLoginCookieResponse::to_id(version) =>
            {
                self.handle_login_cookie_response(
                    &sculith_protocol::java::server::login::SLoginCookieResponse::read(
                        &mut payload,
                        &version,
                    )?,
                );
                Ok(None)
            }
            id if id
                == sculith_protocol::java::server::login::SLoginAcknowledged::to_id(version) =>
            {
                Ok(self.handle_login_acknowledged(server).await)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Login State",
                packet.id
            ))),
        }
    }

    async fn handle_config_packet(
        &mut self,
        server: &Arc<Server>,
        packet: &RawPacket,
    ) -> Result<Option<PacketHandlerResult>, ReadingError> {
        debug!("Handling config group");
        let mut payload = &packet.payload[..];
        let version = self.version.load().native_codec();

        match packet.id {
            id if id == SClientInformationConfig::to_id(version) => {
                self.handle_client_information_config(SClientInformationConfig::read(
                    &mut payload,
                    &version,
                )?)
                .await;
                Ok(None)
            }
            id if id == SPluginMessage::to_id(version) => {
                self.handle_plugin_message(SPluginMessage::read(&mut payload, &version)?)
                    .await;
                Ok(None)
            }
            id if id == SAcknowledgeFinishConfig::to_id(version) => {
                if !matches!(self.configuration_stage, ConfigurationStage::Finished) {
                    self.kick(TextComponent::text(
                        "Unexpected configuration acknowledgement",
                    ))
                    .await;
                    return Ok(Some(PacketHandlerResult::Stop));
                }
                let Some(profile) = self.gameprofile.clone() else {
                    return Ok(Some(PacketHandlerResult::Stop));
                };
                let config = self.config.clone().unwrap_or_default();
                self.connection_state.store(ConnectionState::Play);
                if let Some(reason) = can_not_join(&profile, &self.address, server).await {
                    self.kick(reason).await;
                    Ok(Some(PacketHandlerResult::Stop))
                } else {
                    Ok(Some(PacketHandlerResult::ReadyToPlay(profile, config)))
                }
            }
            id if id == SKnownPacks::to_id(version) => {
                if matches!(self.configuration_stage, ConfigurationStage::KnownPacks) {
                    let reply = SKnownPacks::read(&mut payload, &version)?;
                    let core = version.native_codec().to_string();
                    let knows_core = reply.known_packs.iter().any(|pack| {
                        pack.namespace == "minecraft" && pack.id == "core" && pack.version == core
                    });
                    self.handle_known_packs(server, knows_core).await;
                }
                Ok(None)
            }
            id if id == SKeepAlive::to_id(version) => {
                let keep_alive = SKeepAlive::read(&mut payload, &version)?;
                if self
                    .config_keepalive
                    .is_some_and(|(id, _)| id == keep_alive.keep_alive_id)
                {
                    self.config_keepalive = None;
                }
                Ok(None)
            }
            id if id == SConfigResourcePack::to_id(version) => {
                self.handle_resource_pack_response(
                    server,
                    SConfigResourcePack::read(&mut payload, &version)?,
                )
                .await;
                Ok(None)
            }
            id if id == SConfigCookieResponse::to_id(version) => {
                self.handle_config_cookie_response(&SConfigCookieResponse::read(
                    &mut payload,
                    &version,
                )?);
                Ok(None)
            }
            id if id == SConfigPong::to_id(version) => {
                let _pong = SConfigPong::read(&mut payload, &version)?;
                Ok(None)
            }
            id if id == SAcceptCodeOfConduct::to_id(version) => {
                let _accept = SAcceptCodeOfConduct::read(&mut payload, &version)?;
                Ok(None)
            }
            _ => Err(ReadingError::Message(format!(
                "Failed to handle packet id {} in Config State",
                packet.id
            ))),
        }
    }

    pub async fn handle_client_information_config(
        &mut self,
        client_information: SClientInformationConfig<'_>,
    ) {
        debug!("Handling client settings");
        if let (Ok(main_hand), Ok(chat_mode)) = (
            Hand::try_from(client_information.main_hand.0),
            ChatMode::try_from(client_information.chat_mode.0),
        ) {
            self.config = Some(PlayerConfig {
                locale: client_information.locale.to_string(),
                view_distance: NonZero::new(client_information.view_distance as u8)
                    .unwrap_or(NonZero::<u8>::MIN),
                chat_mode,
                chat_colors: client_information.chat_colors,
                skin_parts: client_information.skin_parts,
                main_hand,
                text_filtering: client_information.text_filtering,
                server_listing: client_information.server_listing,
            });
        } else {
            self.kick(TextComponent::text("Invalid hand or chat type"))
                .await;
        }
    }

    pub async fn handle_plugin_message(&mut self, plugin_message: SPluginMessage<'_>) {
        debug!("Handling plugin message");
        if plugin_message.channel.starts_with(BRAND_CHANNEL_PREFIX) {
            debug!("Got a client brand");
            let mut brand_slice = plugin_message.data;
            match brand_slice.get_str_bounded_borrowed(256) {
                Ok(brand) => self.brand = Some(brand.to_string()),
                Err(e) => self.kick(TextComponent::text(e.to_string())).await,
            }
        }
    }

    pub async fn handle_resource_pack_response(
        &mut self,
        server: &Server,
        packet: SConfigResourcePack,
    ) {
        let ConfigurationStage::ResourcePack { id, .. } = self.configuration_stage else {
            return;
        };
        if self.version.load() >= JavaMinecraftVersion::V_1_20_3 && packet.uuid != id {
            return;
        }
        let resource_config = &server.advanced_config.resource_pack.java;
        if resource_config.enabled {
            use sculith_protocol::java::server::config::ResourcePackResponseResult;
            match packet.response_result() {
                ResourcePackResponseResult::DownloadSuccess => {
                    self.start_known_packs(server).await;
                }
                ResourcePackResponseResult::Accepted
                | ResourcePackResponseResult::Downloaded
                | ResourcePackResponseResult::Unknown(_) => {}
                ResourcePackResponseResult::Declined => {
                    if resource_config.force {
                        self.kick(TextComponent::text("Required resource pack was declined"))
                            .await;
                    } else {
                        self.start_known_packs(server).await;
                    }
                }
                ResourcePackResponseResult::DownloadFail => {
                    if resource_config.force {
                        self.kick(TextComponent::text("Failed to download resource pack"))
                            .await;
                    } else {
                        self.start_known_packs(server).await;
                    }
                }
                ResourcePackResponseResult::InvalidUrl => {
                    self.kick(TextComponent::text("Invalid resource pack URL"))
                        .await;
                }
                ResourcePackResponseResult::ReloadFailed => {
                    self.kick(TextComponent::text("Failed to reload resource pack"))
                        .await;
                }
                ResourcePackResponseResult::Discarded => {
                    if resource_config.force {
                        self.kick(TextComponent::text("Required resource pack was discarded"))
                            .await;
                    } else {
                        self.start_known_packs(server).await;
                    }
                }
            }
        }
    }

    pub fn handle_config_cookie_response(&self, packet: &SConfigCookieResponse<'_>) {
        debug!(
            "Received cookie_response[config]: key: \"{}\", payload_length: \"{:?}\"",
            packet.key,
            packet.payload.as_ref().map(|p| p.len())
        );
    }
}

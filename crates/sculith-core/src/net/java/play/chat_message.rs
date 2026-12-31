#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_data::world::RAW;

impl JavaClient {
    pub async fn handle_chat_message(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        chat_message: SChatMessage<'_>,
    ) {
        if server.basic_config.allow_chat_reports {
            self.queue_chat(
                server,
                player,
                super::secure_chat::Pending::message(&chat_message),
            );
            return;
        }
        if let Err(error) = Self::validate_chat_text(chat_message.message) {
            if let Some(reason) = error.client_kick_reason() {
                self.kick(TextComponent::text(reason)).await;
            }
            return;
        }
        self.publish_chat(server, player, chat_message.message, None)
            .await;
    }

    pub(super) async fn publish_chat(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        text: &str,
        signed: Option<crate::net::chat::PlayerChatMessage>,
    ) {
        player.update_last_action_time();
        if let Some(command) = text.strip_prefix('/') {
            self.handle_chat_command(player, server, &SChatCommand { command })
                .await;
            return;
        }
        let gameprofile = &player.gameprofile;
        if player.check_chat_spam(server, crate::entity::player::SpamType::Chat) {
            return;
        }

        send_cancellable! {{
            server;
            PlayerChatEvent::new(
                player.clone(),
                text.to_owned(),
                vec![],
                signed.as_ref().and_then(|m|m.signature.as_deref()).map(<[u8]>::to_vec),
            );

            'after: {
                info!("<chat> {}: {}", gameprofile.name, event.message);

                let config = &server.advanced_config;

                let message = match seasonal_events::modify_chat_message(&event.message, config) {
                    Some(m) => m,
                    None => event.message.clone(),
                };

                let decorated_message = TextComponent::chat_decorated(
                    &config.chat.format,
                    &gameprofile.name,
                    &message,
                );

                let entity = &player.get_entity();
                let world = entity.world.load_full();
                let outgoing=signed.unwrap_or_else(||crate::net::chat::PlayerChatMessage::system(message)).with_unsigned_content(decorated_message);
                world.broadcast_chat_message(
                    &outgoing,
                    Player::is_text_filtering_enabled,
                    Some(player),
                    (RAW+1).into(),
                    &TextComponent::empty(),
                    None,
                );
            }
        }}
    }

    pub(super) fn validate_chat_text(text: &str) -> Result<(), ChatError> {
        if text.encode_utf16().nth(256).is_some() {
            return Err(ChatError::OversizedMessage);
        }
        if text.chars().any(|c| c == '§' || c < ' ' || c == '\x7F') {
            return Err(ChatError::IllegalCharacters);
        }
        Ok(())
    }

    pub async fn handle_chat_session_update(
        &self,
        player: &Arc<Player>,
        server: &Server,
        session: SPlayerSession,
    ) {
        // Keep the chat session default if we don't want reports
        if !server.basic_config.allow_chat_reports {
            return;
        }

        if let Err(err) = self.validate_chat_session(player, server, &session).await {
            log_at_level!(
                err.severity(),
                "{} (uuid {}) {}",
                player.gameprofile.name,
                player.gameprofile.id,
                err
            );
            if err.is_kick()
                && let Some(reason) = err.client_kick_reason()
            {
                self.kick(TextComponent::text(reason)).await;
            }
            return;
        }

        {
            let mut current = player
                .chat_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if current.session_id == session.session_id && current.public_key == session.public_key
            {
                return;
            }
            // The delivery index is scoped to the connection, independent of the player's signing key.
            let mut next = ChatSession::new(
                session.session_id,
                session.expires_at,
                session.public_key.clone(),
                session.key_signature.clone(),
            );
            next.messages_received = current.messages_received;
            *current = next
        };

        server.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::INITIALIZE_CHAT.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: player.gameprofile.id,
                actions: &[PlayerAction::InitializeChat(Some(InitChat {
                    session_id: session.session_id,
                    expires_at: session.expires_at,
                    public_key: session.public_key.clone(),
                    signature: session.key_signature.clone(),
                }))],
            }],
        ));
    }

    /// Runs vanilla checks for a valid player session
    pub async fn validate_chat_session(
        &self,
        player: &Player,
        server: &Server,
        session: &SPlayerSession,
    ) -> Result<(), ChatError> {
        // Verify session expiry
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        if session.session_id.is_nil()
            || session.expires_at <= now
            || session.expires_at
                < player
                    .chat_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .expires_at
        {
            return Err(ChatError::InvalidPublicKey);
        }

        let key_signature = RsaPkcs1v15Signature::try_from(session.key_signature.as_ref())
            .map_err(|_| ChatError::InvalidPublicKey)?;

        let mut signable = Vec::new();
        signable.extend_from_slice(player.gameprofile.id.as_bytes());
        signable.extend_from_slice(&session.expires_at.to_be_bytes());
        signable.extend_from_slice(&session.public_key);

        let profile_key = session.public_key.clone();
        let public_keys = server.mojang_public_keys.load_full();

        let (tx, rx) = tokio::sync::oneshot::channel();
        server.compute_pool.spawn(move || {
            use rsa::{pkcs8::DecodePublicKey, traits::PublicKeyParts};
            let is_valid = public_keys.iter().any(|key| {
                let verifying_key = VerifyingKey::<Sha1>::new(key.clone());
                verifying_key.verify(&signable, &key_signature).is_ok()
            }) && rsa::PublicKey::from_public_key_der(&profile_key)
                .is_ok_and(|key| key.size() == 256);
            let _ = tx.send(is_valid);
        });
        let is_valid = rx.await.unwrap_or(false);

        // Verify that the signable is valid for any one of Mojang's public keys
        if !is_valid {
            return Err(ChatError::InvalidPublicKey);
        }

        Ok(())
    }
}

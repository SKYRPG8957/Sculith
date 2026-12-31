//! One FIFO per Java connection keeps key updates, signed inputs and recipient
//! acknowledgements in wire order while RSA verification runs on the compute pool.
use super::{
    CHAT_MESSAGE_MAX_AGE, ChatError, JavaClient, Player, SculithError, Server,
    polynomial_rolling_hash,
};
use crate::net::{
    ClientPlatform,
    chat::{Delivery, FilterMask, PlayerChatMessage, SignedMessageBody, SignedMessageLink},
};
use rsa::{
    PublicKey as RsaPublicKey,
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::DecodePublicKey,
    signature::Verifier,
};
use sculith_protocol::java::{
    client::play::ArgumentType,
    server::play::{SChatAck, SChatCommandSigned, SChatMessage, SPlayerSession},
};
use sculith_util::text::TextComponent;
use sha2::Sha256;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const MAX_PENDING: usize = 128;

#[derive(Default)]
pub(in crate::net::java) struct Queue {
    active: bool,
    pending: VecDeque<Pending>,
}

impl Queue {
    fn submit(&mut self, request: Pending) -> Result<bool, ChatError> {
        if self.pending.len() >= MAX_PENDING {
            return Err(ChatError::TooManyPendingChats);
        }
        self.pending.push_back(request);
        Ok(!std::mem::replace(&mut self.active, true))
    }

    fn next(&mut self) -> Option<Pending> {
        let request = self.pending.pop_front();
        if request.is_none() {
            self.active = false;
        }
        request
    }
}

pub enum Pending {
    Session(SPlayerSession),
    Ack(SChatAck),
    Signed(SignedInput),
    Outbound(Box<Delivery>),
}

impl From<Delivery> for Pending {
    fn from(delivery: Delivery) -> Self {
        Self::Outbound(Box::new(delivery))
    }
}

pub struct SignedInput {
    text: String,
    timestamp: i64,
    salt: i64,
    kind: SignedKind,
    offset: i32,
    acknowledged: Box<[u8]>,
    checksum: u8,
}

enum SignedKind {
    Message(Option<Box<[u8]>>),
    Command(Vec<(String, Box<[u8]>)>),
}

impl Pending {
    pub(in crate::net::java) fn message(packet: &SChatMessage<'_>) -> Self {
        Self::Signed(SignedInput {
            text: packet.message.to_owned(),
            timestamp: packet.timestamp,
            salt: packet.salt,
            kind: SignedKind::Message(packet.signature.map(Into::into)),
            offset: packet.message_count.0,
            acknowledged: packet.acknowledged.into(),
            checksum: packet.checksum,
        })
    }

    pub(in crate::net::java) fn command(packet: &SChatCommandSigned<'_>) -> Self {
        Self::Signed(SignedInput {
            text: packet.command.to_owned(),
            timestamp: packet.timestamp,
            salt: packet.salt,
            kind: SignedKind::Command(
                packet
                    .argument_signatures
                    .iter()
                    .map(|arg| (arg.name.to_owned(), arg.signature.into()))
                    .collect(),
            ),
            offset: packet.message_count.0,
            acknowledged: packet.acknowledged.into(),
            checksum: packet.checksum,
        })
    }
}

impl JavaClient {
    pub(crate) fn queue_chat(&self, server: &Arc<Server>, player: &Arc<Player>, pending: Pending) {
        if self.is_closed() {
            return;
        }
        let start = self
            .secure_chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .submit(pending);
        match start {
            Err(_) => {
                self.try_kick(&TextComponent::text("Too many pending chat messages"));
                return;
            }
            Ok(false) => return,
            Ok(true) => {}
        }
        let server = server.clone();
        let player = player.clone();
        self.spawn_task(async move {
            let ClientPlatform::Java(client) = player.client.as_ref() else {
                return;
            };
            while !client.is_closed() {
                let next = client
                    .secure_chat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .next();
                let Some(next) = next else { break };
                match next {
                    Pending::Session(session) => {
                        client
                            .handle_chat_session_update(&player, &server, session)
                            .await;
                    }
                    Pending::Ack(ack) => client.handle_chat_ack(&player, &ack),
                    Pending::Outbound(delivery) => delivery.send(&player, client),
                    Pending::Signed(input) => {
                        if let Err(error) = input.dispatch(&server, &player, client).await {
                            tracing::warn!(
                                "Chat rejected for {}: {}",
                                player.gameprofile.id,
                                error
                            );
                            if let Some(reason) = error.client_kick_reason() {
                                client.kick(TextComponent::text(reason)).await;
                            }
                            break;
                        }
                    }
                }
            }
        });
    }
}

// The protocol signs the UTF-8 byte length, but signs time in whole seconds.
// The timestamp in the actual player chat packet remains in milliseconds.
fn signed_bytes(link: &SignedMessageLink, body: &SignedMessageBody) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(64 + body.content.len() + 256 * body.last_seen.len());
    bytes.extend_from_slice(&1i32.to_be_bytes());
    bytes.extend_from_slice(link.sender.as_bytes());
    bytes.extend_from_slice(link.session_id.as_bytes());
    bytes.extend_from_slice(&link.index.to_be_bytes());
    bytes.extend_from_slice(&body.salt.to_be_bytes());
    bytes.extend_from_slice(&body.time_stamp.div_euclid(1000).to_be_bytes());
    bytes.extend_from_slice(&(body.content.len() as i32).to_be_bytes());
    bytes.extend_from_slice(body.content.as_bytes());
    bytes.extend_from_slice(&(body.last_seen.len() as i32).to_be_bytes());
    for entry in &body.last_seen {
        bytes.extend_from_slice(entry);
    }
    bytes
}

const fn check_time(timestamp: i64, previous: i64, now: i64) -> Result<(), ChatError> {
    if timestamp < previous || timestamp.abs_diff(now) > CHAT_MESSAGE_MAX_AGE as u64 {
        return Err(ChatError::OutOfOrderChat);
    }
    Ok(())
}

fn verify(public_key: &[u8], messages: &[PlayerChatMessage]) -> Result<(), ChatError> {
    let key =
        RsaPublicKey::from_public_key_der(public_key).map_err(|_| ChatError::InvalidPublicKey)?;
    let verifier = VerifyingKey::<Sha256>::new(key);
    for message in messages {
        let signature = message
            .signature
            .as_deref()
            .filter(|s| s.len() == 256)
            .ok_or(ChatError::UnsignedChat)?;
        let signature = Signature::try_from(signature).map_err(|_| ChatError::UnsignedChat)?;
        verifier
            .verify(
                &signed_bytes(&message.link, &message.signed_body),
                &signature,
            )
            .map_err(|_| ChatError::ChatValidationFailed)?;
    }
    Ok(())
}

fn command_arguments<'a>(
    server: &Arc<Server>,
    player: &Arc<Player>,
    input: &'a str,
    provided: &'a [(String, Box<[u8]>)],
) -> Result<Vec<(&'a str, &'a [u8])>, ChatError> {
    use crate::command::node::attached::AttachedNode;
    let source = player.get_command_source(server);
    let dispatcher = server.command_dispatcher.load_full();
    let parsed = dispatcher.parse_input(input, &source);
    let mut context = Some(&parsed.context);
    let mut signatures = provided.iter();
    let mut values = Vec::new();
    while let Some(ctx) = context {
        for node in &ctx.nodes {
            let AttachedNode::Argument(arg) = &dispatcher.tree[node.node] else {
                continue;
            };
            if !matches!(
                arg.meta.argument_type.client_side_parser(),
                ArgumentType::Message
            ) {
                continue;
            }
            let (name, signature) = signatures.next().ok_or(ChatError::UnsignedChat)?;
            if name != &arg.meta.name {
                return Err(ChatError::ChatValidationFailed);
            }
            let text = input
                .get(node.range.start..node.range.end)
                .ok_or(ChatError::ChatValidationFailed)?;
            values.push((text, signature.as_ref()));
        }
        context = ctx.child.as_deref();
    }
    if signatures.next().is_some() {
        return Err(ChatError::ChatValidationFailed);
    }
    Ok(values)
}

impl SignedInput {
    fn messages(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        chain: &SignedMessageLink,
        mut history: Vec<Box<[u8]>>,
    ) -> Result<Vec<PlayerChatMessage>, ChatError> {
        let parts = match &self.kind {
            SignedKind::Message(signature) => vec![(
                self.text.as_str(),
                signature.as_deref().ok_or(ChatError::UnsignedChat)?,
            )],
            SignedKind::Command(args) => command_arguments(server, player, &self.text, args)?,
        };
        let count = parts.len();
        let mut messages = Vec::with_capacity(count);
        for (index, (content, signature)) in parts.into_iter().enumerate() {
            let sequence = chain
                .index
                .checked_add(index as i32)
                .ok_or(ChatError::ChatValidationFailed)?;
            let link = SignedMessageLink::new(sequence, chain.sender, chain.session_id);
            let body = SignedMessageBody::new(
                content.to_owned(),
                self.timestamp,
                self.salt,
                if index + 1 == count {
                    std::mem::take(&mut history)
                } else {
                    history.clone()
                },
            );
            messages.push(PlayerChatMessage::new(
                link,
                Some(signature.into()),
                body,
                None,
                FilterMask::PassThrough,
            ));
        }
        Ok(messages)
    }

    async fn verified(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
    ) -> Result<Vec<PlayerChatMessage>, ChatError> {
        JavaClient::validate_chat_text(&self.text)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let (chain, public_key) = {
            let session = player
                .chat_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if session.expires_at <= now || session.session_id == Uuid::nil() {
                return Err(ChatError::ExpiredPublicKey);
            }
            check_time(self.timestamp, session.last_signed_at, now)?;
            (
                SignedMessageLink::new(
                    session.messages_sent,
                    player.gameprofile.id,
                    session.session_id,
                ),
                session.public_key.clone(),
            )
        };
        let offset = usize::try_from(self.offset).map_err(|_| ChatError::ChatValidationFailed)?;
        let history = {
            let cache = player
                .signature_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.last_seen_validator.tracked_messages_count() > 4096 {
                return Err(ChatError::TooManyPendingChats);
            }
            cache
                .last_seen_validator
                .preview_update(offset, &self.acknowledged)
                .map_err(|_| ChatError::ChatValidationFailed)?
        };
        if self.checksum != 0 && polynomial_rolling_hash(&history) != self.checksum {
            return Err(ChatError::ChatValidationFailed);
        }
        let messages = self.messages(server, player, &chain, history)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        server.compute_pool.spawn(move || {
            let result = verify(&public_key, &messages).map(|()| messages);
            let _ = tx.send(result);
        });
        let messages = rx.await.map_err(|_| ChatError::ChatValidationFailed)??;
        // The chain advances on successful verification, including when a plugin
        // later cancels the message. Only delivered packets advance recipient state.
        let mut session = player
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if session.session_id != chain.session_id || session.messages_sent != chain.index {
            return Err(ChatError::ChatValidationFailed);
        }
        let next = chain
            .index
            .checked_add(messages.len() as i32)
            .ok_or(ChatError::ChatValidationFailed)?;
        player
            .signature_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_seen_validator
            .apply_update(offset, &self.acknowledged)
            .map_err(|_| ChatError::ChatValidationFailed)?;
        session.messages_sent = next;
        session.last_signed_at = self.timestamp;
        Ok(messages)
    }

    async fn dispatch(
        self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        client: &JavaClient,
    ) -> Result<(), ChatError> {
        let mut verified = self.verified(server, player).await?;
        if client.is_closed() {
            return Ok(());
        }
        match self.kind {
            SignedKind::Message(_) => {
                let message = verified.pop().ok_or(ChatError::UnsignedChat)?;
                client
                    .publish_chat(server, player, &self.text, Some(message))
                    .await;
            }
            SignedKind::Command(_) => {
                crate::server::player_commands::submit_inbound_player_command(
                    server, player, &self.text, None,
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChatError, FilterMask, Pending, PlayerChatMessage, Queue, SChatAck, SignedMessageBody,
        SignedMessageLink, Uuid, check_time, verify,
    };
    use crate::entity::player::MessageCache;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sculith_protocol::VarInt;

    #[test]
    fn java_signed_message_uses_utf8_seconds_and_acknowledged_history()
    -> Result<(), base64::DecodeError> {
        // JDK 25 DataOutputStream + SHA256withRSA fixture, encoded independently of this server.
        let key=STANDARD.decode("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAyMTlu7Ti+QDtFov5j0/8j+lLgu1CchfoXTqk6LZxVqfZrqvs6LA6seSnNvWoaj0j8iUpNqbEsY8Ek/F/QlGjP1XGndA4oDrFV8ikmzIe5L19t1KaUfYrJNnL6TQptld6mus8O1eFFN0Leuzhdykv4GZrs3aDXuZ8Y1VqKxP0ME9+qtA2CcKDI1ncBV/nRWDKIQ09v6j+lGViDiJH1akDXCc4bRQu3NlcRezFaEPcFKz8gynrPd+7gCEvyk9glD38PF/hLc/+TNiJ5MVgDYFgrMFH7uEVNKE4dA3Enh8cUio1Jmqu5FYrl0qoRgBlp1HJ44YazbQR3D9Q6WlueyFsAQIDAQAB")?;
        let signature=STANDARD.decode("pzud7G1Su6VXpFLUv/fz0+IxoppHKzf+EdFlzsco2XhdEO5U/qloj+I7nLRkyvyeqzwgx9doiwI85tN9VA02Ewaamb0o9VtL40OvHrKNqh3oX8kp0izRXxpoqNj+AeZGaGUmJvrHkh85qLAR6Z8R+yG+1U/6XxVZJY5P73s7tNfX7N21ZvpTA18liPiVJkRpZAEZavl3NBNd8glf+woKM+rYm4i+fiq9FGpoeA9hos6yIA69q166HeicZzvgrYPFWL/TWi5beg5P1Mxjgnml52y7TnprUjrSRfo07gduCg+sbWesY+ZEVM3Mih8CSf/xoSXGEERUefVvo9DVvuk3dw==")?;
        let link = SignedMessageLink::new(5, Uuid::from_u128(17), Uuid::from_u128(29));
        let history = vec![
            vec![3; 256].into_boxed_slice(),
            vec![7; 256].into_boxed_slice(),
        ];
        let body = SignedMessageBody::new("겨울 ❄".to_owned(), 1_800_000_000_999, 700, history);
        let mut message = PlayerChatMessage::new(
            link,
            Some(signature.into()),
            body,
            None,
            FilterMask::PassThrough,
        );
        assert!(verify(&key, std::slice::from_ref(&message)).is_ok());
        message.signed_body.content.push('!');
        assert!(matches!(
            verify(&key, &[message]),
            Err(ChatError::ChatValidationFailed)
        ));
        Ok(())
    }

    #[test]
    fn a_small_clock_lead_is_allowed_but_timestamps_never_go_backwards() {
        let now = 1_800_000_000_000;
        assert!(check_time(now + 2_000, now, now).is_ok());
        assert!(check_time(now, now, now).is_ok());
        assert!(check_time(now, now + 1, now).is_err());
        assert!(check_time(now + 120_001, now, now).is_err());
        assert!(check_time(now - 120_001, 0, now).is_err());
    }

    #[test]
    fn previous_signatures_use_the_receivers_cache_and_the_senders_order() {
        let mut cache = MessageCache::default();
        let first = vec![1; 256].into_boxed_slice();
        let second = vec![2; 256].into_boxed_slice();
        let third = vec![3; 256].into_boxed_slice();
        cache.record_signed(&first, &[]);
        let history = [first.clone(), second.clone()];
        let packed = cache.pack_previous(&history);
        assert_eq!(packed[0].id.0, 1);
        assert!(packed[0].signature.is_none());
        assert_eq!(packed[1].id.0, 0);
        assert_eq!(packed[1].signature.as_ref(), Some(&second));
        cache.record_signed(&third, &history);
        let indexed = cache.pack_previous(&[first.clone(), second, third.clone()]);
        assert_eq!(
            indexed.iter().map(|p| p.id.0).collect::<Vec<_>>(),
            [3, 2, 1]
        );
        let validator = &mut cache.last_seen_validator;
        let before = validator.tracked_messages_count();
        let ack = [0, 0, 12];
        let expected = vec![first, third];
        assert_eq!(validator.preview_update(2, &ack).as_ref(), Ok(&expected));
        assert_eq!(validator.tracked_messages_count(), before);
        assert!(validator.apply_update(2, &[1, 0, 0]).is_err());
        assert_eq!(validator.tracked_messages_count(), before);
        assert_eq!(validator.apply_update(2, &ack), Ok(expected));
        assert_eq!(validator.tracked_messages_count(), 20);
    }

    #[test]
    fn only_one_worker_drains_chat_in_arrival_order() {
        let mut queue = Queue::default();
        let ack = |offset| {
            Pending::Ack(SChatAck {
                offset: VarInt(offset),
            })
        };
        assert!(matches!(queue.submit(ack(1)), Ok(true)));
        assert!(matches!(queue.submit(ack(2)), Ok(false)));
        assert!(matches!(
            queue.next(),
            Some(Pending::Ack(SChatAck { offset: VarInt(1) }))
        ));
        assert!(matches!(
            queue.next(),
            Some(Pending::Ack(SChatAck { offset: VarInt(2) }))
        ));
        assert!(queue.next().is_none());
        assert!(matches!(queue.submit(ack(3)), Ok(true)));
    }
}

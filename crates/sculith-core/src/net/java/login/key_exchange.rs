//! Java 26.4 negotiates independent stream keys, then acknowledges encryption and
//! compression at separate packet boundaries. The handshake state is single use.
use super::{PacketHandlerResult, PendingConnection, Server, TextComponent};
use data_encoding::BASE32HEX_NOPAD;
use ring::{agreement, error::Unspecified, hkdf, hmac, rand::SystemRandom};
use sculith_protocol::java::{
    client::login::{CApplyEncryption, CKeyExchange},
    server::login::SKeyExchange,
};
use sculith_util::{
    random::{RandomImpl, legacy_rand::LegacyRand},
    version::JavaMinecraftVersion,
};
use std::sync::Arc;

const SERVER_ID: &str = "server";
const X25519_SPKI: [u8; 12] = [0x30, 42, 0x30, 5, 6, 3, 43, 101, 110, 3, 33, 0];

pub(in crate::net::java) enum Negotiation {
    Key(Exchange),
    Encryption(StreamKeys),
}

pub(in crate::net::java) struct Exchange {
    private: agreement::EphemeralPrivateKey,
    request: CKeyExchange,
}

pub(in crate::net::java) struct StreamKeys {
    inbound: [u8; 16],
    outbound: [u8; 16],
    inbound_iv: [u8; 16],
    outbound_iv: [u8; 16],
}

struct OutputSize(usize);

impl hkdf::KeyType for OutputSize {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand<const N: usize>(key: &hkdf::Prk, label: &str) -> Result<[u8; N], Unspecified> {
    let mut bytes = [0; N];
    key.expand(&[label.as_bytes()], OutputSize(N))?
        .fill(&mut bytes)?;
    Ok(bytes)
}

// The peer seeds java.util.Random with Arrays.hashCode(byte[]) of the verified transcript.
fn stream_ivs(signature: &[u8; 32]) -> ([u8; 16], [u8; 16]) {
    let seed = signature.iter().fold(1i32, |hash, &byte| {
        hash.wrapping_mul(31).wrapping_add(i32::from(byte as i8))
    });
    let mut random = LegacyRand::from_seed(seed as u64);
    let mut next = || {
        let mut iv = [0; 16];
        for part in iv.as_chunks_mut::<4>().0 {
            *part = random.next_i32().to_le_bytes();
        }
        iv
    };
    (next(), next())
}

impl Exchange {
    fn new(authenticate: bool) -> Result<Self, Unspecified> {
        let private =
            agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new())?;
        let mut public_key = [0; 44];
        public_key[..12].copy_from_slice(&X25519_SPKI);
        public_key[12..].copy_from_slice(private.compute_public_key()?.as_ref());
        let request = CKeyExchange {
            salt: rand::random(),
            server_id: SERVER_ID,
            public_key,
            authenticate,
        };
        Ok(Self { private, request })
    }

    fn complete(
        self,
        name: &str,
        negotiated: JavaMinecraftVersion,
        response: &SKeyExchange,
    ) -> Result<(String, StreamKeys), Unspecified> {
        let Self { private, request } = self;
        if !response.public_key.starts_with(&X25519_SPKI) {
            return Err(Unspecified);
        }
        let peer =
            agreement::UnparsedPublicKey::new(&agreement::X25519, &response.public_key[12..]);
        // Protocol 778 appends three fixed big-endian words to the per-connection salt.
        let salt = [
            request.salt.to_be_bytes(),
            3_195_254_534_265_565_831u64.to_be_bytes(),
            8_302_438_179_253_405_948u64.to_be_bytes(),
            6_794_457_759_077_931_664u64.to_be_bytes(),
        ]
        .concat();
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt);
        let key = agreement::agree_ephemeral(private, &peer, |secret| salt.extract(secret))?;
        let version = negotiated.protocol_version();
        // A is the server, B is the client. Only the two stream labels include the protocol.
        let peers = format!("a={SERVER_ID};b={name}");
        let verify = expand::<32>(&key, &format!("verify;{peers}"))?;
        let mut transcript = Vec::with_capacity(128);
        transcript.extend_from_slice(&version.to_be_bytes());
        transcript.push(b'+');
        transcript.extend_from_slice(&request.salt.to_be_bytes());
        transcript.extend_from_slice(&[b'+', if request.authenticate { 1 } else { 2 }, b'+']);
        for (peer_name, public_key) in
            [(SERVER_ID, request.public_key), (name, response.public_key)]
        {
            transcript.extend_from_slice(peer_name.as_bytes());
            transcript.push(b'+');
            transcript.extend_from_slice(&public_key);
            transcript.push(b'+');
        }
        transcript.pop();
        hmac::verify(
            &hmac::Key::new(hmac::HMAC_SHA256, &verify),
            &transcript,
            &response.signature,
        )?;

        let auth = expand::<32>(&key, &format!("authenticate;{peers}"))?;
        let mut digest = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, &auth));
        digest.update(&request.public_key);
        digest.update(b"+");
        digest.update(&response.public_key);
        let server_hash = BASE32HEX_NOPAD.encode(&digest.sign().as_ref()[..25]);
        let (outbound_iv, inbound_iv) = stream_ivs(&response.signature);
        let keys = StreamKeys {
            inbound: expand(&key, &format!("b_to_a;{peers};protocol={version}"))?,
            outbound: expand(&key, &format!("a_to_b;{peers};protocol={version}"))?,
            inbound_iv,
            outbound_iv,
        };
        Ok((server_hash, keys))
    }
}

impl PendingConnection {
    pub(super) async fn start_key_exchange(
        &mut self,
        authenticate: bool,
    ) -> Option<PacketHandlerResult> {
        let Ok(exchange) = Exchange::new(authenticate) else {
            self.kick(TextComponent::text("Could not initialize key exchange"))
                .await;
            return Some(PacketHandlerResult::Stop);
        };
        self.send_packet_now(&exchange.request).await;
        self.negotiation = Some(Negotiation::Key(exchange));
        None
    }

    pub(in crate::net::java) async fn handle_key_exchange(
        &mut self,
        server: &Arc<Server>,
        response: &SKeyExchange,
    ) -> Option<PacketHandlerResult> {
        let (Some(Negotiation::Key(exchange)), Some(profile)) =
            (self.negotiation.take(), &self.gameprofile)
        else {
            self.kick(TextComponent::text("Unexpected key response"))
                .await;
            return Some(PacketHandlerResult::Stop);
        };
        let Ok((server_hash, keys)) =
            exchange.complete(&profile.name, self.version.load(), response)
        else {
            self.kick(TextComponent::text("Could not verify key exchange"))
                .await;
            return Some(PacketHandlerResult::Stop);
        };
        self.verify_profile(server, &server_hash, Some(keys)).await
    }

    pub(super) async fn request_encryption(&mut self, keys: StreamKeys) {
        self.negotiation = Some(Negotiation::Encryption(keys));
        self.send_packet_now(&CApplyEncryption).await;
    }

    pub(in crate::net::java) async fn handle_options_applied(
        &mut self,
        server: &Arc<Server>,
    ) -> Option<PacketHandlerResult> {
        let (Some(Negotiation::Encryption(keys)), Some(profile)) =
            (self.negotiation.take(), self.gameprofile.clone())
        else {
            self.kick(TextComponent::text(
                "Unexpected login options acknowledgement",
            ))
            .await;
            return Some(PacketHandlerResult::Stop);
        };
        if self
            .network_reader
            .set_encryption_with_iv(&keys.inbound, &keys.inbound_iv)
            .is_err()
            || self
                .network_writer
                .set_encryption_with_iv(&keys.outbound, &keys.outbound_iv)
                .is_err()
        {
            self.close();
            return Some(PacketHandlerResult::Stop);
        }
        self.finish_login(server, &profile).await
    }
}

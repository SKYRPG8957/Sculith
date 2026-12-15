use std::{
    net::SocketAddr,
    sync::{Arc, Weak},
};

use sculith_auth::{jwt::Jwks, p384::ecdsa::SigningKey};
use tokio::sync::{OnceCell, mpsc};
use tokio_util::sync::CancellationToken;

use crate::server::Server;

use super::{advertisement::Advertisement, ice_router::IceRouter, session::IncomingSession};

#[derive(Clone)]
pub(super) struct NetherNetState {
    pub(super) server: Weak<Server>,
    pub(super) incoming: mpsc::Sender<IncomingSession>,
    pub(super) identity_key: Arc<SigningKey>,
    pub(super) require_client_identity: bool,
    pub(super) oidc_verifier: Option<Arc<OnceCell<(String, Jwks)>>>,
    pub(super) stun_servers: Arc<[String]>,
    pub(super) ice_local_addr: SocketAddr,
    pub(super) advertisement: Advertisement,
    pub(super) diagnostics: super::diagnostics::Diagnostics,
    pub(super) ice_router: Arc<IceRouter>,
    /// The server's own stop token, so `NetherNet` ends with an embedded server too.
    pub(super) stop_token: CancellationToken,
}

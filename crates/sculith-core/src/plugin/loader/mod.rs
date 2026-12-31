use crate::{
    plugin::{PluginMetadata, api::Plugin},
    server::Server,
};
use std::{any::Any, path::Path, pin::Pin, sync::Arc};
use thiserror::Error;

pub mod native;

pub type PluginLoadFuture<'a> = Pin<
    Box<
        dyn Future<
                Output = Result<
                    (Arc<dyn Plugin>, PluginMetadata, Box<dyn Any + Send + Sync>),
                    LoaderError,
                >,
            > + Send
            + 'a,
    >,
>;

pub type PluginUnloadFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), LoaderError>> + Send + 'a>>;

/// Optional envelope for loaders which already read the complete plugin.
/// Approval must refer to those bytes even if a hot reload replaces the file.
pub struct PluginFileData {
    pub data: Box<dyn Any + Send + Sync>,
    pub hash: String,
    pub signature: SignatureCheck,
}

/// A loader may defer verification until the file's metadata selects a policy.
pub enum SignatureCheck {
    Checked(bool),
    Deferred(Box<dyn FnOnce() -> bool + Send + Sync>),
}

impl SignatureCheck {
    pub(super) async fn accepts(self, allow_unsigned: bool) -> bool {
        if allow_unsigned {
            return true;
        }
        match self {
            Self::Checked(valid) => valid,
            Self::Deferred(check) => match tokio::task::spawn_blocking(check).await {
                Ok(valid) => valid,
                Err(error) => {
                    tracing::error!("Plugin signature task failed: {error}");
                    false
                }
            },
        }
    }
}

pub trait PluginLoader: Send + Sync {
    /// Load a plugin from the specified path
    fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a>;

    /// Check if this loader can handle the given file
    fn can_load(&self, path: &Path) -> bool;

    fn unload(&self, data: Box<dyn Any + Send + Sync>) -> PluginUnloadFuture<'_>;

    /// Checks if the plugin can be safely unloaded.
    fn can_unload(&self) -> bool;

    /// Whether the plugin file at `path` carries a valid signature. Loaders without signing accept every file.
    fn is_signed(&self, _path: &Path) -> bool {
        true
    }

    /// Called once per server tick for loaders that run work of their own, like scheduled plugin tasks.
    fn on_tick(&self, _server: &Arc<Server>) {}

    /// Returns the guest binding language or runtime for a loaded plugin, if known.
    fn binding_language(&self, _data: &(dyn Any + Send + Sync)) -> Option<String> {
        None
    }
}

/// Unified loader error type
#[derive(Error, Debug)]
pub enum LoaderError {
    #[error("Failed to load library: {0}")]
    LibraryLoad(String),

    #[error("Missing plugin metadata")]
    MetadataMissing,

    #[error("Missing plugin entrypoint")]
    EntrypointMissing,

    #[error("Plugin initialization failed: {0}")]
    InitializationFailed(String),

    #[error("Runtime error: {0}")]
    RuntimeError(String),

    #[error("Invalid loader data")]
    InvalidLoaderData,

    #[error(
        "Plugin was built for an incompatible API version. Please rebuild it against this Sculith build."
    )]
    ApiVersionMissing,

    #[error(
        "Plugin API version mismatch (plugin {plugin_version}, server {server_version}). Please rebuild it against this Sculith build."
    )]
    ApiVersionMismatch {
        plugin_version: u32,
        server_version: u32,
    },

    #[error(
        "Native plugin has no build ID. Build the server and plugin in the same Cargo command."
    )]
    NativeBuildMissing,

    #[error(
        "Native plugin build mismatch (plugin {plugin:016x}, server {server:016x}). Build the server and plugin together with cargo build --release --locked -p sculith -p <plugin>."
    )]
    NativeBuildMismatch { plugin: u64, server: u64 },

    #[error("Wasm plugin initialization error: {0}")]
    WasmInitializationError(Box<dyn std::error::Error + Send + Sync>),
}

#[cfg(test)]
mod tests {
    use super::SignatureCheck;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_signature_checks_only_run_when_required_and_off_the_worker() {
        let worker = std::thread::current().id();
        let calls = Arc::new(AtomicUsize::new(0));
        let deferred = || {
            let calls = Arc::clone(&calls);
            SignatureCheck::Deferred(Box::new(move || {
                calls.fetch_add(1, Ordering::Relaxed);
                std::thread::current().id() != worker
            }))
        };
        assert!(deferred().accepts(true).await);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(deferred().accepts(false).await);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!SignatureCheck::Checked(false).accepts(false).await);
        assert!(SignatureCheck::Checked(true).accepts(false).await);
    }
}

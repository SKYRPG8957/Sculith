use crate::{
    plugin::{PluginMetadata, api::Plugin},
    server::Server,
};
use sculith_config::PluginsConfig;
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

pub trait PluginLoader: Send + Sync {
    /// Load a plugin from the specified path
    fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a>;

    /// Prepares the candidate and, when required by policy, records evidence for
    /// that same candidate (not for a separate read of its source path).
    fn load_with_signature_evidence<'a>(
        &'a self,
        path: &'a Path,
        _need_signature: bool,
    ) -> PluginLoadFuture<'a> {
        self.load(path)
    }

    /// Check if this loader can handle the given file
    fn can_load(&self, path: &Path) -> bool;

    fn unload(&self, data: Box<dyn Any + Send + Sync>) -> PluginUnloadFuture<'_>;

    /// Checks if the plugin can be safely unloaded.
    fn can_unload(&self) -> bool;

    /// Whether the prepared candidate carries a valid signature. Loaders
    /// without signing support retain their previous no-signature policy.
    fn candidate_is_signed(&self, _data: &(dyn Any + Send + Sync)) -> bool {
        true
    }

    /// Called once per server tick for loaders that run work of their own, like scheduled plugin tasks.
    fn on_tick(&self, _server: &Arc<Server>) {}

    /// Returns the guest binding language or runtime for a loaded plugin, if known.
    fn binding_language(&self, _data: &(dyn Any + Send + Sync)) -> Option<String> {
        None
    }
}

/// Metadata (including the override key) is not known until the guest is prepared.
pub(super) fn needs_candidate_signature(config: &PluginsConfig) -> bool {
    !config.allow_unsigned
        || config
            .overrides
            .values()
            .any(|entry| entry.enabled && entry.allow_unsigned == Some(false))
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

    #[error("Wasm plugin initialization error: {0}")]
    WasmInitializationError(Box<dyn std::error::Error + Send + Sync>),
}

use crate::sculith;
use sculith_wasm_host_common::{logging::log_tracing, state::PluginHostState};

impl sculith::plugin::logging::Host for PluginHostState {
    fn log(
        &mut self,
        level: sculith::plugin::logging::Level,
        message: String,
    ) -> wasmtime::Result<()> {
        match level {
            sculith::plugin::logging::Level::Trace => tracing::trace!("[plugin] {message}"),
            sculith::plugin::logging::Level::Debug => tracing::debug!("[plugin] {message}"),
            sculith::plugin::logging::Level::Info => tracing::info!("[plugin] {message}"),
            sculith::plugin::logging::Level::Warn => tracing::warn!("[plugin] {message}"),
            sculith::plugin::logging::Level::Error => tracing::error!("[plugin] {message}"),
        }
        Ok(())
    }

    fn log_tracing(&mut self, event: Vec<u8>) -> wasmtime::Result<()> {
        log_tracing(&event);
        Ok(())
    }
}

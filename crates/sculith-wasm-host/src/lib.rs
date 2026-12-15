#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

use std::{any::Any, num::NonZeroU64, path::Path, sync::Arc};

use runtime::PluginRuntime;
use sculith_core::server::Server;
use sculith_wasm_host_common::{
    concurrent_store::{LegacySyncReentry, TokioSpawner},
    memory_budget::MemoryPolicy,
    plugin::WasmPlugin,
    scheduler::TaskScheduler,
};
use tracing::warn;

use sculith_core::plugin::{
    Context, Plugin, PluginFuture,
    loader::{LoaderError, PluginLoadFuture, PluginLoader, PluginUnloadFuture},
};

mod component_file;
mod runtime;
mod scheduler;

/// The plugin handed to the plugin manager for a loaded wasm plugin.
struct WasmPluginHandle(Arc<WasmPlugin>);

impl Plugin for WasmPluginHandle {
    fn on_load(&self, context: Arc<Context>) -> PluginFuture<'_, Result<(), String>> {
        Box::pin(async move {
            runtime::on_load(&self.0, context)
                .await
                .map_err(|err| err.to_string())
                .flatten()
        })
    }

    fn on_unload(&self, context: Arc<Context>) -> PluginFuture<'_, Result<(), String>> {
        Box::pin(async move {
            runtime::on_unload(&self.0, context)
                .await
                .map_err(|err| err.to_string())
                .flatten()
        })
    }

    fn on_ipc_message(
        &self,
        sender: &str,
        message: &[u8],
    ) -> PluginFuture<'_, Result<Vec<u8>, String>> {
        let sender_own = sender.to_owned();
        let message_own = message.to_owned();
        Box::pin(async move {
            runtime::handle_ipc_message(&self.0, &sender_own, &message_own)
                .await
                .map_err(|err| err.to_string())
                .flatten()
        })
    }
}

pub struct WasmPluginLoader {
    verify_signatures: bool,
    memory_policy: Option<MemoryPolicy>,
    legacy_callback_fuel: Option<NonZeroU64>,
    legacy_sync_reentry: LegacySyncReentry,
    task_scheduler: Arc<TaskScheduler>,
}

impl WasmPluginLoader {
    #[must_use]
    pub fn new(verify_signatures: bool) -> Self {
        if !verify_signatures {
            warn!(
                "Plugin signature verification is disabled. Only do this if you fully trust your plugins and their sources, because unsigned or tampered WASM plugins will be loaded without verification."
            );
        }
        Self {
            verify_signatures,
            memory_policy: None,
            legacy_callback_fuel: None,
            legacy_sync_reentry: LegacySyncReentry::new(),
            task_scheduler: Arc::new(TaskScheduler::new()),
        }
    }
    /// Supplies the configured limits before any guest code can run.
    #[must_use]
    pub fn with_memory_limits(
        mut self,
        global_mb: Option<u64>,
        overrides_mb: impl IntoIterator<Item = (String, u64)>,
    ) -> Self {
        self.memory_policy = Some(MemoryPolicy::new(global_mb, overrides_mb));
        self
    }
    /// Enables an instruction budget on the sequential v0.1 host.
    #[must_use]
    pub const fn with_legacy_callback_fuel(mut self, fuel: Option<NonZeroU64>) -> Self {
        self.legacy_callback_fuel = fuel;
        self
    }
}

struct WasmLoaderData {
    binding_language: Option<String>,
    signed: bool,
}

impl PluginLoader for WasmPluginLoader {
    fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a> {
        self.load_with_signature_evidence(path, false)
    }

    fn load_with_signature_evidence<'a>(
        &'a self,
        path: &'a Path,
        need_signature: bool,
    ) -> PluginLoadFuture<'a> {
        Box::pin(async {
            let path = path.to_owned();

            let spawner = Arc::new(TokioSpawner::new(tokio::runtime::Handle::current()));
            let runtime = PluginRuntime::new(
                &path,
                self.legacy_sync_reentry.clone(),
                Arc::clone(&self.task_scheduler),
                spawner,
                self.legacy_callback_fuel,
            )
            .map_err(|error| LoaderError::WasmInitializationError(Box::new(error)))?;
            let (plugin, metadata, signed) = runtime
                .init_plugin(
                    &path,
                    self.verify_signatures,
                    need_signature,
                    self.memory_policy.as_ref(),
                )
                .await
                .map_err(|error| LoaderError::WasmInitializationError(Box::new(error)))?;

            let loader_data = WasmLoaderData {
                binding_language: plugin.binding_language.clone(),
                signed,
            };

            Ok((
                Arc::new(WasmPluginHandle(plugin)) as Arc<dyn Plugin>,
                metadata,
                Box::new(loader_data) as Box<dyn Any + Send + Sync>,
            ))
        })
    }

    fn can_load(&self, path: &Path) -> bool {
        let ext = path.extension().unwrap_or_default();

        ext.eq_ignore_ascii_case("wasm")
    }

    fn unload(&self, _data: Box<dyn Any + Send + Sync>) -> PluginUnloadFuture<'_> {
        Box::pin(async { Ok(()) })
    }

    fn can_unload(&self) -> bool {
        true
    }

    fn candidate_is_signed(&self, data: &(dyn Any + Send + Sync)) -> bool {
        data.downcast_ref::<WasmLoaderData>()
            .is_some_and(|candidate| candidate.signed)
    }

    fn on_tick(&self, server: &Arc<Server>) {
        scheduler::tick(&self.task_scheduler, server);
    }

    fn binding_language(&self, data: &(dyn Any + Send + Sync)) -> Option<String> {
        data.downcast_ref::<WasmLoaderData>().map(|candidate| {
            candidate
                .binding_language
                .clone()
                .unwrap_or_else(|| "wasm".to_string())
        })
    }
}

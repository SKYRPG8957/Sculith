#![deny(clippy::unwrap_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

use std::{any::Any, path::Path, sync::Arc};

use runtime::PluginRuntime;
use sculith_core::server::Server;
use sculith_wasm_host_common::{
    concurrent_store::{LegacySyncReentry, TokioSpawner},
    plugin::{PluginInitError, WasmPlugin},
    scheduler::TaskScheduler,
    signature::is_wasm_signed,
};
use tracing::warn;

use sculith_core::plugin::{
    Context, Plugin, PluginFuture,
    loader::{LoaderError, PluginFileData, PluginLoadFuture, PluginLoader, PluginUnloadFuture},
};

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
            legacy_sync_reentry: LegacySyncReentry::new(),
            task_scheduler: Arc::new(TaskScheduler::new()),
        }
    }
}

impl PluginLoader for WasmPluginLoader {
    fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a> {
        Box::pin(async {
            let path = path.to_owned();
            let legacy_sync_reentry = self.legacy_sync_reentry.clone();
            let task_scheduler = Arc::clone(&self.task_scheduler);
            let verify_signatures = self.verify_signatures;
            let spawner = Arc::new(TokioSpawner::new(tokio::runtime::Handle::current()));

            // A cold load can take seconds. Leave the network workers free while
            // preparing the engine, checking the file and populating its cache.
            let prepared = tokio::task::spawn_blocking(move || {
                let runtime =
                    PluginRuntime::new(&path, legacy_sync_reentry, task_scheduler, spawner)?;
                let (component, hash, signature) =
                    runtime.prepare_plugin(&path, verify_signatures)?;
                Ok::<_, PluginInitError>((runtime, component, hash, signature))
            })
            .await
            .map_err(|error| {
                LoaderError::InitializationFailed(format!("Wasm preparation task failed: {error}"))
            })?;
            let (runtime, component, hash, signature) =
                prepared.map_err(|error| LoaderError::WasmInitializationError(Box::new(error)))?;
            let (plugin, metadata) = runtime
                .init_plugin(component)
                .await
                .map_err(|error| LoaderError::WasmInitializationError(Box::new(error)))?;

            let language = plugin
                .binding_language
                .clone()
                .unwrap_or_else(|| "wasm".to_string());

            Ok((
                Arc::new(WasmPluginHandle(plugin)) as Arc<dyn Plugin>,
                metadata,
                Box::new(PluginFileData {
                    data: Box::new(language),
                    hash,
                    signature,
                }) as Box<dyn Any + Send + Sync>,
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

    fn is_signed(&self, path: &Path) -> bool {
        runtime::read_plugin(path).is_ok_and(|bytes| is_wasm_signed(&bytes))
    }

    fn on_tick(&self, server: &Arc<Server>) {
        scheduler::tick(&self.task_scheduler, server);
    }

    fn binding_language(&self, data: &(dyn Any + Send + Sync)) -> Option<String> {
        let payload = data
            .downcast_ref::<PluginFileData>()
            .map_or(data, |file| file.data.as_ref());
        payload.downcast_ref::<String>().cloned()
    }
}

#[cfg(test)]
mod load_tests {
    use super::{LoaderError, PluginLoader, WasmPluginLoader};
    use sculith_wasm_host_common::plugin::PluginInitError;
    use tokio::sync::oneshot;

    #[test]
    fn binding_language_survives_the_plugin_manager_unpacking_the_file() {
        use sculith_core::plugin::loader::{PluginFileData, SignatureCheck};
        let loader = WasmPluginLoader::new(true);
        let file = PluginFileData {
            data: Box::new("rust".to_owned()),
            hash: String::new(),
            signature: SignatureCheck::Checked(false),
        };
        for data in [
            &file as &(dyn std::any::Any + Send + Sync),
            file.data.as_ref(),
        ] {
            assert_eq!(loader.binding_language(data).as_deref(), Some("rust"));
        }
    }

    #[test]
    fn opening_a_plugin_yields_before_preparation() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("missing.wasm");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()?;

        runtime.block_on(async {
            // Keep the only blocking worker busy so even a fast local file lookup
            // cannot finish while the network worker polls the loader once.
            let (started, running) = oneshot::channel();
            let (release, go) = oneshot::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = go.blocking_recv();
            });
            running.await?;
            let loader = WasmPluginLoader::new(true);
            let mut pending = loader.load(&path);
            let first = tokio::select! {
                biased;
                result = &mut pending => Some(result),
                () = std::future::ready(()) => None,
            };
            let _ = release.send(());
            worker.await?;
            assert!(
                first.is_none(),
                "plugin preparation ran on the runtime worker"
            );
            assert!(matches!(
                pending.await,
                Err(LoaderError::WasmInitializationError(err))
                    if matches!(err.downcast_ref::<PluginInitError>(),
                        Some(PluginInitError::FileReadFailed(e))
                            if e.kind() == std::io::ErrorKind::NotFound)
            ));
            Ok(())
        })
    }
}

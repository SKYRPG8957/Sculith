use std::{num::NonZeroU64, sync::Arc};

use sculith_plugin_runtime::{RuntimeSpawner, SpawnError, SpawnFuture, StoreExecutor};
use wasmtime::Store;

use super::state::PluginHostState;

pub use sculith_plugin_runtime::{LegacySyncReentry, StoreMode};

pub type LegacyStore = StoreExecutor<PluginHostState, LegacySyncReentry>;

pub struct TokioSpawner {
    runtime: tokio::runtime::Handle,
}

impl TokioSpawner {
    #[must_use]
    pub const fn new(runtime: tokio::runtime::Handle) -> Self {
        Self { runtime }
    }
}

impl RuntimeSpawner for TokioSpawner {
    fn spawn(&self, task: SpawnFuture) -> Result<(), SpawnError> {
        drop(self.runtime.spawn(task));
        Ok(())
    }

    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) -> Result<(), SpawnError> {
        drop(self.runtime.spawn_blocking(task));
        Ok(())
    }
}

pub async fn start_legacy_store(
    store: Store<PluginHostState>,
    policy: LegacySyncReentry,
    spawner: Arc<dyn RuntimeSpawner>,
    mode: StoreMode,
    fuel: Option<NonZeroU64>,
) -> wasmtime::Result<LegacyStore> {
    if let (StoreMode::Sequential, Some(fuel)) = (mode, fuel) {
        StoreExecutor::start_with_callback_fuel(store, policy, spawner, fuel).await
    } else {
        StoreExecutor::start(store, policy, spawner, mode).await
    }
}

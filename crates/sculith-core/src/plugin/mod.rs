use futures::{FutureExt, future::join_all};
use loader::{
    LoaderError, PluginFileData, PluginLoader, SignatureCheck, native::NativePluginLoader,
};
use notify::{EventKind, RecursiveMode, Watcher, event::ModifyKind};
use sculith_util::arc_cell::ArcCell;
use std::{
    any::Any,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock, RwLock as SyncRwLock, RwLockReadGuard,
        atomic::{AtomicBool, AtomicUsize},
    },
    thread::ThreadId,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::{Notify, RwLock, Semaphore, SemaphorePermit},
    task::JoinHandle,
};
use tracing::{debug, error, info, warn};

pub mod api;
pub mod cache;
mod hot_reload;
pub mod loader;
mod packets;
/// Constants for plugin permissions.
///
/// Plugins can request these permissions in their metadata to access specific
/// host features.
pub mod permissions;
mod recovery;

use crate::{
    LOGGER_IMPL,
    net::{bedrock::BedrockVersions, java::JavaVersions},
    server::Server,
};
pub use api::*;
pub use packets::{PacketEvent, PacketFilter, PacketNames, PacketType};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Bump for incompatible public API or shared layout changes.
///
/// Version 82 adds pending forced actor watches to the world's active chunk tracker.
/// Version 83 adds region write scheduling to `CheckpointFence` and weights to biome spawners.
/// Version 85 tracks pending explorer maps and item decoration data.
/// Version 86 tracks vibration sources and passes the old state to block entity removal.
/// Version 87 keeps the terrain generation step in `ChunkSections`.
/// Version 88 scopes recipe registrations to plugin instances and tracks crafting revisions.
/// Version 89 keeps one pending storage click on the player during a checkpoint.
/// Version 90 checks the native build before sharing Rust values with a library.
/// Version 91 preserves insertion order in the world's per-chunk block entity index.
/// Version 92 tracks hopper scheduling in the world and signed chat state per Java connection.
/// Version 93 adds a brewing snapshot to the server recipe registry.
/// Version 94 tracks flight time per player and exposes the server flight setting.
/// Version 95 changes how the world plans parallel entity ticks and adds `Mob::reaction_reach`.
/// Version 96 queues packets for `PacketSentEvent` per connection and adds packet filters and plugin restarts.
pub const PLUGIN_API_VERSION: u32 = 96;

pub(crate) const PLUGIN_DIR: &str = "./plugins";

/// A trait for handling events dynamically.
///
/// This trait allows for handling events of any type that implements the `Event` trait.
pub trait DynEventHandler: Send + Sync {
    /// Asynchronously handles a dynamic event.
    ///
    /// # Arguments
    /// - `event`: A reference to the event to handle.
    fn handle_dyn<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        event: &'a (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()>;

    /// Asynchronously handles a blocking dynamic event.
    ///
    /// # Arguments
    /// - `event`: A mutable reference to the event to handle.
    fn handle_blocking_dyn<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()>;

    /// Checks if the event handler is blocking.
    ///
    /// # Returns
    /// A boolean indicating whether the handler is blocking.
    fn is_blocking(&self) -> bool;

    /// Retrieves the priority of the event handler.
    ///
    /// # Returns
    /// The priority of the event handler.
    fn get_priority(&self) -> &EventPriority;

    /// Returns the plugin that registered this handler, when applicable.
    fn source(&self) -> Option<&str> {
        None
    }

    /// The packet types this handler needs, or `None` for everything.
    fn packets(&self) -> Option<&PacketFilter> {
        None
    }

    /// Whether the plugin of this handler called the code that runs now and
    /// takes no other call until that returns.
    fn is_caller(&self) -> bool {
        false
    }

    /// Whether all handlers that return `true` here take one call at a time between them.
    fn is_serialized(&self) -> bool {
        false
    }
}

/// A trait for handling specific events.
///
/// This trait allows for handling events of a specific type that implements the `Event` trait.
pub trait EventHandler<E: Payload>: Send + Sync {
    /// Asynchronously handles an event of type `E`.
    ///
    /// # Arguments
    /// - `event`: A reference to the event to handle.
    fn handle<'a>(&'a self, _server: &'a Arc<Server>, _event: &'a E) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Asynchronously handles a blocking event of type `E`.
    ///
    /// # Arguments
    /// - `event`: A mutable reference to the event to handle.
    fn handle_blocking<'a>(
        &'a self,
        _server: &'a Arc<Server>,
        _event: &'a mut E,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Whether the plugin of this handler called the code that runs now and
    /// takes no other call until that returns.
    fn is_caller(&self) -> bool {
        false
    }

    /// Whether all handlers that return `true` here take one call at a time between them.
    fn is_serialized(&self) -> bool {
        false
    }
}

/// A struct representing a typed event handler.
///
/// This struct holds a reference to an event handler, its priority, and whether it is blocking.
pub struct TypedEventHandler<E, H>
where
    E: Payload + Send + Sync + 'static,
    H: EventHandler<E> + Send + Sync,
{
    pub handler: Arc<H>,
    pub priority: EventPriority,
    pub blocking: bool,
    pub source: Option<String>,
    pub _phantom: std::marker::PhantomData<E>,
}

impl<E, H> DynEventHandler for TypedEventHandler<E, H>
where
    E: Payload + Send + Sync + 'static,
    H: EventHandler<E> + Send + Sync,
{
    /// Asynchronously handles a blocking dynamic event.
    fn handle_blocking_dyn<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a mut (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(typed_event) = <dyn Payload>::downcast_mut(event) {
                // The handler.handle_blocking call now returns a Future, which we await.
                self.handler.handle_blocking(server, typed_event).await;
            }
        })
    }

    /// Asynchronously handles a dynamic event.
    fn handle_dyn<'a>(
        &'a self,
        server: &'a Arc<Server>,
        event: &'a (dyn Payload + Send + Sync),
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(typed_event) = <dyn Payload>::downcast_ref(event) {
                // The handler.handle call now returns a Future, which we await.
                self.handler.handle(server, typed_event).await;
            }
        })
    }

    /// Checks if the handler is blocking.
    fn is_blocking(&self) -> bool {
        self.blocking
    }

    /// Retrieves the priority of the handler.
    fn get_priority(&self) -> &EventPriority {
        &self.priority
    }

    fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    fn is_caller(&self) -> bool {
        EventHandler::<E>::is_caller(&*self.handler)
    }

    fn is_serialized(&self) -> bool {
        EventHandler::<E>::is_serialized(&*self.handler)
    }
}

/// A type alias for a map of event handlers, where the key is a static string
/// and the value is a vector of dynamic event handlers.
pub type HandlerMap = HashMap<&'static str, Vec<Arc<dyn DynEventHandler>>>;

/// Plugin loading state
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    Loading,
    Loaded,
    Failed(String),
}

struct RegisteredLoader {
    owner: Option<String>,
    loader: Arc<dyn PluginLoader>,
}

struct PluginService {
    owner: String,
    value: Arc<dyn Payload>,
}

/// Core plugin management system
#[repr(C)]
pub struct PluginManager {
    plugins: SyncRwLock<Vec<LoadedPlugin>>,
    loaders: RwLock<Vec<RegisteredLoader>>,
    pub handlers: Arc<ArcCell<HandlerMap>>,
    pub java_versions: Arc<JavaVersions>,
    pub bedrock_versions: Arc<BedrockVersions>,
    unloaded_files: RwLock<HashSet<PathBuf>>,
    services: Arc<RwLock<HashMap<String, PluginService>>>,
    // Plugin state tracking
    plugin_states: RwLock<HashMap<String, PluginState>>,
    // Notification for plugin state changes
    state_notify: Arc<Notify>,
    // Background task for hot reloading
    hot_reload_task: RwLock<Option<JoinHandle<()>>>,
    hot_reload_enabled: AtomicBool,
    pub(crate) command_choices: crate::command::client_suggestions::PluginChoices,
    choice_scan: tokio::sync::Mutex<()>,
    native_code_loaded: SyncRwLock<bool>,
    restarts: recovery::Restarts,
    /// Sent packets on all connections whose `PacketSentEvent` has yet to run.
    pub(crate) waiting_packets: AtomicUsize,
    /// Set when a world withheld packets, because too many were waiting already.
    pub(crate) packets_are_late: AtomicBool,
    packet_turns: Semaphore,
    // Thread ID of the thread that created the plugin manager.
    // Permission prompts use rustyline, which is only safe on this thread.
    main_thread_id: ThreadId,
}

/// Represents a successfully loaded plugin
///
/// OS specific issues
/// - Windows: Plugin cannot be unloaded, it can be only active or not
struct LoadedPlugin {
    metadata: PluginMetadata,
    instance: Option<Arc<dyn Plugin>>,
    loader: Arc<dyn PluginLoader>,
    loader_data: Option<Box<dyn Any + Send + Sync>>,
    is_active: bool,
    context: Arc<Context>,
    path: PathBuf,
    // A cancelled command can leave the server draining this instance.
    // Detach the error slot on retirement, even if the library stays resident.
    stop_failure: Option<Arc<OnceLock<String>>>,
}

/// Candidate opened by its loader that hasn't run its host-context `on_load` hook yet.
///
/// Fields drop in this order: a native library in `loader_data` holds the code
/// that drops `instance`.
struct PreparedPlugin {
    instance: Arc<dyn Plugin>,
    metadata: PluginMetadata,
    loader_data: Box<dyn Any + Send + Sync>,
    loader: Arc<dyn PluginLoader>,
    file_hash: Option<String>,
}

/// Runs a plugin's `on_load` hook and returns its metadata once the plugin is active.
type PluginInitialization = JoinHandle<Result<PluginMetadata, ManagerError>>;

/// Error types for plugin management
#[derive(Error, Debug)]
pub enum ManagerError {
    #[error("Plugin not found: {0}")]
    PluginNotFound(String),
    #[error("There is no plugin file with this name in the plugins folder")]
    FileNotFound,
    #[error("Several plugin files have this name, add the extension: {0}")]
    AmbiguousFile(String),
    #[error("Plugin {0} is already loaded")]
    AlreadyLoaded(String),
    #[error("Plugin {0} is still being loaded or unloaded")]
    Busy(String),
    #[error("Loader error: {0}")]
    LoaderError(#[from] LoaderError),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Dependency error: {0}")]
    DependencyError(String),
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl PluginManager {
    /// Create a new plugin manager with the native loader and the given extra loaders
    #[must_use]
    pub fn new(extra_loaders: Vec<Arc<dyn PluginLoader>>) -> Self {
        let mut loaders: Vec<Arc<dyn PluginLoader>> = vec![Arc::new(NativePluginLoader)];
        loaders.extend(extra_loaders);
        Self {
            plugins: SyncRwLock::new(Vec::new()),
            loaders: RwLock::new(
                loaders
                    .into_iter()
                    .map(|loader| RegisteredLoader {
                        owner: None,
                        loader,
                    })
                    .collect(),
            ),
            handlers: Arc::new(ArcCell::from_pointee(HashMap::new())),
            java_versions: Arc::new(JavaVersions::new()),
            bedrock_versions: Arc::new(BedrockVersions::new()),
            unloaded_files: RwLock::new(HashSet::new()),
            services: Arc::new(RwLock::new(HashMap::new())),
            plugin_states: RwLock::new(HashMap::new()),
            state_notify: Arc::new(Notify::new()),
            hot_reload_task: RwLock::new(None),
            hot_reload_enabled: AtomicBool::new(false),
            command_choices: crate::command::client_suggestions::PluginChoices::default(),
            choice_scan: tokio::sync::Mutex::new(()),
            native_code_loaded: SyncRwLock::new(false),
            restarts: recovery::Restarts::default(),
            waiting_packets: AtomicUsize::new(0),
            packets_are_late: AtomicBool::new(false),
            packet_turns: Semaphore::new(1),
            main_thread_id: std::thread::current().id(),
        }
    }

    pub(crate) fn try_without_native_code(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let loaded = self.native_code_loaded.try_read().ok()?;
        (!*loaded).then_some(loaded)
    }

    fn before_plugin_load(&self, path: &Path) {
        if NativePluginLoader.can_load(path) {
            // Library startup can retain native references before metadata validation.
            *self
                .native_code_loaded
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        }
    }

    // If an in-process hook unwinds, the normal error path still needs
    // to clear its reservation and notify any dependent waiters.
    async fn run_hook(hook: impl Future<Output = Result<(), String>>) -> Result<(), String> {
        std::panic::AssertUnwindSafe(hook)
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err("Plugin hook panicked".to_owned()))
    }

    fn ensure_running(server: &Server) -> Result<(), ManagerError> {
        if server.stop_token.is_cancelled() {
            return Err(LoaderError::RuntimeError("Server is stopping".to_owned()).into());
        }
        Ok(())
    }

    /// Unload active plugins. A plugin hook may call this while its own
    /// instance is stopping, so only the host waits on in-flight hooks.
    pub async fn unload_all_plugins(&self) -> Result<(), ManagerError> {
        self.unload_all_instances(false).await
    }

    pub(crate) async fn shutdown_plugins(&self) -> Result<(), ManagerError> {
        self.stop_watcher().await;
        self.unload_all_instances(true).await
    }

    async fn unload_all_instances(&self, drain: bool) -> Result<(), ManagerError> {
        let contexts: Vec<_> = {
            // Include any load that passed its stop check but has not yet
            // published its context. Release both locks before running hooks.
            let _reservations = self.plugin_states.read().await;
            let plugins = self
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            plugins
                .iter()
                .filter(|p| drain || p.is_active)
                .filter_map(|p| {
                    Some((Arc::clone(&p.context), Arc::clone(p.stop_failure.as_ref()?)))
                })
                .collect()
        };

        // A provider is active before any consumer is inserted.
        let mut failure = None;
        for (context, stopped) in contexts.iter().rev() {
            let name = &context.get_metadata().name;
            loop {
                // The watcher can be cancelled while its server task is still
                // unloading a consumer. Its provider has to outlive that task.
                let changed = self.state_notify.notified();
                match self.unload_instance(name, false).await {
                    Ok(()) => {}
                    Err(ManagerError::PluginNotFound(_)) => {
                        if drain
                            && matches!(
                                self.get_plugin_state(name).await,
                                Some(PluginState::Loading | PluginState::Loaded)
                            )
                        {
                            changed.await;
                            continue;
                        }
                    }
                    Err(e) => {
                        error!("Failed to unload plugin {name}: {e}");
                        failure.get_or_insert(e);
                    }
                }
                break;
            }
            if drain && let Some(message) = stopped.get() {
                failure.get_or_insert_with(|| LoaderError::RuntimeError(message.clone()).into());
            }
        }
        if let Some((context, _)) = contexts.first() {
            context
                .plugin_manager
                .refresh_plugin_choices(&context.server)
                .await;
        }
        failure.map_or(Ok(()), Err)
    }

    /// Add a new plugin loader implementation
    pub async fn add_loader(self: &Arc<Self>, server: &Arc<Server>, loader: Arc<dyn PluginLoader>) {
        self.add_loader_for(server, None, loader).await;
    }

    async fn add_loader_for(
        self: &Arc<Self>,
        server: &Arc<Server>,
        source: Option<&Context>,
        loader: Arc<dyn PluginLoader>,
    ) -> bool {
        {
            let mut loaders = self.loaders.write().await;
            if source.is_some_and(Context::is_closing) {
                return false;
            }
            loaders.push(RegisteredLoader {
                owner: source.map(|context| context.get_metadata().name.clone()),
                loader,
            });
        };
        self.retry_unloaded_files(server).await;
        true
    }

    /// Start watching the plugins directory for changes
    pub async fn start_watcher(self: &Arc<Self>, server: &Arc<Server>) -> Result<(), ManagerError> {
        let mut task_slot = self.hot_reload_task.write().await;
        self.ensure_watcher(server, &mut task_slot).await?;
        self.set_hot_reload_enabled(true);
        Ok(())
    }

    /// Catalog updates are independent of opt-in Wasm hot reloading.
    pub(crate) async fn watch_catalog(
        self: &Arc<Self>,
        server: &Arc<Server>,
    ) -> Result<(), ManagerError> {
        let mut task_slot = self.hot_reload_task.write().await;
        self.ensure_watcher(server, &mut task_slot).await
    }

    async fn ensure_watcher(
        self: &Arc<Self>,
        server: &Arc<Server>,
        task_slot: &mut Option<JoinHandle<()>>,
    ) -> Result<(), ManagerError> {
        Self::ensure_running(server)?;
        if task_slot.is_some() {
            return Ok(());
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        let mut watcher = notify::recommended_watcher(move |res| {
            if let Ok(event) = res {
                let _ = tx.blocking_send(event);
            }
        })
        .map_err(|e| ManagerError::IoError(std::io::Error::other(e)))?;

        let plugin_dir = Path::new(PLUGIN_DIR);
        tokio::fs::create_dir_all(plugin_dir).await?;

        watcher
            .watch(plugin_dir, RecursiveMode::NonRecursive)
            .map_err(|e| ManagerError::IoError(std::io::Error::other(e)))?;

        Self::ensure_running(server)?;
        let manager = self.clone();
        let server_clone = Arc::clone(server);
        let task = server.spawn_task(async move {
            // Keep watcher alive by moving it into the task
            let _watcher = watcher;

            while let Some(event) = rx.recv().await {
                if matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(ModifyKind::Name(_))
                ) {
                    manager.refresh_plugin_choices(&server_clone).await;
                }
                if !manager
                    .hot_reload_enabled
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    continue;
                }

                match event.kind {
                    EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Name(_))
                    | EventKind::Create(_) => {
                        for path in event.paths {
                            if path
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"))
                            {
                                debug!("Detected change in plugin: {:?}", path);
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                if !path.is_file() || !manager.is_hot_reload_enabled() {
                                    continue;
                                }
                                if let Err(e) = manager.reload_wasm(&server_clone, &path).await {
                                    error!("Failed to hot-reload plugin {:?}: {}", path, e);
                                }
                                manager.refresh_plugin_choices(&server_clone).await;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        *task_slot = Some(task);
        Ok(())
    }

    /// Stop watching the plugins directory for changes
    pub async fn stop_watcher(&self) {
        let handle = {
            let mut task_slot = self.hot_reload_task.write().await;
            self.set_hot_reload_enabled(false);
            task_slot.take()
        };
        if let Some(handle) = handle {
            handle.abort();
            // Do not take a shutdown snapshot until the watcher has stopped
            // submitting new load or unload work.
            let _ = handle.await;
        }
    }

    pub fn set_hot_reload_enabled(&self, enabled: bool) {
        self.hot_reload_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_hot_reload_enabled(&self) -> bool {
        self.hot_reload_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Retry loading files that couldn't be loaded previously
    async fn retry_unloaded_files(self: &Arc<Self>, server: &Arc<Server>) {
        let files_to_retry: Vec<PathBuf> =
            { self.unloaded_files.read().await.iter().cloned().collect() };
        let mut retry_tasks = Vec::new();

        for path in files_to_retry {
            if matches!(tokio::fs::try_exists(&path).await, Ok(false)) {
                self.unloaded_files.write().await.remove(&path);
                continue;
            }
            if let Ok(task) = self.start_loading_plugin(server, &path).await {
                retry_tasks.push(task);
            }
        }

        // Wait for all retry tasks to complete
        join_all(retry_tasks).await;
        self.refresh_plugin_choices(server).await;
    }

    /// Lets every loader run its per-tick work.
    pub fn tick_loaders(&self, server: &Arc<Server>) {
        if let Ok(loaders) = self.loaders.try_read() {
            for entry in loaders.iter() {
                entry.loader.on_tick(server);
            }
        }
    }

    /// Get a clone of the loaders for context use
    #[must_use]
    pub async fn get_loaders(&self) -> Vec<Arc<dyn PluginLoader>> {
        self.loaders
            .read()
            .await
            .iter()
            .map(|entry| Arc::clone(&entry.loader))
            .collect()
    }

    /// Keep independent components available even if a required file was
    /// rejected by its loader. Missing dependencies never reach zero.
    fn startup_order(plugins: &[(String, Vec<String>)]) -> (Vec<String>, Vec<String>) {
        let index: HashMap<_, _> = plugins
            .iter()
            .enumerate()
            .map(|(i, (name, _))| (name.as_str(), i))
            .collect();
        let mut consumers = vec![Vec::new(); plugins.len()];
        let mut pending = Vec::with_capacity(plugins.len());
        let mut ready = std::collections::VecDeque::new();
        for (i, (_, dependencies)) in plugins.iter().enumerate() {
            pending.push(dependencies.len());
            if dependencies.is_empty() {
                ready.push_back(i);
            }
            for dependency in dependencies {
                if let Some(&provider) = index.get(dependency.as_str()) {
                    consumers[provider].push(i);
                }
            }
        }
        let mut order = Vec::with_capacity(plugins.len());
        while let Some(provider) = ready.pop_front() {
            order.push(plugins[provider].0.clone());
            for &consumer in &consumers[provider] {
                pending[consumer] -= 1;
                if pending[consumer] == 0 {
                    ready.push_back(consumer);
                }
            }
        }
        let blocked = plugins.iter().filter_map(|(name, dependencies)| {
            dependencies.iter().find_map(|dep| match index.get(dep.as_str()) {
                None => Some(format!("Plugin {name} depends on missing plugin: {dep}")),
                Some(&i) if pending[i] != 0 => Some(format!(
                    "Plugin {name} depends on unavailable plugin: {dep} (missing or circular dependency)"
                )),
                _ => None,
            })
        }).collect();
        (order, blocked)
    }

    fn check_dependencies(&self, metadata: &PluginMetadata) -> Result<(), ManagerError> {
        for dep in &metadata.dependencies {
            if dep == &metadata.name || !self.is_plugin_active(dep) {
                return Err(ManagerError::DependencyError(format!(
                    "Plugin {} requires active plugin {dep}",
                    metadata.name
                )));
            }
        }
        Ok(())
    }

    /// Ask the server owner if they allow the permissions requested by a plugin
    ///
    /// This must only be called from the main thread, because the underlying
    /// `rustyline` console handle is neither `Send` nor `Sync`. Calling it from a
    /// different thread (e.g. the hot-reload watcher task) will panic.
    ///
    /// Returns `(allowed, wait_time, cacheable)`. Non-main-thread denials are not
    /// cacheable so the user gets prompted again on the next cold load.
    #[expect(clippy::print_stdout)]
    fn ask_permission_confirmation(
        &self,
        metadata: &PluginMetadata,
    ) -> (bool, std::time::Duration, bool) {
        use colored::Colorize;

        if metadata.permissions.is_empty() {
            return (true, std::time::Duration::ZERO, true);
        }

        if std::thread::current().id() != self.main_thread_id {
            warn!(
                "Plugin \"{}\" ({}) requests permissions from a non-main thread. \
                 Permission prompts are only supported on the main thread. \
                 Denying permissions. To load this plugin interactively, restart the server.",
                metadata.name, metadata.version
            );
            return (false, Duration::ZERO, false);
        }

        let start_time = std::time::Instant::now();

        println!(
            "\n{} \"{}\" ({}) requests the following permissions:",
            "Plugin".bold(),
            metadata.name.cyan(),
            metadata.version.green()
        );
        for permission in &metadata.permissions {
            println!(
                "  - {}: {}",
                permission.yellow().bold(),
                permissions::get_permission_description(permission)
                    .unwrap_or("<unknown permission>")
                    .italic()
            );
        }

        let prompt = format!(
            "\n{} [y/N]: ",
            "Do you want to allow these permissions and load the plugin?".bold()
        );

        let mut rl_taken = if let Some(logger_option) = crate::LOGGER_IMPL.get()
            && let Some((wrapper, _, _)) = logger_option
            && let Some(rl) = wrapper.take_readline()
        {
            Some((wrapper, rl))
        } else {
            None
        };

        let result = if let Some((_, ref mut rl)) = rl_taken {
            rl.readline(&prompt).is_ok_and(|line| {
                let input = line.trim().to_lowercase();
                input == "y" || input == "yes"
            })
        } else {
            warn!(
                "Console readline is not available; cannot prompt for plugin \"{}\" permissions",
                metadata.name
            );
            false
        };

        if let Some((wrapper, rl)) = rl_taken {
            wrapper.return_readline(rl);
        }

        (result, start_time.elapsed(), true)
    }

    /// Spawn initialization for a single plugin
    #[allow(clippy::too_many_lines)]
    async fn spawn_plugin_initialization(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
        candidate: PreparedPlugin,
    ) -> Result<PluginInitialization, ManagerError> {
        // Unload takes the same lock before checking dependent reservations.
        // Publish the loading consumer before its provider can disappear.
        let mut states = self.plugin_states.write().await;
        Self::ensure_running(server)?;
        {
            // Two preparations may read different names from the same path.
            // Reserve both identities until the hooks and loader finish.
            let plugins = self
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(owner) = plugins.iter().find(|p| {
                (p.metadata.name == candidate.metadata.name
                    || hot_reload::same_plugin_path(&p.path, path))
                    && matches!(
                        states.get(&p.metadata.name),
                        Some(PluginState::Loading | PluginState::Loaded)
                    )
            }) {
                let name = owner.metadata.name.clone();
                return Err(if owner.is_active {
                    ManagerError::AlreadyLoaded(name)
                } else {
                    ManagerError::Busy(name)
                });
            }
        }
        self.check_dependencies(&candidate.metadata)?;
        states.insert(candidate.metadata.name.clone(), PluginState::Loading);
        let PreparedPlugin {
            instance,
            metadata,
            loader_data,
            loader,
            ..
        } = candidate;

        let context = Arc::new(Context::new(
            metadata.clone(),
            server.clone(),
            Arc::clone(&self.handlers),
            Arc::clone(self),
            Arc::clone(&LOGGER_IMPL),
        ));

        // Create the plugin structure first
        let plugin = LoadedPlugin {
            metadata: metadata.clone(),
            instance: None, // Will be set after successful initialization
            loader: loader.clone(),
            loader_data: Some(loader_data),
            is_active: false, // Will be set to true after successful initialization
            context: context.clone(),
            path: path.to_path_buf(),
            stop_failure: Some(Arc::default()),
        };

        {
            let mut plugins = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // An entry that is still here was unloaded, but its library has to stay in memory.
            if let Some(index) = plugins
                .iter()
                .position(|p| p.metadata.name == metadata.name)
            {
                std::mem::forget(plugins.remove(index).loader_data);
            }
            plugins.push(plugin);
        };
        drop(states);

        // Spawn async task for plugin initialization
        let self_ref_clone = Arc::clone(self);
        let state_notify = Arc::clone(&self.state_notify);
        let plugin_name = metadata.name.clone();
        let loader_clone = loader.clone();
        let loaded_path = path.to_path_buf();

        let task = server.spawn_task(async move {
            // Initialize the plugin
            match Self::run_hook(async { instance.on_load(context.clone()).await }).await {
                Ok(()) => {
                    // Only successful initialization retires a pending retry. A later loader
                    // registration must not restart a plugin after an explicit unload.
                    self_ref_clone
                        .unloaded_files
                        .write()
                        .await
                        .retain(|queued| !hot_reload::same_plugin_path(queued, &loaded_path));
                    context.activate_recipes();
                    // Keep the same lock order as the load reservation. Once the
                    // instance is visible, unloading may immediately remove it.
                    {
                        let mut states = self_ref_clone.plugin_states.write().await;
                        let mut plugins = self_ref_clone
                            .plugins
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(plugin) =
                            plugins.iter_mut().find(|p| p.metadata.name == plugin_name)
                        {
                            plugin.instance = Some(instance);
                            plugin.is_active = true;
                            states.insert(plugin_name.clone(), PluginState::Loaded);
                        }
                    }
                    state_notify.notify_waiters();

                    info!("Loaded {} ({})", metadata.name, metadata.version);

                    if !metadata.permissions.is_empty() {
                        warn!(
                            "Plugin \"{}\" uses the following permissions: {:?}",
                            metadata.name, metadata.permissions
                        );
                    }
                    Ok(metadata)
                }
                Err(e) => {
                    // Handle initialization failure
                    let error_msg = format!("Initialization failed: {e}");
                    if let Err(reason) = self_ref_clone
                        .stop_instance(&context, Some(instance), loader_clone.as_ref(), Some(error_msg.clone()))
                        .await
                    {
                        warn!("Cleanup for {plugin_name} after failed initialization also failed ({reason})");
                    }

                    error!("Failed to initialize plugin {plugin_name}: {error_msg}",);
                    Err(LoaderError::InitializationFailed(e).into())
                }
            }
        });

        Ok(task)
    }

    /// Files in the plugin directory that are not deactivated
    fn plugin_files(directory: &Path) -> std::io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            let deactivated = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("deactivated"));
            if !deactivated && path.is_file() {
                files.push(path);
            }
        }
        Ok(files)
    }

    // Directory order is unspecified. Do not let HashMap collection silently
    // swap an instance and its dependency list when two files share a name.
    fn select_startup_files(candidates: &mut Vec<(PreparedPlugin, PathBuf)>) {
        candidates.sort_unstable_by(|left, right| left.1.cmp(&right.1));
        let mut selected = HashMap::<String, PathBuf>::new();
        candidates.retain(|(candidate, path)| {
            let name = &candidate.metadata.name;
            if let Some(first) = selected.get(name) {
                error!("Duplicate plugin {name:?}: using {first:?}, skipping {path:?}");
                return false;
            }
            selected.insert(name.clone(), path.clone());
            true
        });
    }

    /// Load all plugins from the plugin directory
    #[allow(clippy::too_many_lines)]
    pub async fn load_plugins(
        self: &Arc<Self>,
        server: &Arc<Server>,
    ) -> Result<std::time::Duration, ManagerError> {
        Self::ensure_running(server)?;
        let path = Path::new(PLUGIN_DIR);

        if !path.exists() {
            std::fs::create_dir(path)?;
            return Ok(std::time::Duration::ZERO);
        }

        let cache_path = path.join("permission_cache.json");
        let mut cache = None;

        let mut prepared_plugins = Vec::new();
        let loaders = self.get_loaders().await;

        for path in Self::plugin_files(path)? {
            // Find a loader that can handle this file
            let mut loader_found = false;
            for loader in &loaders {
                if loader.can_load(&path) {
                    match self.open_plugin(loader, &path).await {
                        Ok((candidate, signature)) => {
                            let name = &candidate.metadata.name;
                            let plugin_override =
                                server.advanced_config.plugins.overrides.get(name);

                            if plugin_override.is_some_and(|o| !o.enabled) {
                                info!("Plugin \"{name}\" is disabled in configuration, skipping.");
                                loader_found = true;
                                break;
                            }

                            let allow_unsigned = plugin_override
                                .and_then(|o| o.allow_unsigned)
                                .unwrap_or(server.advanced_config.plugins.allow_unsigned);

                            if !signature.accepts(allow_unsigned).await {
                                error!(
                                    "Plugin \"{name}\" ({path:?}) is unsigned or invalid and allow_unsigned is disabled in configuration, skipping."
                                );
                                loader_found = true;
                                break;
                            }

                            prepared_plugins.push((candidate, path.clone()));
                            loader_found = true;
                        }
                        Err(err) => error!("Failed to load plugin from {:?}: {}", path, err),
                    }
                    break;
                }
            }

            if !loader_found {
                self.unloaded_files.write().await.insert(path.clone());
            }
        }

        Self::select_startup_files(&mut prepared_plugins);
        // Resolve dependencies
        let metadata_list: Vec<(String, Vec<String>)> = prepared_plugins
            .iter()
            .map(|(p, _)| (p.metadata.name.clone(), p.metadata.dependencies.clone()))
            .collect();

        let (sorted_names, blocked) = Self::startup_order(&metadata_list);
        for issue in blocked {
            error!("{issue}");
        }

        // Map names back to prepared plugins
        let mut plugins_map: HashMap<String, (PreparedPlugin, PathBuf)> = prepared_plugins
            .into_iter()
            .map(|(p, path)| (p.metadata.name.clone(), (p, path)))
            .collect();

        let mut total_wait_time = std::time::Duration::ZERO;

        for name in sorted_names {
            if let Some((candidate, path)) = plugins_map.remove(&name) {
                // An earlier on_load or permission check may have failed.
                if let Err(error) = self.check_dependencies(&candidate.metadata) {
                    error!("{error}");
                    continue;
                }
                let (allowed, wait_time) = self
                    .clone()
                    .check_permissions_cached(&candidate, &mut cache, &cache_path, server)
                    .await;

                total_wait_time += wait_time;

                if !allowed {
                    warn!("Permission denied for plugin \"{name}\", skipping loading.");
                    continue;
                }

                match self
                    .spawn_plugin_initialization(server, &path, candidate)
                    .await
                {
                    Ok(task) => {
                        // We must await each initialization to ensure dependencies are ready
                        if let Err(err) = task.await {
                            error!("Plugin initialization task panicked: {}", err);
                        }
                    }
                    Err(err) => error!("{}", err),
                }
            }
        }

        Ok(total_wait_time)
    }

    async fn check_permissions_cached(
        &self,
        candidate: &PreparedPlugin,
        snapshot: &mut Option<cache::PermissionCache>,
        cache_path: &Path,
        server: &Arc<Server>,
    ) -> (bool, std::time::Duration) {
        let metadata = &candidate.metadata;
        let plugin_config = &server.advanced_config.plugins;
        let plugin_override = plugin_config.overrides.get(&metadata.name);

        let is_blocked = |p: &str| {
            plugin_config.blocked_permissions.iter().any(|b| b == p)
                || plugin_override.is_some_and(|o| o.blocked_permissions.iter().any(|b| b == p))
        };

        let is_pre_allowed = |p: &str| {
            plugin_config.allowed_permissions.iter().any(|a| a == p)
                || plugin_override.is_some_and(|o| o.allowed_permissions.iter().any(|a| a == p))
        };

        if metadata
            .permissions
            .iter()
            .all(|p| is_blocked(p) || is_pre_allowed(p))
        {
            return (true, Duration::ZERO);
        }

        let Some(hash) = &candidate.file_hash else {
            error!(
                "Cannot identify the file requesting permissions for plugin {:?}",
                metadata.name
            );
            return (false, Duration::ZERO);
        };
        let cache = match snapshot {
            Some(cache) => cache,
            None => match cache::PermissionCache::try_load(cache_path).await {
                Ok(value) => snapshot.insert(value),
                Err(err) => {
                    error!("Cannot read plugin permission decisions from {cache_path:?}: {err}");
                    return (false, Duration::ZERO);
                }
            },
        };
        if let Some(entry) = cache.entries.get(hash)
            && entry.permissions_requested == metadata.permissions
        {
            info!(
                "Found cached permission decision for plugin \"{}\" (approved: {})",
                metadata.name, entry.approved
            );
            return (entry.approved, Duration::ZERO);
        }

        let (approved, wait, cacheable) = if plugin_config.ask_permission_confirmation {
            self.ask_permission_confirmation(metadata)
        } else {
            info!(
                "Auto-approving permissions for plugin \"{}\" (ask_permission_confirmation is disabled)",
                metadata.name
            );
            (true, Duration::ZERO, true)
        };
        if !cacheable {
            return (approved, wait);
        }
        let entry = cache::PermissionCacheEntry {
            permissions_requested: metadata.permissions.clone(),
            approved,
        };
        let decision = cache
            .remember(cache_path, hash.clone(), entry)
            .await
            .unwrap_or_else(|err| {
                error!(
                    "Could not save the permission decision for {:?} to {cache_path:?}: {err}",
                    metadata.name
                );
                false
            });
        (decision, wait)
    }

    async fn reload_wasm(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
    ) -> Result<(), ManagerError> {
        hot_reload::preflight_then_switch(self.prepare_plugin(server, path), async |candidate| {
            let name = candidate.metadata.name.clone();
            let previous = {
                let plugins = self
                    .plugins
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let previous = plugins.iter().find(|p| hot_reload::same_plugin_path(&p.path, path));
                if !hot_reload::same_identity(
                    previous.map(|p| p.metadata.name.as_str()),
                    &name,
                ) {
                    return Err(LoaderError::RuntimeError(
                        format!("Reload changed the plugin name to {name:?}; restart to rename it"),
                    ).into());
                }
                if plugins.iter().any(|p| {
                    p.metadata.name == name && !hot_reload::same_plugin_path(&p.path, path)
                }) {
                    return Err(LoaderError::RuntimeError(
                        format!("Plugin {name:?} is already loaded from a different path"),
                    ).into());
                }
                if previous.is_some_and(|p| !p.is_active || !p.loader.can_unload()) {
                    return Err(LoaderError::RuntimeError(
                        format!("Plugin {name:?} cannot be replaced while inactive, loading, or non-unloadable"),
                    ).into());
                }
                previous.is_some()
            };
            if previous {
                info!("Hot-reloading plugin: {name}");
                self.unload_plugin(&name).await?;
            }
            let task = self.spawn_plugin_initialization(server, path, candidate).await?;
            Self::finish_loading(task).await.map(|_| ())
        }).await
    }

    async fn open_plugin(
        &self,
        loader: &Arc<dyn PluginLoader>,
        path: &Path,
    ) -> Result<(PreparedPlugin, SignatureCheck), LoaderError> {
        self.before_plugin_load(path);
        let (instance, metadata, data) = loader.load(path).await?;
        let (loader_data, file_hash, signature) = match data.downcast::<PluginFileData>() {
            Ok(file) => (file.data, Some(file.hash), file.signature),
            Err(data) => {
                let loader = loader.clone();
                let path = path.to_owned();
                let check = SignatureCheck::Deferred(Box::new(move || loader.is_signed(&path)));
                (data, None, check)
            }
        };
        // Keep the native library alive through instance destruction even
        // when the caller cancels while waiting for a legacy file digest.
        let mut candidate = PreparedPlugin {
            instance,
            metadata,
            loader_data,
            loader: loader.clone(),
            file_hash,
        };
        if candidate.file_hash.is_none() && !candidate.metadata.permissions.is_empty() {
            // Never hash the path again after a prompt or dependency wait.
            // A missing digest only blocks decisions that need an identity.
            match cache::calculate_hash(path).await {
                Ok(hash) => candidate.file_hash = Some(hash),
                Err(err) => warn!("Cannot identify plugin file {path:?}: {err}"),
            }
        }
        Ok((candidate, signature))
    }

    async fn prepare_plugin(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
    ) -> Result<PreparedPlugin, ManagerError> {
        Self::ensure_running(server)?;
        if !server.advanced_config.plugins.enabled {
            return Err(ManagerError::LoaderError(LoaderError::RuntimeError(
                "Plugin system is disabled in configuration".to_string(),
            )));
        }

        let loaders = self.get_loaders().await;
        for loader in &loaders {
            if loader.can_load(path) {
                let (candidate, signature) = self.open_plugin(loader, path).await?;
                let name = &candidate.metadata.name;

                let plugin_override = server.advanced_config.plugins.overrides.get(name);

                if plugin_override.is_some_and(|o| !o.enabled) {
                    return Err(ManagerError::LoaderError(LoaderError::RuntimeError(
                        format!("Plugin \"{name}\" is disabled in configuration"),
                    )));
                }

                let allow_unsigned = plugin_override
                    .and_then(|o| o.allow_unsigned)
                    .unwrap_or(server.advanced_config.plugins.allow_unsigned);

                if !signature.accepts(allow_unsigned).await {
                    return Err(ManagerError::LoaderError(LoaderError::RuntimeError(
                        format!(
                            "Plugin \"{name}\" is unsigned or invalid and allow_unsigned is disabled"
                        ),
                    )));
                }

                // Reject an incompatible Wasm replacement before stopping the current instance.
                self.check_dependencies(&candidate.metadata)?;
                let cache_path = Path::new(PLUGIN_DIR).join("permission_cache.json");
                let mut cache = None;

                let (allowed, _) = self
                    .check_permissions_cached(&candidate, &mut cache, &cache_path, server)
                    .await;

                if !allowed {
                    warn!("Permission denied for plugin \"{name}\", skipping loading.");
                    return Err(ManagerError::LoaderError(LoaderError::RuntimeError(
                        "Permission denied".to_string(),
                    )));
                }

                return Ok(candidate);
            }
        }

        // No loader could handle this file, track it for future attempts
        self.unloaded_files.write().await.insert(path.to_path_buf());

        Err(ManagerError::PluginNotFound(
            path.to_string_lossy().to_string(),
        ))
    }

    async fn finish_loading(task: PluginInitialization) -> Result<PluginMetadata, ManagerError> {
        task.await
            .map_err(|e| LoaderError::InitializationFailed(format!("Task join error: {e}")))?
    }

    /// Start loading a plugin asynchronously.
    async fn start_loading_plugin(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
    ) -> Result<PluginInitialization, ManagerError> {
        if let Some(name) = self.active_plugin_at(path) {
            return Err(ManagerError::AlreadyLoaded(name));
        }
        let candidate = self.prepare_plugin(server, path).await?;
        self.spawn_plugin_initialization(server, path, candidate)
            .await
    }

    /// Attempt to load a single plugin file
    pub async fn try_load_plugin(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
    ) -> Result<(), ManagerError> {
        let task = self.start_loading_plugin(server, path).await?;
        let result = Self::finish_loading(task).await;
        self.refresh_plugin_choices(server).await;
        result.map(|_| ())
    }

    /// Load the plugin file in `directory` that is called `name`, with or without its extension
    pub(crate) async fn load_plugin_file(
        self: &Arc<Self>,
        server: &Arc<Server>,
        directory: &Path,
        name: &str,
    ) -> Result<(PathBuf, PluginMetadata), ManagerError> {
        let loaders = self.get_loaders().await;
        let directory = directory.to_owned();
        let name = name.to_owned();
        let result = async {
            let path = tokio::task::spawn_blocking(move || {
                Self::find_plugin_file(&directory, &loaders, &name)
            })
            .await
            .map_err(std::io::Error::other)??;
            let task = self.start_loading_plugin(server, &path).await?;
            Ok((path, Self::finish_loading(task).await?))
        }
        .await;
        self.refresh_plugin_choices(server).await;
        result
    }

    /// The name is only compared with the files that are there. It never becomes part of a path,
    /// so it cannot lead out of the directory.
    fn find_plugin_file(
        directory: &Path,
        loaders: &[Arc<dyn PluginLoader>],
        name: &str,
    ) -> Result<PathBuf, ManagerError> {
        let name = Some(OsStr::new(name));
        let mut files = Self::plugin_files(directory)?;
        files.retain(|file| loaders.iter().any(|loader| loader.can_load(file)));

        if let Some(index) = files.iter().position(|file| file.file_name() == name) {
            return Ok(files.swap_remove(index));
        }
        files.retain(|file| file.file_stem() == name);
        if files.len() > 1 {
            let names: Vec<_> = files
                .iter()
                .filter_map(|file| file.file_name()?.to_str())
                .collect();
            return Err(ManagerError::AmbiguousFile(names.join(", ")));
        }
        files.pop().ok_or(ManagerError::FileNotFound)
    }

    pub(crate) async fn refresh_plugin_choices(self: &Arc<Self>, server: &Arc<Server>) {
        self.refresh_plugin_choices_in(server, PathBuf::from(PLUGIN_DIR))
            .await;
    }

    async fn refresh_plugin_choices_in(self: &Arc<Self>, server: &Arc<Server>, directory: PathBuf) {
        // Serialize scans, but never call command observers under a manager lock.
        let scan = self.choice_scan.lock().await;
        let loaders = self.get_loaders().await;
        let manager = Arc::clone(self);
        let (files, names) = tokio::task::spawn_blocking(move || {
            let mut files = Self::plugin_files(&directory).unwrap_or_default();
            files.retain(|file| loaders.iter().any(|loader| loader.can_load(file)));
            manager.plugin_choice_values(files)
        })
        .await
        .unwrap_or_else(|_| self.plugin_choice_values(Vec::new()));
        let viewers = self.command_choices.update(files, names);
        drop(scan);
        self.command_choices.broadcast(server, viewers);
    }

    fn plugin_choice_values(&self, files: Vec<PathBuf>) -> (Vec<String>, Vec<String>) {
        // A load or unload can finish while can_load runs. Derive both lists
        // from one registry read and compare paths only after releasing it.
        let active: Vec<_> = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|p| p.is_active)
            .map(|p| {
                (
                    p.path.clone(),
                    p.instance.as_ref().map(|_| p.metadata.name.clone()),
                )
            })
            .collect();
        let files = files
            .into_iter()
            .filter(|file| {
                !active
                    .iter()
                    .any(|(path, _)| hot_reload::same_plugin_path(path, file))
            })
            .filter_map(|file| file.file_name()?.to_str().map(str::to_owned))
            .collect();
        let names = active.into_iter().filter_map(|(_, name)| name).collect();
        (files, names)
    }

    /// Name of the active plugin that was loaded from `path`
    fn active_plugin_at(&self, path: &Path) -> Option<String> {
        self.plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|p| p.is_active && hot_reload::same_plugin_path(&p.path, path))
            .map(|p| p.metadata.name.clone())
    }

    /// Wait for a plugin to finish loading
    pub async fn wait_for_plugin(&self, plugin_name: &str) -> Result<(), ManagerError> {
        loop {
            // notify_waiters retains no permit for a future created after we read the state.
            let changed = self.state_notify.notified();
            let state = self.plugin_states.read().await.get(plugin_name).cloned();
            if let Some(state) = state {
                match state {
                    PluginState::Loaded => return Ok(()),
                    PluginState::Failed(error) => {
                        return Err(ManagerError::LoaderError(
                            LoaderError::InitializationFailed(error),
                        ));
                    }
                    PluginState::Loading => {
                        changed.await;
                        continue;
                    }
                }
            }
            return Err(ManagerError::PluginNotFound(plugin_name.to_string()));
        }
    }

    /// Get the current state of a plugin
    pub async fn get_plugin_state(&self, plugin_name: &str) -> Option<PluginState> {
        self.plugin_states.read().await.get(plugin_name).cloned()
    }

    /// Checks if plugin active
    #[must_use]
    pub fn is_plugin_active(&self, name: &str) -> bool {
        let plugins = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugins
            .iter()
            .any(|p| p.metadata.name == name && p.is_active && p.instance.is_some())
    }

    /// Get list of active plugins
    #[must_use]
    pub fn active_plugins(&self) -> Vec<PluginMetadata> {
        let plugins = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugins
            .iter()
            .filter(|p| p.is_active && p.instance.is_some())
            .map(|p| p.metadata.clone())
            .collect()
    }

    /// Get telemetry information for all active plugins.
    #[must_use]
    pub fn active_plugins_telemetry(&self) -> Vec<crate::telemetry::PluginInfo> {
        let plugins = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugins
            .iter()
            .filter(|p| p.is_active && p.instance.is_some())
            .map(|p| crate::telemetry::PluginInfo {
                name: p.metadata.name.clone(),
                version: p.metadata.version.clone(),
                language: p
                    .loader_data
                    .as_deref()
                    .and_then(|data| p.loader.binding_language(data)),
            })
            .collect()
    }

    /// Checks if plugin loaded
    #[must_use]
    pub fn is_plugin_loaded(&self, name: &str) -> bool {
        let plugins = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugins.iter().any(|p| p.metadata.name == name)
    }

    /// Get list of loaded plugins
    #[must_use]
    pub fn loaded_plugins(&self) -> Vec<PluginMetadata> {
        let plugins = self
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        plugins.iter().map(|p| p.metadata.clone()).collect()
    }

    /// Unload a plugin by name
    pub async fn unload_plugin(&self, name: &str) -> Result<(), ManagerError> {
        self.unload_instance(name, true).await
    }

    async fn unload_instance(&self, name: &str, refresh: bool) -> Result<(), ManagerError> {
        let (context, instance, loader) = {
            let states = self.plugin_states.read().await;
            let mut plugins = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = plugins
                .iter()
                .position(|p| p.metadata.name == name && p.is_active)
                .ok_or_else(|| ManagerError::PluginNotFound(name.to_string()))?;
            if let Some(consumer) = plugins.iter().find(|p| {
                matches!(
                    states.get(&p.metadata.name),
                    Some(PluginState::Loading | PluginState::Loaded)
                ) && p
                    .metadata
                    .dependencies
                    .iter()
                    .any(|dependency| dependency == name)
            }) {
                return Err(ManagerError::DependencyError(format!(
                    "Cannot unload {name} while {} depends on it",
                    consumer.metadata.name
                )));
            }
            // Keep the metadata visible until on_unload no longer needs its dependencies.
            let plugin = &mut plugins[index];
            plugin.is_active = false;
            (
                plugin.context.clone(),
                plugin.instance.take(),
                plugin.loader.clone(),
            )
        };

        // From deactivation through cleanup there must be no cancellation
        // point in the caller. Dropping its JoinHandle only detaches the work.
        let server = Arc::clone(&context.server);
        server
            .spawn_task(async move {
                let owner = &context.plugin_manager;
                let result = owner
                    .stop_instance(&context, instance, loader.as_ref(), None)
                    .await;
                if refresh {
                    owner.refresh_plugin_choices(&context.server).await;
                }
                result
            })
            .await
            .map_err(|e| LoaderError::RuntimeError(format!("Failed to stop plugin {name}: {e}")))?
    }

    async fn stop_instance(
        &self,
        context: &Arc<Context>,
        instance: Option<Arc<dyn Plugin>>,
        loader: &dyn PluginLoader,
        init_failure: Option<String>,
    ) -> Result<(), ManagerError> {
        let failed_init = init_failure.is_some();
        // Both cancellation and unwinding must leave a usable state for
        // shutdown. Drop the instance while the library is still resident.
        let cleanup = std::panic::AssertUnwindSafe(async move {
            self.unregister_plugin(context).await;
            let hook_error = if let Some(instance) = instance {
                instance.on_unload(context.clone()).await.err()
            } else {
                None
            };
            (hook_error, failed_init || loader.can_unload())
        })
        .catch_unwind()
        .await;

        // Unwinding can leave code registered. Keep the library resident,
        // as for a loader that forbids unloading, and wake state waiters.
        let (hook_error, remove) = cleanup.unwrap_or_else(|_| {
            (
                Some("Plugin cleanup panicked, retaining the library".to_owned()),
                false,
            )
        });
        // Keep the registry entry and path until the loader releases its data.
        // No registry lock may span a loader callback.
        let mut result = Ok(());
        if remove {
            let data = self
                .plugins
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter_mut()
                .find(|p| Arc::ptr_eq(&p.context, context))
                .and_then(|p| p.loader_data.take());
            if let Some(data) = data {
                result = std::panic::AssertUnwindSafe(async {
                    loader.unload(data).await.map_err(Self::own_unload_error)
                })
                .catch_unwind()
                .await
                .unwrap_or_else(|_| {
                    Err(LoaderError::RuntimeError(
                        "Plugin loader panicked during unload".to_owned(),
                    ))
                });
            }
        }

        let name = &context.get_metadata().name;
        if let Some(message) = hook_error {
            let detail = format!("Plugin {name} stopped, but on_unload failed ({message})");
            let message = match result {
                Ok(()) => detail,
                Err(error) => format!("{detail} and the loader failed ({error})"),
            };
            result = Err(LoaderError::RuntimeError(message));
        }
        // The command's receiver may already be gone.
        let failure = result.as_ref().err().map(|error| {
            let message = match error {
                LoaderError::RuntimeError(text) => text.clone(),
                _ => format!("Plugin {name} failed to unload ({error})"),
            };
            if !failed_init {
                error!("Failed to unload plugin {name}: {message}");
            }
            message
        });
        let mut states = self.plugin_states.write().await;
        self.finish_unload(context, remove, failure);
        if let Some(error) = init_failure {
            states.insert(name.clone(), PluginState::Failed(error));
        } else {
            states.remove(name);
        }
        drop(states);
        self.state_notify.notify_waiters();
        Ok(result?)
    }

    // A third-party error can run loader code in Display and Drop. Materialize
    // it inside the unload boundary, before notifying waiters or returning it.
    fn own_unload_error(error: LoaderError) -> LoaderError {
        use std::fmt::Write as _;

        let LoaderError::WasmInitializationError(source) = error else {
            return error;
        };
        let mut message = String::new();
        if write!(message, "{source}").is_err() {
            "unprintable loader error".clone_into(&mut message);
        }
        LoaderError::WasmInitializationError(message.into())
    }

    fn finish_unload(&self, context: &Arc<Context>, remove: bool, failure: Option<String>) {
        let mut plugins = self
            .plugins
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = plugins
            .iter()
            .position(|p| Arc::ptr_eq(&p.context, context))
        {
            if let Some(report) = plugins[index].stop_failure.take()
                && let Some(message) = failure
            {
                let _ = report.set(message);
            }
            if remove {
                plugins.remove(index);
            }
        }
    }

    /// Removes what a plugin has registered through its context.
    async fn unregister_plugin(&self, context: &Context) {
        let name = &context.get_metadata().name;
        context.unregister_resources();
        // Only registrations provided by this instance disappear. Host loaders
        // and loader handles used to unload an existing child remain valid.
        let loaders: Vec<_> = self
            .loaders
            .write()
            .await
            .extract_if(.., |r| r.owner.as_ref() == Some(name))
            .collect();
        drop(loaders);
        // A later provider can replace a service under the same public name.
        // Drop the old payloads only after releasing the registry lock.
        let removed: Vec<_> = self
            .services
            .write()
            .await
            .extract_if(|_, service| &service.owner == name)
            .collect();
        drop(removed);
        self.unregister_handlers(name);
        self.java_versions.unregister(name);
        self.bedrock_versions.unregister(name);
        context.unregister_commands();
    }

    fn unregister_handlers(&self, source: &str) {
        self.handlers.rcu(|handlers| {
            let mut new_handlers = (**handlers).clone();
            new_handlers.retain(|_, handlers| {
                handlers.retain(|handler| handler.source() != Some(source));
                !handlers.is_empty()
            });
            Arc::new(new_handlers)
        });
    }

    /// Get all plugins that are currently loading
    pub async fn get_loading_plugins(&self) -> Vec<String> {
        let plugin_states = self.plugin_states.read().await;
        plugin_states
            .iter()
            .filter(|(_, state)| matches!(state, PluginState::Loading))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Get all plugins that failed to load
    pub async fn get_failed_plugins(&self) -> Vec<(String, String)> {
        let plugin_states = self.plugin_states.read().await;
        plugin_states
            .iter()
            .filter_map(|(name, state)| {
                if let PluginState::Failed(error) = state {
                    Some((name.clone(), error.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Check if all plugins have finished loading (either succeeded or failed)
    pub async fn all_plugins_loaded(&self) -> bool {
        let plugin_states = self.plugin_states.read().await;
        !plugin_states
            .values()
            .any(|state| matches!(state, PluginState::Loading))
    }

    /// Wait for all plugins to finish loading
    pub async fn wait_for_all_plugins(&self) {
        loop {
            let changed = self.state_notify.notified();
            if self.all_plugins_loaded().await {
                return;
            }
            changed.await;
        }
    }

    /// Register an event handler
    pub fn register<E, H>(&self, handler: Arc<H>, priority: EventPriority, blocking: bool)
    where
        E: Payload + Send + Sync + 'static,
        H: EventHandler<E> + 'static,
    {
        let typed_handler = Arc::new(TypedEventHandler {
            handler,
            priority,
            blocking,
            source: None,
            _phantom: std::marker::PhantomData,
        });

        self.handlers.rcu(|handlers| {
            let mut new_handlers = (**handlers).clone();
            new_handlers
                .entry(E::get_name_static())
                .or_default()
                .push(typed_handler.clone());
            Arc::new(new_handlers)
        });
    }

    #[must_use]
    pub fn has_handlers<E: Payload + 'static>(&self) -> bool {
        self.handlers
            .load()
            .get(E::get_name_static())
            .is_some_and(|handlers| !handlers.is_empty())
    }

    /// Whether a handler needs this packet.
    pub(crate) fn observes_packet<E: PacketEvent + 'static>(&self, packet: PacketType) -> bool {
        self.any_handler::<E>(|handler| handler.needs_packet(packet))
    }

    /// Whether a plugin that listens to `E` called the code that runs now. It
    /// would never finish if that code waited for its next event.
    pub(crate) fn is_caller_listening<E: Payload + 'static>(&self) -> bool {
        self.any_handler::<E>(|handler| handler.is_caller())
    }

    /// Keeps the callbacks of `PacketSentEvent` with one connection until the
    /// permit is dropped, if they have to take turns anyway.
    ///
    /// Without it the plugins would go to another connection after each packet.
    /// To wake the thread of that one takes longer than most handlers run.
    pub(crate) async fn packet_turn(&self) -> Option<SemaphorePermit<'_>> {
        if self.any_handler::<server::packet::PacketSentEvent>(|handler| !handler.is_serialized()) {
            return None;
        }
        self.packet_turns.acquire().await.ok()
    }

    fn any_handler<E: Payload + 'static>(
        &self,
        test: impl FnMut(&Arc<dyn DynEventHandler>) -> bool,
    ) -> bool {
        self.handlers
            .load()
            .get(E::get_name_static())
            .is_some_and(|handlers| handlers.iter().any(test))
    }

    /// The plugins that listen to `E`. If some of them want every packet, only those.
    pub(crate) fn packet_listeners<E: PacketEvent + 'static>(&self) -> Vec<String> {
        let handlers = self.handlers.load();
        let Some(handlers) = handlers.get(E::get_name_static()) else {
            return Vec::new();
        };
        let all = handlers.iter().any(|handler| handler.packets().is_none());
        let mut names: Vec<_> = handlers
            .iter()
            .filter(|handler| !all || handler.packets().is_none())
            .filter_map(|handler| Some(handler.source()?.to_owned()))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Fire an event to all registered handlers
    pub async fn fire<E: Payload + Send + Sync + 'static>(
        &self,
        server: &Arc<Server>,
        event: &mut E,
    ) {
        self.fire_dyn(server, E::get_name_static(), event).await;
    }

    async fn fire_dyn(
        &self,
        server: &Arc<Server>,
        event_name: &'static str,
        event: &mut (dyn Payload + Send + Sync),
    ) {
        let handlers_map = self.handlers.load();
        if handlers_map.is_empty() {
            return;
        }

        let Some(handlers) = handlers_map.get(event_name) else {
            return;
        };

        if handlers.is_empty() {
            return;
        }

        Self::dispatch_handlers(server, handlers, event).await;
    }

    // A single listener has neither a priority ordering nor concurrent observers.
    // Keep the same snapshot through all edits and the final notification.
    async fn dispatch_handlers(
        server: &Arc<Server>,
        handlers: &[Arc<dyn DynEventHandler>],
        event: &mut (dyn Payload + Send + Sync),
    ) {
        if let [handler] = handlers {
            if handler.is_blocking() {
                handler.handle_blocking_dyn(server, event).await;
            } else {
                handler.handle_dyn(server, event).await;
            }
            return;
        }
        Self::dispatch_blocking_handlers(server, handlers, event).await;
        Self::dispatch_observers(server, handlers, event).await;
    }

    async fn dispatch_blocking_handlers(
        server: &Arc<Server>,
        handlers: &[Arc<dyn DynEventHandler>],
        event: &mut (dyn Payload + Send + Sync),
    ) {
        let blocking = handlers.iter().filter(|handler| handler.is_blocking());
        let mut first_handlers = blocking.clone();
        let Some(first) = first_handlers.next() else {
            return;
        };
        if first_handlers.next().is_none() {
            first.handle_blocking_dyn(server, event).await;
            return;
        }

        // Existing native plugins can publish registration-ordered snapshots.
        // Traverse each priority in registration order without copying the snapshot.
        for priority in [
            EventPriority::Lowest,
            EventPriority::Low,
            EventPriority::Normal,
            EventPriority::High,
            EventPriority::Highest,
        ] {
            for handler in blocking
                .clone()
                .filter(|handler| handler.get_priority() == &priority)
            {
                handler.handle_blocking_dyn(server, event).await;
            }
        }
    }

    pub(crate) async fn dispatch_observers(
        server: &Arc<Server>,
        handlers: &[Arc<dyn DynEventHandler>],
        event: &(dyn Payload + Send + Sync),
    ) {
        join_all(
            handlers
                .iter()
                .filter(|handler| !handler.is_blocking())
                .map(|handler| handler.handle_dyn(server, event)),
        )
        .await;
    }

    /// Applies listeners that can replace or cancel a Bedrock input packet.
    pub(crate) fn apply_packet_filters(
        server: &Arc<Server>,
        handlers: &[Arc<dyn DynEventHandler>],
        event: &mut server::packet::PacketReceivedEvent,
    ) {
        if handlers.iter().any(|handler| handler.is_blocking()) {
            Self::wait_for_handlers(
                server,
                Self::dispatch_blocking_handlers(server, handlers, event),
            );
        }
    }

    /// Fire an event to all registered handlers synchronously (blocking if handlers exist).
    /// If no handlers are registered for this event, returns immediately without runtime overhead.
    pub fn fire_blocking<E: Payload + Send + Sync + 'static>(
        &self,
        server: &Arc<Server>,
        event: &mut E,
    ) {
        self.fire_blocking_dyn(server, E::get_name_static(), event);
    }

    /// Construct and synchronously dispatch an event only if it has listeners.
    pub(crate) fn fire_blocking_lazy<E: Payload + Send + Sync + 'static>(
        &self,
        server: &Arc<Server>,
        create: impl FnOnce() -> E,
    ) -> Option<E> {
        let event_name = E::get_name_static();
        let handlers_map = self.handlers.load();
        let handlers = handlers_map.get(event_name)?;
        if handlers.is_empty() {
            return None;
        }

        let mut event = create();
        Self::wait_for_handlers(
            server,
            Self::dispatch_handlers(server, handlers, &mut event),
        );
        Some(event)
    }

    fn fire_blocking_dyn(
        &self,
        server: &Arc<Server>,
        event_name: &'static str,
        event: &mut (dyn Payload + Send + Sync),
    ) {
        let handlers_map = self.handlers.load();
        if handlers_map.is_empty() {
            return;
        }

        let Some(handlers) = handlers_map.get(event_name) else {
            return;
        };

        if handlers.is_empty() {
            return;
        }

        Self::wait_for_handlers(server, Self::dispatch_handlers(server, handlers, event));
    }

    pub(crate) fn wait_for_handlers(server: &Server, callbacks: impl Future<Output = ()>) {
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| server.runtime.block_on(callbacks));
        } else {
            server.runtime.block_on(callbacks);
        }
    }

    #[expect(clippy::result_unit_err)]
    pub async fn send_message(
        &self,
        sender: &str,
        recipient: &str,
        message: &[u8],
    ) -> Result<Result<Vec<u8>, String>, ()> {
        if sender == recipient {
            return Err(());
        }

        let instance = {
            let plugins = self
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target_plugin = plugins
                .iter()
                .find(|p| p.metadata.name == recipient)
                .ok_or(())?;
            target_plugin.instance.clone()
        };
        if let Some(instance) = instance {
            Ok(instance.on_ipc_message(sender, message).await)
        } else {
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        data::VanillaData,
        plugin::{
            loader::{PluginLoadFuture, PluginUnloadFuture},
            server::server_command::ServerCommandEvent,
        },
    };
    use sculith_config::{
        AdvancedConfiguration, BasicConfiguration, PluginOverride, TelemetryConfig,
        world::WorldPreset,
    };
    use sculith_util::permission::{Permission, PermissionDefault};
    use std::sync::{atomic::Ordering::Relaxed, mpsc};
    use tokio::sync::Mutex;

    struct CommandEdit {
        marker: char,
        cancelled: Option<bool>,
    }

    impl EventHandler<ServerCommandEvent> for CommandEdit {
        fn handle_blocking<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut ServerCommandEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                event.command.push(self.marker);
                if let Some(cancelled) = self.cancelled {
                    event.cancelled = cancelled;
                }
            })
        }
    }

    struct CommandObserver(mpsc::Sender<(String, bool)>);

    impl EventHandler<ServerCommandEvent> for CommandObserver {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a ServerCommandEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::task::yield_now().await;
                assert!(
                    self.0
                        .send((event.command.clone(), event.cancelled))
                        .is_ok()
                );
            })
        }
    }

    async fn event_server() -> Result<(tempfile::TempDir, Arc<Server>), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let basic = BasicConfiguration {
            default_level_name: directory
                .path()
                .join("world")
                .to_string_lossy()
                .into_owned(),
            allow_chat_reports: false,
            allow_nether: false,
            allow_end: false,
            ..BasicConfiguration::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = WorldPreset::Flat;
        advanced
            .plugins
            .allowed_permissions
            .push("probe:preapproved".into());
        let stays_off = PluginOverride {
            restart_after_error: Some(false),
            ..PluginOverride::default()
        };
        advanced.plugins.overrides.insert("shop".into(), stays_off);
        advanced.networking.bedrock.online_mode = false;
        advanced.advancement.enabled = false;
        let server = Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await?;
        Ok((directory, server))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lazy_dispatch_keeps_one_handler_snapshot_for_each_event()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, server) = event_server().await?;
        let manager = &server.plugin_manager;
        let mut constructed = false;
        let unused = manager.fire_blocking_lazy(&server, || {
            constructed = true;
            ServerCommandEvent::new("empty".into())
        });
        assert!(unused.is_none() && !constructed);

        let register = |marker, cancelled| {
            manager.register(
                Arc::new(CommandEdit {
                    marker,
                    cancelled: Some(cancelled),
                }),
                EventPriority::Normal,
                true,
            );
        };
        register('a', true);
        // Registration between selection and delivery must start with the next event.
        let first = manager
            .fire_blocking_lazy(&server, || {
                register('b', false);
                ServerCommandEvent::new("first".into())
            })
            .ok_or("missing command event")?;
        let mut second = ServerCommandEvent::new("second".into());
        manager.fire_blocking(&server, &mut second);
        server.shutdown().await;

        assert_eq!((first.command.as_str(), first.cancelled), ("firsta", true));
        assert_eq!(
            (second.command.as_str(), second.cancelled),
            ("secondab", false)
        );
        Ok(())
    }

    #[tokio::test]
    async fn blocking_event_priorities_keep_equal_order_and_notify_after_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, server) = event_server().await?;
        let manager = &server.plugin_manager;
        let context = Context::new(
            PluginMetadata {
                name: "priority-test".into(),
                version: "0.1.0".into(),
                authors: Vec::new(),
                description: String::new(),
                dependencies: Vec::new(),
                permissions: Vec::new(),
            },
            server.clone(),
            manager.handlers.clone(),
            manager.clone(),
            LOGGER_IMPL.clone(),
        );

        let (sender, observed) = mpsc::channel();
        manager.register(
            Arc::new(CommandObserver(sender)),
            EventPriority::Lowest,
            false,
        );
        let mut observed_alone = ServerCommandEvent::new("single".into());
        manager.fire(&server, &mut observed_alone).await;
        assert_eq!(observed.try_recv()?, (observed_alone.command, false));
        assert!(observed.try_recv().is_err());

        let blockers = [
            (EventPriority::Highest, '5', Some(false), None),
            (EventPriority::Normal, 'a', None, None),
            (EventPriority::Low, '2', None, Some(&context)),
            (EventPriority::Lowest, '1', Some(true), None),
            (EventPriority::Normal, 'b', None, Some(&context)),
            (EventPriority::High, '4', None, None),
            (EventPriority::Normal, 'c', None, None),
        ];
        for (priority, marker, cancelled, context) in blockers {
            let edit = Arc::new(CommandEdit { marker, cancelled });
            if let Some(context) = context {
                context.register_event(edit, priority, true);
            } else {
                manager.register(edit, priority, true);
            }
        }

        let mut first = ServerCommandEvent::new("command".into());
        manager.fire(&server, &mut first).await;
        manager.unregister_handlers(&context.get_metadata().name);
        let mut second = ServerCommandEvent::new("command".into());
        manager.fire(&server, &mut second).await;
        server.shutdown().await;

        assert_eq!(
            (first.command.as_str(), first.cancelled),
            ("command12abc45", false)
        );
        assert_eq!(observed.try_recv()?, (first.command, false));
        assert_eq!(
            (second.command.as_str(), second.cancelled),
            ("command1ac45", false)
        );
        assert_eq!(observed.try_recv()?, (second.command, false));
        assert!(observed.try_recv().is_err());
        Ok(())
    }

    struct ScanPause {
        first: Option<PathBuf>,
        paused: tokio::sync::oneshot::Sender<PathBuf>,
        resume: tokio::sync::oneshot::Receiver<()>,
    }

    #[derive(Default)]
    struct FakeState {
        scan: std::sync::Mutex<Option<ScanPause>>,
        /// Keeps the hooks of the plugins from returning while a test holds it.
        gate: Mutex<()>,
        loader_started: Notify,
        loader_gate: Mutex<()>,
        load_fails: AtomicBool,
        unload_fails: AtomicBool,
        broken_unload_display: AtomicBool,
        outlived_library: AtomicBool,
    }

    #[derive(Debug)]
    struct UnprintableError;

    impl std::fmt::Display for UnprintableError {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            Err(std::fmt::Error)
        }
    }

    impl std::error::Error for UnprintableError {}

    /// Open until the loader data is dropped.
    struct FakeLibrary(Arc<AtomicBool>);

    impl Drop for FakeLibrary {
        fn drop(&mut self) {
            self.0.store(false, Relaxed);
        }
    }

    struct FakePlugin {
        library_open: Arc<AtomicBool>,
        state: Arc<FakeState>,
    }

    impl Drop for FakePlugin {
        fn drop(&mut self) {
            // This is where a native plugin would crash the server.
            if !self.library_open.load(Relaxed) {
                self.state.outlived_library.store(true, Relaxed);
            }
        }
    }

    impl Plugin for FakePlugin {
        fn on_load(&self, context: Arc<Context>) -> PluginFuture<'_, Result<(), String>> {
            Box::pin(async move {
                let node = format!("{}:play", context.get_metadata().name);
                context.register_permission(Permission::new(
                    &node,
                    "",
                    PermissionDefault::Allow,
                ))?;
                context
                    .register_service("events", Arc::new(ServerCommandEvent::new(node)))
                    .await;
                let edit = CommandEdit {
                    marker: 'x',
                    cancelled: None,
                };
                context.register_event(Arc::new(edit), EventPriority::Normal, true);
                let _open = self.state.gate.lock().await;
                if self.state.load_fails.load(Relaxed) {
                    return Err("missing configuration".into());
                }
                Ok(())
            })
        }

        fn on_unload(&self, _context: Arc<Context>) -> PluginFuture<'_, Result<(), String>> {
            Box::pin(async move {
                let _open = self.state.gate.lock().await;
                if self.state.unload_fails.load(Relaxed) {
                    return Err("save failed".into());
                }
                Ok(())
            })
        }
    }

    /// The first line names the plugin. Additional lines name its required plugins.
    struct FakeLoader {
        can_unload: bool,
        state: Arc<FakeState>,
    }

    impl PluginLoader for FakeLoader {
        fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a> {
            Box::pin(async move {
                let file = std::fs::read_to_string(path)
                    .map_err(|error| LoaderError::LibraryLoad(error.to_string()))?;
                if path.extension().is_some_and(|ext| ext == "gone") {
                    std::fs::remove_file(path)
                        .map_err(|error| LoaderError::LibraryLoad(error.to_string()))?;
                }
                let mut names = file.lines();
                let library_open = Arc::new(AtomicBool::new(true));
                let plugin = FakePlugin {
                    library_open: library_open.clone(),
                    state: self.state.clone(),
                };
                let metadata = PluginMetadata {
                    name: names.next().unwrap_or_default().to_owned(),
                    version: "0.1.0".into(),
                    authors: Vec::new(),
                    description: String::new(),
                    dependencies: names.map(str::to_owned).collect(),
                    permissions: if file == "original" {
                        vec!["probe:access".to_owned()]
                    } else {
                        Vec::new()
                    },
                };
                let library = Box::new(FakeLibrary(library_open)) as Box<dyn Any + Send + Sync>;
                let data = if path.extension().is_some_and(|ext| ext == "mock") {
                    Box::new(PluginFileData {
                        data: library,
                        hash: cache::calculate_hash_for_bytes(file.as_bytes()),
                        signature: SignatureCheck::Checked(false),
                    }) as Box<dyn Any + Send + Sync>
                } else {
                    library
                };
                Ok((Arc::new(plugin) as Arc<dyn Plugin>, metadata, data))
            })
        }

        fn can_load(&self, path: &Path) -> bool {
            // Pause only the directory scan, never the load which races it.
            let pause = {
                let mut scan = self
                    .state
                    .scan
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let first = scan
                    .as_mut()
                    .and_then(|gate| gate.first.replace(path.to_owned()));
                first.and_then(|first| scan.take().map(|gate| (first, gate)))
            };
            if let Some((first, gate)) = pause {
                let _ = gate.paused.send(first);
                let _ = gate.resume.blocking_recv();
            }
            path.extension()
                .is_some_and(|ext| ext == "fake" || ext == "mock")
        }

        fn unload(&self, data: Box<dyn Any + Send + Sync>) -> PluginUnloadFuture<'_> {
            Box::pin(async move {
                self.state.loader_started.notify_one();
                let _gate = self.state.loader_gate.lock().await;
                drop(data);
                if self.state.broken_unload_display.load(Relaxed) {
                    return Err(LoaderError::WasmInitializationError(Box::new(
                        UnprintableError,
                    )));
                }
                Ok(())
            })
        }

        fn can_unload(&self) -> bool {
            self.can_unload
        }
    }

    /// A server with a plugin folder in which two files contain the same plugin.
    struct FakePlugins {
        _directory: tempfile::TempDir,
        server: Arc<Server>,
        folder: PathBuf,
        state: Arc<FakeState>,
    }

    impl FakePlugins {
        async fn new(can_unload: bool) -> Result<Self, Box<dyn std::error::Error>> {
            let (directory, server) = event_server().await?;
            let folder = directory.path().join("plugins");
            std::fs::create_dir(&folder)?;
            for file in ["example.fake", "copy.fake"] {
                std::fs::write(folder.join(file), "example")?;
            }
            let state = Arc::new(FakeState::default());
            let loader = FakeLoader {
                can_unload,
                state: state.clone(),
            };
            let manager = &server.plugin_manager;
            manager.add_loader(&server, Arc::new(loader)).await;
            Ok(Self {
                _directory: directory,
                server,
                folder,
                state,
            })
        }

        async fn load(&self, name: &str) -> Result<(PathBuf, PluginMetadata), ManagerError> {
            let manager = &self.server.plugin_manager;
            manager
                .load_plugin_file(&self.server, &self.folder, name)
                .await
        }

        fn context(&self, name: &str) -> Result<Arc<Context>, &'static str> {
            self.server
                .plugin_manager
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|plugin| plugin.metadata.name == name)
                .map(|plugin| Arc::clone(&plugin.context))
                .ok_or("missing context")
        }
    }

    #[tokio::test]
    async fn replacing_a_file_does_not_transfer_its_approval_to_an_open_plugin()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let loader: Arc<dyn PluginLoader> = Arc::new(FakeLoader {
            can_unload: true,
            state: Arc::clone(&plugins.state),
        });
        for ext in ["mock", "fake", "gone"] {
            let path = plugins.folder.join(format!("replace.{ext}"));
            std::fs::write(&path, "original")?;
            let result = manager.open_plugin(&loader, &path).await;
            assert!(!plugins.state.outlived_library.load(Relaxed));
            let (mut plugin, signature) = result?;
            assert_eq!(plugin.file_hash.is_some(), ext != "gone");
            std::fs::write(&path, "replacement")?;
            assert!(loader.is_signed(&path));
            assert_eq!(signature.accepts(false).await, ext != "mock");
            assert!(plugin.loader_data.is::<FakeLibrary>());
            assert_eq!(plugin.metadata.permissions, ["probe:access"]);
            let mut cache = cache::PermissionCache::default();
            for (content, approved) in [("original", false), ("replacement", true)] {
                cache.entries.insert(
                    cache::calculate_hash_for_bytes(content.as_bytes()),
                    cache::PermissionCacheEntry {
                        permissions_requested: plugin.metadata.permissions.clone(),
                        approved,
                    },
                );
            }
            let (approved, _) = manager
                .check_permissions_cached(
                    &plugin,
                    &mut Some(cache),
                    &plugins.folder.join("cache.json"),
                    &plugins.server,
                )
                .await;
            assert!(!approved);
            if ext == "gone" {
                plugin.metadata.permissions = vec!["probe:preapproved".into()];
                let mut snapshot = None;
                let (allowed, _) = manager
                    .check_permissions_cached(
                        &plugin,
                        &mut snapshot,
                        &plugins.folder.join("cache.json"),
                        &plugins.server,
                    )
                    .await;
                assert!(allowed && snapshot.is_none());
            }
            drop(plugin);
            assert!(!plugins.state.outlived_library.load(Relaxed));
        }
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn startup_chooses_the_same_file_before_sorting_dependencies()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let loader: Arc<dyn PluginLoader> = Arc::new(FakeLoader {
            can_unload: true,
            state: Arc::clone(&plugins.state),
        });
        let other = plugins.folder.join("other.fake");
        std::fs::write(&other, "other")?;
        for order in [["example.fake", "copy.fake"], ["copy.fake", "example.fake"]] {
            let mut candidates = Vec::new();
            for file in order.into_iter().chain(["other.fake"]) {
                let path = plugins.folder.join(file);
                let (mut candidate, _) = manager.open_plugin(&loader, &path).await?;
                if file == "example.fake" {
                    candidate.metadata.dependencies.push("unavailable".into());
                }
                candidates.push((candidate, path));
            }
            PluginManager::select_startup_files(&mut candidates);
            assert_eq!(candidates.len(), 2);
            assert_eq!(candidates[0].1, plugins.folder.join("copy.fake"));
            assert!(candidates[0].0.metadata.dependencies.is_empty());
            assert_eq!(candidates[1].1, other);
        }
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[test]
    fn plugin_files_are_found_by_name_and_only_in_the_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("plugins");
        std::fs::create_dir_all(folder.join("directory.fake"))?;
        for file in [
            "outside.fake",
            "plugins/example.fake",
            "plugins/two words.fake",
            "plugins/twin.fake",
            "plugins/twin.mock",
            "plugins/off.fake.deactivated",
            "plugins/directory.fake/inner.fake",
            "plugins/notes.txt",
        ] {
            std::fs::write(root.path().join(file), "example")?;
        }
        let loaders: [Arc<dyn PluginLoader>; 1] = [Arc::new(FakeLoader {
            can_unload: true,
            state: Arc::default(),
        })];
        let find = |name: &str| PluginManager::find_plugin_file(&folder, &loaders, name);

        for (name, file) in [
            ("example.fake", "example.fake"),
            ("example", "example.fake"),
            ("two words", "two words.fake"),
            ("twin.mock", "twin.mock"),
        ] {
            assert_eq!(find(name)?, folder.join(file));
        }
        assert!(matches!(find("twin"), Err(ManagerError::AmbiguousFile(_))));

        let outside = root.path().join("outside.fake");
        let inside = folder.join("example.fake");
        for name in [
            "../outside.fake",
            "../outside",
            "../plugins/example.fake",
            "./example.fake",
            "directory.fake",
            "directory.fake/inner.fake",
            "off",
            "off.fake",
            "notes.txt",
            "..",
            "",
            &outside.to_string_lossy(),
            &inside.to_string_lossy(),
        ] {
            assert!(
                matches!(find(name), Err(ManagerError::FileNotFound)),
                "{name:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn activation_during_choice_scan_cannot_offer_both_actions_for_the_same_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let (paused, ready) = tokio::sync::oneshot::channel();
        let (resume, proceed) = tokio::sync::oneshot::channel();
        *plugins
            .state
            .scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ScanPause {
            first: None,
            paused,
            resume: proceed,
        });

        let server = plugins.server.clone();
        let directory = plugins.folder.clone();
        let scan = tokio::spawn(async move {
            server
                .plugin_manager
                .refresh_plugin_choices_in(&server, directory)
                .await;
        });

        // Both copies declare "example". Activate whichever file read_dir returned
        // first while the scan is checking the other one. The command's own later
        // refresh would mask a bad intermediate catalog, so pause before that step.
        let first = tokio::time::timeout(Duration::from_secs(10), ready).await??;
        let loading = manager
            .start_loading_plugin(&plugins.server, &first)
            .await?;
        let metadata = PluginManager::finish_loading(loading).await?;
        resume.send(()).map_err(|()| "scan stopped early")?;
        scan.await?;

        let remaining = if first.ends_with("copy.fake") {
            "example.fake"
        } else {
            "copy.fake"
        };
        assert_eq!(manager.command_choices.names(), [metadata.name]);
        assert_eq!(manager.command_choices.files(), [remaining]);

        manager.unload_plugin("example").await?;
        manager
            .refresh_plugin_choices_in(&plugins.server, plugins.folder.clone())
            .await;
        assert!(manager.command_choices.names().is_empty());
        assert_eq!(
            manager.command_choices.files(),
            ["copy.fake", "example.fake"]
        );
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_unloaded_plugin_loads_again_and_an_active_one_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        // On Windows, native plugins cannot be unloaded and stay in the list.
        for can_unload in [true, false] {
            let plugins = FakePlugins::new(can_unload).await?;
            let manager = &plugins.server.plugin_manager;
            for _ in 0..3 {
                let (path, metadata) = plugins.load("example").await?;
                assert_eq!(path, plugins.folder.join("example.fake"));
                assert_eq!(metadata.name, "example");
                assert!(manager.is_plugin_active("example"));
                manager
                    .refresh_plugin_choices_in(&plugins.server, plugins.folder.clone())
                    .await;
                assert_eq!(manager.command_choices.files(), ["copy.fake"]);

                for file in ["example.fake", "copy.fake"] {
                    assert!(matches!(
                        plugins.load(file).await,
                        Err(ManagerError::AlreadyLoaded(name)) if name == "example"
                    ));
                }
                assert_eq!(manager.loaded_plugins().len(), 1);

                manager.unload_plugin("example").await?;
                assert!(!manager.is_plugin_active("example"));
                assert!(!manager.has_handlers::<ServerCommandEvent>());
                manager
                    .refresh_plugin_choices_in(&plugins.server, plugins.folder.clone())
                    .await;
                assert_eq!(manager.command_choices.files().len(), 2);
            }
            assert!(!plugins.state.outlived_library.load(Relaxed));
            plugins.server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_load_is_reported_and_can_be_repeated()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        plugins.state.load_fails.store(true, Relaxed);
        let error = plugins.load("example.fake").await.err();
        let error = error.ok_or("the failed load was reported as a success")?;
        assert!(error.to_string().ends_with("missing configuration"));
        assert!(manager.loaded_plugins().is_empty());
        assert!(!manager.has_handlers::<ServerCommandEvent>());
        assert!(manager.services.read().await.is_empty());
        assert!(!plugins.state.outlived_library.load(Relaxed));

        plugins.state.load_fails.store(false, Relaxed);
        plugins.load("example.fake").await?;
        assert!(manager.is_plugin_active("example"));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn adding_a_loader_does_not_restart_a_recovered_plugin()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let recovered = plugins.folder.join("example.fake");
        let deleted = plugins.folder.join("deleted.fake");
        manager
            .unloaded_files
            .write()
            .await
            .extend([recovered, deleted]);
        plugins.load("example.fake").await?;
        manager.unload_plugin("example").await?;
        manager
            .add_loader(
                &plugins.server,
                Arc::new(FakeLoader {
                    can_unload: true,
                    state: Arc::clone(&plugins.state),
                }),
            )
            .await;
        assert!(!manager.is_plugin_active("example"));
        assert!(manager.unloaded_files.read().await.is_empty());
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_error_restarts_only_its_plugin_until_it_keeps_failing()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        std::fs::write(plugins.folder.join("shop.fake"), "shop\nexample")?;
        plugins.load("example.fake").await?;
        plugins.load("shop.fake").await?;
        let shop = plugins.context("shop")?;
        let handlers = || {
            let handlers = manager.handlers.load();
            handlers
                .get(ServerCommandEvent::get_name_static())
                .map_or(0, Vec::len)
        };
        assert_eq!(handlers(), 2);
        // A failing cleanup must not keep the plugin from starting again.
        plugins.state.unload_fails.store(true, Relaxed);

        let mut failed = plugins.context("example")?;
        for _ in 0..3 {
            manager.recover_plugin(&failed, "first error").await;
            let restarted = plugins.context("example")?;
            assert!(!Arc::ptr_eq(&failed, &restarted));
            assert!(manager.is_plugin_active("example"));
            assert_eq!(handlers(), 2);
            // A late report about the previous instance must not stop its replacement.
            manager.recover_plugin(&failed, "late error").await;
            assert!(Arc::ptr_eq(&restarted, &plugins.context("example")?));
            failed = restarted;
        }
        manager.recover_plugin(&failed, "last error").await;
        assert!(!manager.is_plugin_active("example"));
        assert_eq!(
            manager.get_plugin_state("example").await,
            Some(PluginState::Failed("last error".into()))
        );
        assert_eq!(handlers(), 1);
        assert!(Arc::ptr_eq(&shop, &plugins.context("shop")?));
        assert!(manager.is_plugin_active("shop"));

        plugins.load("example.fake").await?;
        assert!(manager.is_plugin_active("example"));
        assert!(!plugins.state.outlived_library.load(Relaxed));

        // The settings keep this one off after its first error.
        manager.recover_plugin(&shop, "shop error").await;
        assert!(!manager.is_plugin_active("shop"));
        assert!(manager.is_plugin_active("example"));
        plugins.state.unload_fails.store(false, Relaxed);
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_error_before_activation_or_during_an_unload_leaves_no_instance_behind()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = Arc::new(FakePlugins::new(true).await?);
        let manager = &plugins.server.plugin_manager;
        let gate = plugins.state.gate.lock().await;
        let task_plugins = Arc::clone(&plugins);
        let loading = tokio::spawn(async move { task_plugins.load("example.fake").await });
        while manager.get_plugin_state("example").await.is_none() {
            tokio::task::yield_now().await;
        }
        let failed = plugins.context("example")?;
        let mut recovery = Box::pin(manager.recover_plugin(&failed, "early error"));
        assert!((&mut recovery).now_or_never().is_none());
        drop(gate);
        loading.await??;
        tokio::time::timeout(Duration::from_secs(10), recovery).await?;
        let restarted = plugins.context("example")?;
        assert!(!Arc::ptr_eq(&failed, &restarted));
        assert!(manager.is_plugin_active("example"));

        let gate = plugins.state.gate.lock().await;
        let mut unloading = Box::pin(manager.unload_plugin("example"));
        assert!((&mut unloading).now_or_never().is_none());
        let recovery = manager.recover_plugin(&restarted, "late error");
        tokio::time::timeout(Duration::from_secs(10), recovery).await?;
        drop(gate);
        unloading.await?;
        assert!(manager.get_plugin_state("example").await.is_none());
        assert!(manager.loaded_plugins().is_empty());
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn completion_wakes_single_and_global_waiters_on_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = Arc::new(FakePlugins::new(true).await?);
        let manager = &plugins.server.plugin_manager;
        for fail in [true, false] {
            plugins.state.load_fails.store(fail, Relaxed);
            let gate = plugins.state.gate.lock().await;
            let task_plugins = Arc::clone(&plugins);
            let loading = tokio::spawn(async move { task_plugins.load("example.fake").await });
            tokio::time::timeout(Duration::from_secs(10), async {
                while !manager.has_handlers::<ServerCommandEvent>() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    manager.get_plugin_state("example").await,
                    Some(PluginState::Loading)
                );
                let (one, (), ()) = tokio::join!(
                    manager.wait_for_plugin("example"),
                    manager.wait_for_all_plugins(),
                    async { drop(gate) },
                );
                assert_eq!(one.is_err(), fail);
                assert_eq!(loading.await?.is_err(), fail);
                assert_eq!(manager.is_plugin_active("example"), !fail);
                Ok::<_, Box<dyn std::error::Error>>(())
            })
            .await??;
        }
        manager.unload_plugin("example").await?;
        assert!(manager.get_plugin_state("example").await.is_none());
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_replaced_file_cannot_change_names_while_its_hooks_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(false).await?;
        let manager = &plugins.server.plugin_manager;
        let file = plugins.folder.join("example.fake");
        let gate = plugins.state.gate.lock().await;
        let loading = manager.start_loading_plugin(&plugins.server, &file).await?;
        std::fs::write(&file, "replacement")?;
        assert!(matches!(
            manager.start_loading_plugin(&plugins.server, &file).await,
            Err(ManagerError::Busy(name)) if name == "example"
        ));
        // The second candidate can finish preparation after the first becomes active.
        let replacement = manager.prepare_plugin(&plugins.server, &file).await?;
        drop(gate);
        PluginManager::finish_loading(loading).await?;
        assert!(matches!(
            manager.spawn_plugin_initialization(&plugins.server, &file, replacement).await,
            Err(ManagerError::AlreadyLoaded(name)) if name == "example"
        ));

        let gate = plugins.state.gate.lock().await;
        let task_manager = manager.clone();
        let unloading = tokio::spawn(async move { task_manager.unload_plugin("example").await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while manager.is_plugin_active("example") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(matches!(
            manager.start_loading_plugin(&plugins.server, &file).await,
            Err(ManagerError::Busy(name)) if name == "example"
        ));
        drop(gate);
        unloading.await??;
        // A retained, inactive library no longer reserves its old path.
        assert!(manager.is_plugin_loaded("example"));
        plugins.load("example.fake").await?;
        assert!(manager.is_plugin_active("replacement"));
        manager.unload_plugin("replacement").await?;
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn the_loader_keeps_the_path_reserved_even_after_failed_initialization()
    -> Result<(), Box<dyn std::error::Error>> {
        for fail in [false, true] {
            let plugins = FakePlugins::new(true).await?;
            let manager = &plugins.server.plugin_manager;
            let file = plugins.folder.join("example.fake");
            let original = manager.prepare_plugin(&plugins.server, &file).await?;
            std::fs::write(&file, "replacement")?;
            let replacement = manager.prepare_plugin(&plugins.server, &file).await?;
            // Use the relative startup path and its absolute watcher equivalent.
            let relative = Path::new("./plugins/example.fake");
            let absolute = std::path::absolute(relative)?;
            plugins.state.load_fails.store(fail, Relaxed);
            let gate = plugins.state.loader_gate.lock().await;
            let task = manager
                .spawn_plugin_initialization(&plugins.server, relative, original)
                .await?;
            let task_manager = manager.clone();
            let cleanup = tokio::spawn(async move {
                let load = PluginManager::finish_loading(task).await;
                if fail {
                    assert!(load.is_err());
                    Ok(())
                } else {
                    load?;
                    task_manager.unload_plugin("example").await
                }
            });
            tokio::time::timeout(
                Duration::from_secs(10),
                plugins.state.loader_started.notified(),
            )
            .await?;
            assert!(matches!(
                manager.spawn_plugin_initialization(&plugins.server, &absolute, replacement).await,
                Err(ManagerError::Busy(name)) if name == "example"
            ));
            drop(gate);
            cleanup.await??;
            plugins.state.load_fails.store(false, Relaxed);
            let retry = manager.prepare_plugin(&plugins.server, &file).await?;
            let task = manager
                .spawn_plugin_initialization(&plugins.server, &absolute, retry)
                .await?;
            PluginManager::finish_loading(task).await?;
            manager.unload_plugin("replacement").await?;
            assert!(!plugins.state.outlived_library.load(Relaxed));
            plugins.server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_an_unload_keeps_the_path_until_the_loader_finishes()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        // Embedders can supply a manager other than server.plugin_manager.
        let manager = Arc::new(PluginManager::new(vec![Arc::new(FakeLoader {
            can_unload: true,
            state: plugins.state.clone(),
        })]));
        let file = plugins.folder.join("shop.fake");
        std::fs::write(&file, "shop\nexample")?;
        manager
            .try_load_plugin(&plugins.server, &plugins.folder.join("example.fake"))
            .await?;
        manager.try_load_plugin(&plugins.server, &file).await?;
        let library = manager
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|p| p.metadata.name == "shop")
            .and_then(|p| p.loader_data.as_ref()?.downcast_ref::<FakeLibrary>())
            .map(|library| library.0.clone())
            .ok_or("missing shop library")?;
        let gate = plugins.state.loader_gate.lock().await;
        let task = manager.clone();
        let stopping = tokio::spawn(async move { task.unload_plugin("shop").await });
        tokio::time::timeout(
            Duration::from_secs(10),
            plugins.state.loader_started.notified(),
        )
        .await?;
        stopping.abort();
        assert!(stopping.await.is_err_and(|error| error.is_cancelled()));
        assert!(library.load(Relaxed));
        std::fs::write(&file, "replacement")?;
        assert!(matches!(
            manager.start_loading_plugin(&plugins.server, &file).await,
            Err(ManagerError::Busy(name)) if name == "shop"
        ));
        assert!(matches!(
            manager.unload_plugin("example").await,
            Err(ManagerError::DependencyError(_))
        ));
        drop(gate);
        tokio::time::timeout(Duration::from_secs(10), async {
            while manager.get_plugin_state("shop").await.is_some()
                || manager.command_choices.names() != ["example"]
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(!library.load(Relaxed));
        manager.unload_plugin("example").await?;
        manager.try_load_plugin(&plugins.server, &file).await?;
        assert!(manager.is_plugin_active("replacement"));
        manager.unload_plugin("replacement").await?;
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_rejects_new_and_already_prepared_plugin_loads()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let path = plugins.folder.join("example.fake");
        // A slow load may finish preparing a candidate after shutdown's snapshot.
        let candidate = manager.prepare_plugin(&plugins.server, &path).await?;
        plugins.server.stop();
        manager.shutdown_plugins().await?;

        assert!(matches!(
            manager
                .spawn_plugin_initialization(&plugins.server, &path, candidate)
                .await,
            Err(ManagerError::LoaderError(LoaderError::RuntimeError(_)))
        ));
        assert!(matches!(
            plugins.load("example.fake").await,
            Err(ManagerError::LoaderError(LoaderError::RuntimeError(_)))
        ));
        assert!(manager.get_plugin_state("example").await.is_none());
        assert!(manager.loaded_plugins().is_empty());
        assert!(!manager.has_handlers::<ServerCommandEvent>());
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_rejects_watcher_activation_before_and_after_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, server) = event_server().await?;
        let manager = &server.plugin_manager;
        // Stand in for the catalog watcher without touching the real plugin folder.
        *manager.hot_reload_task.write().await = Some(server.spawn_task(std::future::pending()));
        server.stop();
        let activation = manager.start_watcher(&server).await;
        let enabled = manager.is_hot_reload_enabled();
        manager.shutdown_plugins().await?;
        assert!(activation.is_err());
        assert!(!enabled);
        assert!(manager.start_watcher(&server).await.is_err());
        assert!(!manager.is_hot_reload_enabled());
        assert!(manager.hot_reload_task.read().await.is_none());
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_waits_for_a_detached_consumer_before_stopping_its_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        std::fs::write(plugins.folder.join("shop.fake"), "shop\nexample")?;
        plugins.load("example.fake").await?;
        plugins.load("shop.fake").await?;
        let gate = plugins.state.gate.lock().await;
        let task = manager.clone();
        let stopping = tokio::spawn(async move { task.unload_plugin("shop").await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while manager.is_plugin_active("shop") {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        stopping.abort();
        assert!(stopping.await.is_err_and(|error| error.is_cancelled()));
        plugins.server.stop();
        // A public call from an unload hook cannot wait for itself. The
        // provider remains reserved, so the batch reports that dependency.
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), manager.unload_all_plugins()).await?,
            Err(ManagerError::DependencyError(_))
        ));
        let mut shutdown = Box::pin(manager.shutdown_plugins());
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        assert!(manager.is_plugin_active("example"));
        drop(gate);
        tokio::time::timeout(Duration::from_secs(10), shutdown).await??;
        assert!(manager.loaded_plugins().is_empty());
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_plugin_does_not_load_while_it_is_loading_or_unloading()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = Arc::new(FakePlugins::new(true).await?);
        let manager = &plugins.server.plugin_manager;
        // A load that is not refused would wait for the gate forever.
        tokio::time::timeout(Duration::from_secs(30), async {
            let gate = plugins.state.gate.lock().await;
            let task_plugins = plugins.clone();
            let loading = tokio::spawn(async move { task_plugins.load("example.fake").await });
            while !manager.has_handlers::<ServerCommandEvent>() {
                tokio::task::yield_now().await;
            }
            assert!(matches!(
                plugins.load("copy.fake").await,
                Err(ManagerError::Busy(_))
            ));
            drop(gate);
            loading.await??;

            let gate = plugins.state.gate.lock().await;
            let task_manager = manager.clone();
            let unloading =
                tokio::spawn(async move { task_manager.unload_plugin("example").await });
            while manager.is_plugin_active("example") {
                tokio::task::yield_now().await;
            }
            assert!(matches!(
                plugins.load("example.fake").await,
                Err(ManagerError::Busy(_))
            ));
            drop(gate);
            unloading.await??;

            plugins.load("example.fake").await?;
            assert!(manager.is_plugin_active("example"));
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await??;
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn late_callbacks_cannot_restore_unloaded_registrations()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::command::argument_builder::command;
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let installed = manager.get_loaders().await.len();
        plugins.load("example.fake").await?;
        let old = plugins.context("example")?;
        let loader = || {
            Arc::new(FakeLoader {
                can_unload: true,
                state: Arc::clone(&plugins.state),
            })
        };
        old.register_plugin_loader(loader()).await;
        assert_eq!(manager.get_loaders().await.len(), installed + 1);
        old.unregister_command("plugin");
        let dispatcher = plugins.server.command_dispatcher.load();
        assert!(dispatcher.has_command("plugin"));
        assert!(!dispatcher.is_disabled("plugin"));
        drop(dispatcher);
        old.register_command_with_aliases(
            command("town", ""),
            &["village".to_owned(), "plugin".to_owned()],
            "play",
        );
        assert!(
            !plugins
                .server
                .command_dispatcher
                .load()
                .is_disabled("plugin")
        );
        assert_eq!(
            plugins
                .server
                .command_dispatcher
                .load()
                .primary_command_name("plugin"),
            "plugin"
        );
        assert!(!plugins.server.command_dispatcher.load().is_disabled("town"));
        manager.unload_plugin("example").await?;
        assert_eq!(manager.get_loaders().await.len(), installed);
        old.register_event(
            Arc::new(CommandEdit {
                marker: 'x',
                cancelled: None,
            }),
            EventPriority::Normal,
            true,
        );
        old.register_command(command("town", ""), "play");
        old.register_service("late", Arc::new(ServerCommandEvent::new("late".into())))
            .await;
        assert!(!old.register_plugin_loader(loader()).await);
        assert!(!manager.has_handlers::<ServerCommandEvent>());
        assert!(!manager.services.read().await.contains_key("late"));
        assert_eq!(manager.get_loaders().await.len(), installed);
        assert!(plugins.server.command_dispatcher.load().is_disabled("town"));
        assert!(
            plugins
                .server
                .command_dispatcher
                .load()
                .is_disabled("village")
        );

        plugins.load("example.fake").await?;
        old.unregister_command("plugin");
        assert!(
            !plugins
                .server
                .command_dispatcher
                .load()
                .is_disabled("plugin")
        );
        manager.unload_plugin("example").await?;
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn unloading_keeps_permissions_of_the_server() -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        std::fs::write(plugins.folder.join("server.fake"), "sculith")?;
        let permissions = &plugins.server.permission_manager;
        let manager = &plugins.server.plugin_manager;
        permissions.register_permission(Permission::new(
            "example:reserved",
            "",
            PermissionDefault::Deny,
        ))?;
        for _ in 0..2 {
            plugins.load("example.fake").await?;
            plugins.load("server.fake").await?;
            assert!(permissions.has_registered_permission("example:play"));
            assert!(permissions.has_registered_permission("sculith:play"));

            manager.unload_plugin("example").await?;
            assert!(!permissions.has_registered_permission("example:play"));
            assert!(permissions.has_registered_permission("example:reserved"));
            assert!(manager.services.read().await.contains_key("events"));

            manager.unload_plugin("sculith").await?;
            assert!(!permissions.has_registered_permission("sculith:play"));
            assert!(manager.services.read().await.is_empty());
        }
        assert!(permissions.has_registered_permission("sculith:command.plugin"));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[test]
    fn startup_keeps_unrelated_plugins_when_a_provider_is_missing_or_cyclic() {
        let graph = [
            ("shop".into(), vec!["bank".into()]),
            ("bank".into(), vec!["old-native-api".into()]),
            ("a".into(), vec!["b".into()]),
            ("b".into(), vec!["a".into()]),
            ("chat".into(), vec!["format".into()]),
            ("format".into(), vec![]),
        ];
        let (order, blocked) = PluginManager::startup_order(&graph);
        assert_eq!(order, ["format", "chat"]);
        assert_eq!(blocked.len(), 4);
        assert!(blocked.iter().any(|s| s.contains("old-native-api")));
    }

    #[tokio::test]
    async fn shutdown_releases_the_reservation_when_loader_error_display_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        for hook_error in [false, true] {
            let plugins = FakePlugins::new(true).await?;
            let manager = &plugins.server.plugin_manager;
            plugins.load("example.fake").await?;
            plugins.state.unload_fails.store(hook_error, Relaxed);
            plugins.state.broken_unload_display.store(true, Relaxed);
            let outcome = manager.unload_plugin("example").await;
            assert!(manager.get_plugin_state("example").await.is_none());
            assert!(matches!(outcome, Err(ManagerError::LoaderError(ref error))
                if error.to_string().contains("unprintable loader error")
                    && error.to_string().contains("save failed") == hook_error));
            plugins.server.stop();
            tokio::time::timeout(Duration::from_secs(10), manager.shutdown_plugins()).await??;
            plugins.server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_reports_a_detached_save_failure_only_once()
    -> Result<(), Box<dyn std::error::Error>> {
        for can_unload in [true, false] {
            let plugins = FakePlugins::new(can_unload).await?;
            let manager = &plugins.server.plugin_manager;
            plugins.load("example.fake").await?;
            let gate = plugins.state.gate.lock().await;
            plugins.state.unload_fails.store(true, Relaxed);

            // The watcher owns the request. Cancelling it leaves cleanup running.
            let owner = manager.clone();
            let caller = tokio::spawn(async move { owner.unload_plugin("example").await });
            tokio::time::timeout(Duration::from_secs(10), async {
                while manager.is_plugin_active("example") {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            caller.abort();
            assert!(caller.await.is_err_and(|err| err.is_cancelled()));

            plugins.server.stop();
            let mut shutdown = Box::pin(manager.shutdown_plugins());
            assert!(futures::poll!(shutdown.as_mut()).is_pending());
            drop(gate);
            let outcome = tokio::time::timeout(Duration::from_secs(10), shutdown).await?;
            assert!(matches!(
                outcome,
                Err(ManagerError::LoaderError(LoaderError::RuntimeError(message)))
                    if message.contains("example") && message.contains("save failed")
            ));
            assert!(manager.get_plugin_state("example").await.is_none());
            // An inactive native library can remain resident after its hook completed.
            manager.shutdown_plugins().await?;
            assert!(!plugins.state.outlived_library.load(Relaxed));
            plugins.server.shutdown().await;
        }
        Ok(())
    }
    #[tokio::test]
    async fn shutdown_hook_errors_reach_the_operator_after_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        for can_unload in [false, true] {
            let plugins = FakePlugins::new(can_unload).await?;
            let manager = &plugins.server.plugin_manager;
            plugins.load("example.fake").await?;
            plugins.state.unload_fails.store(true, Relaxed);
            assert!(matches!(
                manager.unload_plugin("example").await,
                Err(ManagerError::LoaderError(LoaderError::RuntimeError(message)))
                    if message.contains("save failed")
            ));
            assert!(!manager.is_plugin_active("example"));
            plugins.state.unload_fails.store(false, Relaxed);
            plugins.load("example.fake").await?;
            manager.unload_plugin("example").await?;
            assert!(!plugins.state.outlived_library.load(Relaxed));
            plugins.server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_provider_blocks_load_and_invalid_replacement_keeps_the_previous_instance()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugins = FakePlugins::new(true).await?;
        let manager = &plugins.server.plugin_manager;
        let file = plugins.folder.join("shop.fake");
        std::fs::write(&file, "shop\nexample")?;
        plugins.state.load_fails.store(true, Relaxed);
        assert!(plugins.load("example.fake").await.is_err());
        plugins.state.load_fails.store(false, Relaxed);
        assert!(matches!(
            plugins.load("shop.fake").await,
            Err(ManagerError::DependencyError(_))
        ));
        assert!(!manager.is_plugin_active("shop"));
        assert!(manager.get_plugin_state("shop").await.is_none());

        plugins.load("example.fake").await?;
        plugins.load("shop.fake").await?;
        std::fs::write(&file, "shop\nmissing")?;
        assert!(matches!(
            manager.reload_wasm(&plugins.server, &file).await,
            Err(ManagerError::DependencyError(_))
        ));
        assert!(manager.is_plugin_active("shop"));
        assert!(matches!(
            manager.unload_plugin("example").await,
            Err(ManagerError::DependencyError(_))
        ));
        manager.unload_all_plugins().await?;
        assert!(manager.active_plugins().is_empty());
        assert!(!plugins.state.outlived_library.load(Relaxed));
        plugins.server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_provider_stays_available_through_consumer_load_and_unload()
    -> Result<(), Box<dyn std::error::Error>> {
        for can_unload in [true, false] {
            let plugins = FakePlugins::new(can_unload).await?;
            let manager = &plugins.server.plugin_manager;
            let file = plugins.folder.join("shop.fake");
            std::fs::write(&file, "shop\nexample")?;
            plugins.load("example.fake").await?;
            tokio::time::timeout(Duration::from_secs(10), async {
                let gate = plugins.state.gate.lock().await;
                let loading = manager.start_loading_plugin(&plugins.server, &file).await?;
                assert!(matches!(
                    manager.unload_plugin("example").await,
                    Err(ManagerError::DependencyError(_))
                ));
                drop(gate);
                loading.await??;

                let gate = plugins.state.gate.lock().await;
                let task = manager.clone();
                let stopping = tokio::spawn(async move { task.unload_plugin("shop").await });
                while manager.is_plugin_active("shop") {
                    tokio::task::yield_now().await;
                }
                assert!(matches!(
                    manager.unload_plugin("example").await,
                    Err(ManagerError::DependencyError(_))
                ));
                drop(gate);
                stopping.await??;
                // An inactive Windows library is not a running consumer.
                manager.unload_plugin("example").await?;
                assert!(manager.active_plugins().is_empty());
                Ok::<_, Box<dyn std::error::Error>>(())
            })
            .await??;
            assert!(!plugins.state.outlived_library.load(Relaxed));
            plugins.server.shutdown().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn topological_sort() {
        let plugins = vec![
            ("A".to_string(), vec!["B".to_string()]),
            ("B".to_string(), vec!["C".to_string()]),
            ("C".to_string(), vec![]),
        ];
        let (sorted, blocked) = PluginManager::startup_order(&plugins);
        assert!(blocked.is_empty());
        assert_eq!(sorted, vec!["C", "B", "A"]);

        let plugins_complex = vec![
            ("A".to_string(), vec!["B".to_string(), "C".to_string()]),
            ("B".to_string(), vec!["D".to_string()]),
            ("C".to_string(), vec!["D".to_string()]),
            ("D".to_string(), vec![]),
        ];
        let (sorted, blocked) = PluginManager::startup_order(&plugins_complex);
        assert!(blocked.is_empty());
        // Multiple valid sorts possible, but D must be before B and C, and B, C must be before A.
        assert_eq!(sorted[0], "D");
        assert!(sorted[1] == "B" || sorted[1] == "C");
        assert!(sorted[2] == "B" || sorted[2] == "C");
        assert_eq!(sorted[3], "A");

        let plugins_circular = vec![
            ("A".to_string(), vec!["B".to_string()]),
            ("B".to_string(), vec!["A".to_string()]),
        ];
        let (sorted, blocked) = PluginManager::startup_order(&plugins_circular);
        assert!(sorted.is_empty());
        assert_eq!(blocked.len(), 2);

        let plugins_missing = vec![("A".to_string(), vec!["B".to_string()])];
        let (sorted, blocked) = PluginManager::startup_order(&plugins_missing);
        assert!(sorted.is_empty());
        assert_eq!(blocked.len(), 1);
    }
}

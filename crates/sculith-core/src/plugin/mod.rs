use futures::future::join_all;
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
    sync::{Arc, RwLock as SyncRwLock, RwLockReadGuard, atomic::AtomicBool},
    thread::ThreadId,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::{Notify, RwLock},
    task::JoinHandle,
};
use tracing::{debug, error, info, warn};

pub mod api;
pub mod cache;
mod hot_reload;
pub mod loader;
/// Constants for plugin permissions.
///
/// Plugins can request these permissions in their metadata to access specific
/// host features.
pub mod permissions;

use crate::{
    LOGGER_IMPL,
    net::{bedrock::BedrockVersions, java::JavaVersions},
    server::Server,
};
pub use api::*;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Bump this whenever the public plugin API or any shared type layout changes in a way
/// that makes old binary plugins incompatible.
pub const PLUGIN_API_VERSION: u32 = 69;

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

    /// Unload all loaded plugins
    pub async fn unload_all_plugins(&self) -> Result<(), ManagerError> {
        let plugin_names: Vec<String> = {
            let plugins = self
                .plugins
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            plugins
                .iter()
                .filter(|p| p.is_active)
                .map(|p| p.metadata.name.clone())
                .collect()
        };

        // A provider is active before any consumer is inserted.
        let mut last_server = None;
        for name in plugin_names.into_iter().rev() {
            if let Err(e) = self.unload_instance(&name, &mut last_server).await {
                error!("Failed to unload plugin {name}: {e}");
            }
        }

        if let Some(server) = last_server {
            self.refresh_plugin_choices(&server).await;
        }
        Ok(())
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
        self.watch_catalog(server).await?;
        self.set_hot_reload_enabled(true);
        Ok(())
    }

    /// Catalog updates are independent of opt-in Wasm hot reloading.
    pub(crate) async fn watch_catalog(
        self: &Arc<Self>,
        server: &Arc<Server>,
    ) -> Result<(), ManagerError> {
        let mut task_slot = self.hot_reload_task.write().await;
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
        let mut task_lock = self.hot_reload_task.write().await;
        if let Some(handle) = task_lock.take() {
            handle.abort();
        }
        self.set_hot_reload_enabled(false);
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
        {
            let name = candidate.metadata.name.clone();
            // A plugin has one of these states from the start of its load to the end of its unload.
            if matches!(
                states.get(&name),
                Some(PluginState::Loading | PluginState::Loaded)
            ) {
                return Err(if self.is_plugin_active(&name) {
                    ManagerError::AlreadyLoaded(name)
                } else {
                    ManagerError::Busy(name)
                });
            }
            self.check_dependencies(&candidate.metadata)?;
            states.insert(name, PluginState::Loading);
        };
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
            match instance.on_load(context.clone()).await {
                Ok(()) => {
                    // Only successful initialization retires a pending retry. A later loader
                    // registration must not restart a plugin after an explicit unload.
                    self_ref_clone
                        .unloaded_files
                        .write()
                        .await
                        .retain(|queued| !hot_reload::same_plugin_path(queued, &loaded_path));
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
                    self_ref_clone.unregister_plugin(&context).await;
                    if let Err(reason) = instance.on_unload(context).await {
                        warn!("Cleanup for {plugin_name} after failed initialization also failed ({reason})");
                    }
                    // Its code is gone once the loader data is unloaded.
                    drop(instance);

                    let failed_plugin = {
                        let mut plugins = self_ref_clone
                            .plugins
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        plugins
                            .iter()
                            .position(|p| p.metadata.name == plugin_name)
                            .map(|index| plugins.remove(index))
                    };

                    // Try to unload the plugin data
                    if let Some(data) = failed_plugin.and_then(|p| p.loader_data) {
                        loader_clone.unload(data).await.ok();
                    }

                    self_ref_clone
                        .plugin_states
                        .write()
                        .await
                        .insert(plugin_name.clone(), PluginState::Failed(error_msg.clone()));
                    state_notify.notify_waiters();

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
        let path = Path::new(PLUGIN_DIR);

        if !path.exists() {
            std::fs::create_dir(path)?;
            return Ok(std::time::Duration::ZERO);
        }

        let cache_path = path.join("permission_cache.json");
        let mut cache = cache::PermissionCache::load(&cache_path).await;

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
                    .check_permissions_cached(&path, &candidate, &mut cache, &cache_path, server)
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
        path: &Path,
        candidate: &PreparedPlugin,
        cache: &mut cache::PermissionCache,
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

        let effective_permissions: Vec<String> = metadata
            .permissions
            .iter()
            .filter(|p| !is_blocked(p))
            .cloned()
            .collect();

        // If all requested permissions are pre-allowed, grant without prompting
        if !effective_permissions.iter().any(|p| !is_pre_allowed(p)) {
            return (true, std::time::Duration::ZERO);
        }

        let hash = match &candidate.file_hash {
            Some(hash) => hash.clone(),
            None => match cache::calculate_hash(path).await {
                Ok(hash) => hash,
                Err(error) => {
                    error!("Cannot check cached permissions for {path:?}: {error}");
                    return (false, std::time::Duration::ZERO);
                }
            },
        };

        if let Some(entry) = cache.entries.get(&hash)
            && entry.permissions_requested == metadata.permissions
        {
            info!(
                "Found cached permission decision for plugin \"{}\" (approved: {})",
                metadata.name, entry.approved
            );
            return (entry.approved, std::time::Duration::ZERO);
        }

        if !plugin_config.ask_permission_confirmation {
            info!(
                "Auto-approving permissions for plugin \"{}\" (ask_permission_confirmation is disabled)",
                metadata.name
            );
            cache.entries.insert(
                hash,
                cache::PermissionCacheEntry {
                    permissions_requested: metadata.permissions.clone(),
                    approved: true,
                },
            );
            let _ = cache.save(cache_path).await;
            return (true, std::time::Duration::ZERO);
        }

        let (allowed, wait_time, cacheable) = self.ask_permission_confirmation(metadata);
        if cacheable {
            cache.entries.insert(
                hash,
                cache::PermissionCacheEntry {
                    permissions_requested: metadata.permissions.clone(),
                    approved: allowed,
                },
            );
            let _ = cache.save(cache_path).await;
        }
        (allowed, wait_time)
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
                // Other loaders keep their existing signature policy and ABI.
                let loader = loader.clone();
                let path = path.to_owned();
                let check = SignatureCheck::Deferred(Box::new(move || loader.is_signed(&path)));
                (data, None, check)
            }
        };
        Ok((
            PreparedPlugin {
                instance,
                metadata,
                loader_data,
                loader: loader.clone(),
                file_hash,
            },
            signature,
        ))
    }

    async fn prepare_plugin(
        self: &Arc<Self>,
        server: &Arc<Server>,
        path: &Path,
    ) -> Result<PreparedPlugin, ManagerError> {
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
                let mut cache = cache::PermissionCache::load(&cache_path).await;

                let (allowed, _) = self
                    .check_permissions_cached(path, &candidate, &mut cache, &cache_path, server)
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

    pub(crate) async fn refresh_plugin_choices(&self, server: &Arc<Server>) {
        self.refresh_plugin_choices_in(server, PathBuf::from(PLUGIN_DIR))
            .await;
    }

    async fn refresh_plugin_choices_in(&self, server: &Arc<Server>, directory: PathBuf) {
        // Serialize scans, but never call command observers under a manager lock.
        let scan = self.choice_scan.lock().await;
        let loaders = self.get_loaders().await;
        let manager = Arc::clone(&server.plugin_manager);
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
        let mut server = None;
        let result = self.unload_instance(name, &mut server).await;
        if let Some(server) = server {
            self.refresh_plugin_choices(&server).await;
        }
        result
    }

    async fn unload_instance(
        &self,
        name: &str,
        last_server: &mut Option<Arc<Server>>,
    ) -> Result<(), ManagerError> {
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

        *last_server = Some(Arc::clone(&context.server));
        self.unregister_plugin(&context).await;
        // A failed shutdown hook may mean that plugin data was not saved.
        // Finish releasing the library and name before reporting the failure.
        let hook_error = if let Some(instance) = instance {
            instance.on_unload(context.clone()).await.err()
        } else {
            None
        };

        let mut result = Ok(());
        if loader.can_unload() {
            let removed = {
                let mut plugins = self
                    .plugins
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                plugins
                    .iter()
                    .position(|p| Arc::ptr_eq(&p.context, &context))
                    .map(|index| plugins.remove(index))
            };
            if let Some(data) = removed.and_then(|p| p.loader_data) {
                result = loader.unload(data).await;
            }
        }

        // Remove from plugin states
        self.plugin_states.write().await.remove(name);
        if let Some(message) = hook_error {
            let detail = format!("Plugin {name} stopped, but on_unload failed ({message})");
            let message = match result {
                Ok(()) => detail,
                Err(error) => format!("{detail} and the loader failed ({error})"),
            };
            return Err(LoaderError::RuntimeError(message).into());
        }
        Ok(result?)
    }

    /// Removes what a plugin has registered through its context.
    async fn unregister_plugin(&self, context: &Context) {
        let name = &context.get_metadata().name;
        context.unregister_permissions();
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

    fn wait_for_handlers(server: &Server, callbacks: impl Future<Output = ()>) {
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
        AdvancedConfiguration, BasicConfiguration, TelemetryConfig, world::WorldPreset,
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
        load_fails: AtomicBool,
        unload_fails: AtomicBool,
        outlived_library: AtomicBool,
    }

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
                    permissions: Vec::new(),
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
                drop(data);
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
        let path = plugins.folder.join("replace.mock");
        std::fs::write(&path, "original")?;
        let (mut plugin, signature) = manager.open_plugin(&loader, &path).await?;
        std::fs::write(&path, "replacement")?;
        assert!(loader.is_signed(&path));
        assert!(!signature.accepts(false).await);
        assert!(plugin.loader_data.is::<FakeLibrary>());
        plugin.metadata.permissions.push("probe:access".to_owned());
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
                &path,
                &plugin,
                &mut cache,
                &plugins.folder.join("cache.json"),
                &plugins.server,
            )
            .await;
        assert!(!approved);
        drop(plugin);
        assert!(!plugins.state.outlived_library.load(Relaxed));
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
        let old = manager
            .plugins
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|p| p.metadata.name == "example")
            .map(|p| Arc::clone(&p.context))
            .ok_or("missing context")?;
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

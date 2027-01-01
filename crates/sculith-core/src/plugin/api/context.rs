use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use crate::{LoggerOption, plugin::PluginMetadata, plugin_log};
use sculith_util::arc_cell::ArcCell;
use sculith_util::{
    PermissionLvl,
    permission::{Permission, PermissionManager},
};
use tracing::Level;

use crate::{
    entity::player::Player,
    plugin::{
        DynEventHandler, EventHandler, HandlerMap, PacketEvent, PacketNames, PluginManager,
        TypedEventHandler, packets::PacketEventHandler,
    },
    server::{Server, recipe::DynamicRecipe},
};

use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt};

use super::{EventPriority, Payload};

#[derive(Default)]
struct Registrations {
    permission_nodes: Vec<String>,
    active: bool,
    pending: Vec<DynamicRecipe>,
}

/// The `Context` struct represents the context of a plugin, containing metadata,
/// a server reference, and event handlers.
///
/// # Fields
/// - `metadata`: Metadata of the plugin.
/// - `server`: A reference to the server on which the plugin operates.
/// - `handlers`: A map of event handlers, wrapped in `ArcCell` for lock-free read access across threads.
#[repr(C)]
pub struct Context {
    metadata: PluginMetadata,
    pub server: Arc<Server>,
    pub handlers: Arc<ArcCell<HandlerMap>>,
    pub plugin_manager: Arc<PluginManager>,
    pub permission_manager: Arc<PermissionManager>,
    pub logger: Arc<OnceLock<LoggerOption>>,
    /// A late registration cannot race cleanup or enter a replacement instance.
    registrations: Mutex<Option<Registrations>>,
}
impl Context {
    /// Creates a new instance of `Context`.
    ///
    /// # Arguments
    /// - `metadata`: The metadata of the plugin.
    /// - `server`: A reference to the server.
    /// - `handlers`: A collection containing the event handlers.
    ///
    /// # Returns
    /// A new instance of `Context`.
    #[must_use]
    pub fn new(
        metadata: PluginMetadata,
        server: Arc<Server>,
        handlers: Arc<ArcCell<HandlerMap>>,
        plugin_manager: Arc<PluginManager>,
        logger: Arc<OnceLock<LoggerOption>>,
    ) -> Self {
        let permission_manager = server.permission_manager.clone();
        Self {
            metadata,
            server,
            handlers,
            plugin_manager,
            permission_manager,
            logger,
            registrations: Mutex::new(Some(Registrations::default())),
        }
    }

    #[must_use]
    pub const fn get_metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    /// Retrieves the data folder path for the plugin, creating it if it does not exist.
    ///
    /// # Returns
    /// A string representing the path to the data folder.
    #[must_use]
    pub fn get_data_folder(&self) -> PathBuf {
        let path = Path::new("plugins").join("data").join(&self.metadata.name);
        if !path.exists() {
            let _ = fs::create_dir_all(&path);
        }
        path
    }

    /// Asynchronously retrieves a player by their name.
    ///
    /// # Arguments
    /// - `player_name`: The name of the player to retrieve.
    ///
    /// # Returns
    /// An optional reference to the player if found, or `None` if not.
    #[must_use]
    pub fn get_player_by_name(&self, player_name: &str) -> Option<Arc<Player>> {
        self.server.get_player_by_name(player_name)
    }

    /// Registers a service with the plugin context.
    ///
    /// This method allows you to associate a service instance with a given name,
    /// making it available for retrieval by plugins or other components.
    /// The service must be wrapped in an `Arc` and implement `Payload`.
    ///
    /// # Arguments
    ///
    /// * `name` - The unique name to register the service under.
    /// * `service` - The service instance to register, wrapped in an `Arc`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// context.register_service("my_service", Arc::new(MyService::new())).await;
    /// ```
    pub async fn register_service<N: Into<String>, T: Payload + 'static>(
        &self,
        name: N,
        service: Arc<T>,
    ) {
        let name = name.into();
        let mut services = self.plugin_manager.services.write().await;
        if self.is_closing() {
            return;
        }
        let previous = services.insert(
            name,
            crate::plugin::PluginService {
                owner: self.metadata.name.clone(),
                value: service,
            },
        );
        drop(services);
        drop(previous);
    }

    /// Retrieves a registered service by name and type.
    ///
    /// This method attempts to fetch a service previously registered under the given name,
    /// and downcasts it to the requested type using name-based type checking.
    /// Returns `Some(Arc<T>)` if the service exists and the type matches, or `None` otherwise.
    ///
    /// This method is safe to use across compilation boundaries as it uses string-based
    /// type identification instead of `TypeId`.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the service to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<T>>` containing the service if found and type matches, or `None`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// if let Some(service) = context.get_service::<MyService>("my_service").await {
    ///     // Use the service
    /// }
    /// ```
    pub async fn get_service<T: Payload + 'static>(&self, name: &str) -> Option<Arc<T>> {
        let services = self.plugin_manager.services.read().await;
        let service = services.get(name)?.value.clone();
        drop(services);
        <dyn Payload>::downcast_arc::<T>(service)
    }

    /// Registers a new command to the server with a specified permission level.
    ///
    /// # Arguments
    /// - `node`: The command node to register.
    /// - `permission`: The permission level required to execute the command.
    pub fn register_command<P: Into<String>>(
        &self,
        node: impl Into<crate::command::node::detached::CommandDetachedNode>,
        permission: P,
    ) {
        self.register_command_with_aliases(node, &[], permission);
    }

    /// Registers a new command with aliases to the server with a specified permission level.
    pub fn register_command_with_aliases<P: Into<String>>(
        &self,
        node: impl Into<crate::command::node::detached::CommandDetachedNode>,
        aliases: &[String],
        permission: P,
    ) {
        let permission = permission.into();

        let full_permission_node = if permission.contains(':') {
            permission
        } else {
            format!("{}:{permission}", self.metadata.name)
        };

        let mut node = node.into();
        node.meta.source = Some(self.metadata.name.clone());
        node.owned
            .requirements
            .0
            .push(crate::command::node::Requirement(Arc::new(move |source| {
                source.has_permission(&full_permission_node)
            })));

        self.edit_commands(|dispatcher| {
            // Merging into a different command retains its requirements and owner.
            let name = node.meta.literal.to_ascii_lowercase();
            if let Some(id) = dispatcher.tree.get(&name)
                && dispatcher.tree[id].meta.source.as_ref() != Some(&self.metadata.name)
            {
                tracing::warn!(plugin = %self.metadata.name, command = %name, "Command already registered");
                return;
            }
            let available: Vec<_> = aliases.iter().filter(|alias| {
                let key = alias.to_ascii_lowercase();
                if key == name || (dispatcher.has_command(&key) && dispatcher.primary_command_name(&key) != name) {
                    tracing::warn!(plugin = %self.metadata.name, command = %name, alias = %key, "Skipping conflicting alias");
                    return false;
                }
                true
            }).collect();
            dispatcher.register_with_aliases(node.clone(), &available);
        });
    }

    /// Unregisters a command from the server.
    ///
    /// # Arguments
    /// - `name`: The name of the command to unregister.
    pub fn unregister_command(&self, name: &str) {
        self.edit_commands(|dispatcher| {
            dispatcher.deactivate_command_from_source(&self.metadata.name, name);
        });
    }

    fn edit_commands(&self, mut edit: impl FnMut(&mut crate::command::CommandDispatcher)) {
        self.server.command_dispatcher.rcu(|current| {
            // Cleanup replaces the dispatcher, so a racing writer retries here.
            if self.is_closing() {
                return Arc::clone(current);
            }
            let mut dispatcher = (**current).clone();
            edit(&mut dispatcher);
            Arc::new(dispatcher)
        });
        if !self.is_closing() {
            self.reload_commands_for_everyone();
        }
    }

    pub(crate) fn unregister_commands(&self) {
        let source = self.metadata.name.clone();
        self.server.command_dispatcher.rcu(|dispatcher| {
            let mut new_dispatcher = (**dispatcher).clone();
            new_dispatcher.deactivate_commands_from_source(&source);
            Arc::new(new_dispatcher)
        });

        self.reload_commands_for_everyone();
    }

    /// Reloads (resends) all commands for all currently online players.
    pub fn reload_commands_for_everyone(&self) {
        for world in self.server.worlds.load().iter() {
            for player in world.players.load().iter() {
                self.reload_commands_for(player);
            }
        }
    }

    /// Reloads (resends) all commands for a particular player on the server.
    ///
    /// # Arguments
    /// - `player`: The player for which the commands will be reloaded.
    pub fn reload_commands_for(&self, player: &Arc<Player>) {
        self.server.send_player_commands(player);
    }

    /// Register a permission for this plugin
    pub fn register_permission(&self, permission: Permission) -> Result<(), String> {
        // Ensure the permission has the correct namespace
        if !permission
            .node
            .starts_with(&format!("{}:", self.metadata.name))
        {
            return Err(format!(
                "Permission {} must use the plugin's namespace ({})",
                permission.node, self.metadata.name
            ));
        }

        let mut registrations = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(current) = registrations.as_mut() else {
            return Err("Plugin is unloading".to_owned());
        };
        let node = permission.node.clone();
        self.permission_manager.register_permission(permission)?;
        current.permission_nodes.push(node);
        Ok(())
    }

    /// Register a recipe for this instance. It survives data pack reloads and
    /// is removed even when the load hook fails partway through.
    pub fn register_recipe(&self, recipe: DynamicRecipe) -> Result<(), String> {
        let mut registrations = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(current) = registrations.as_mut() else {
            return Err("Plugin is unloading".to_owned());
        };
        if current.active {
            self.server
                .recipe_manager
                .register_plugin_recipes(&self.metadata.name, [recipe]);
        } else {
            current.pending.push(recipe);
        }
        Ok(())
    }

    /// Commit recipes as a batch only once the load hook has succeeded.
    pub(in crate::plugin) fn activate_recipes(&self) {
        let mut guard = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(registrations) = guard.as_mut() {
            if !registrations.pending.is_empty() {
                self.server.recipe_manager.register_plugin_recipes(
                    &self.metadata.name,
                    std::mem::take(&mut registrations.pending),
                );
            }
            registrations.active = true;
        }
    }

    pub(in crate::plugin) fn is_closing(&self) -> bool {
        self.registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    pub(in crate::plugin) fn unregister_resources(&self) {
        let Some(current) = self
            .registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        if current.active {
            self.server
                .recipe_manager
                .remove_plugin_recipes(&self.metadata.name);
        }
        for node in current.permission_nodes {
            self.permission_manager
                .registry
                .unregister_permission(&node);
        }
    }

    /// Apply runtime overrides, login roles, and registered defaults without
    /// recursively dispatching another permission-check event.
    #[must_use]
    pub fn player_has_permission(&self, player_uuid: &uuid::Uuid, permission: &str) -> bool {
        // A disconnected player has no live operator level.
        let player_op_level = self
            .server
            .get_player_by_uuid(*player_uuid)
            .map_or(PermissionLvl::Zero, |player| player.permission_lvl.load());

        self.server
            .login_permission(player_uuid, permission, player_op_level)
    }

    /// Registers an event handler for a specific event type.
    ///
    /// # Type Parameters
    /// - `E`: The event type that the handler will respond to.
    /// - `H`: The type of the event handler.
    ///
    /// # Arguments
    /// - `handler`: A reference to the event handler.
    /// - `priority`: The priority of the event handler.
    /// - `blocking`: A boolean indicating whether the handler is blocking.
    ///
    /// # Constraints
    /// The handler must implement the `EventHandler<E>` trait.
    pub fn register_event<E: Payload + 'static, H>(
        &self,
        handler: Arc<H>,
        priority: EventPriority,
        blocking: bool,
    ) where
        H: EventHandler<E> + 'static,
    {
        let handler = self.typed_handler(handler, priority, blocking);
        self.add_handler(E::get_name_static(), &(Arc::new(handler) as _));
    }

    /// Registers a handler that only needs some packet types. The server builds
    /// no event for other packets and does not hold them back for the plugin.
    ///
    /// # Errors
    /// Returns the first name that no packet of this direction has.
    pub fn register_packet_event<E: PacketEvent + 'static, H>(
        &self,
        handler: Arc<H>,
        priority: EventPriority,
        blocking: bool,
        packets: &PacketNames,
    ) -> Result<(), String>
    where
        H: EventHandler<E> + 'static,
    {
        let handler = self.typed_handler(handler, priority, blocking);
        let handler = PacketEventHandler::new(handler, packets)?;
        self.add_handler(E::get_name_static(), &(Arc::new(handler) as _));
        Ok(())
    }

    fn typed_handler<E, H>(
        &self,
        handler: Arc<H>,
        priority: EventPriority,
        blocking: bool,
    ) -> TypedEventHandler<E, H>
    where
        E: Payload + 'static,
        H: EventHandler<E>,
    {
        TypedEventHandler {
            handler,
            priority,
            blocking,
            source: Some(self.metadata.name.clone()),
            _phantom: std::marker::PhantomData,
        }
    }

    fn add_handler(&self, event: &'static str, handler: &Arc<dyn DynEventHandler>) {
        self.handlers.rcu(|handlers| {
            if self.is_closing() {
                return Arc::clone(handlers);
            }
            let mut new_handlers = (**handlers).clone();
            new_handlers.entry(event).or_default().push(handler.clone());
            Arc::new(new_handlers)
        });
    }

    /// Registers a custom plugin loader that can load additional plugin types.
    ///
    /// This method allows plugins to extend the server with support for loading
    /// plugins in different formats (e.g., Lua, JavaScript, Python). When a new
    /// loader is registered, the plugin manager will automatically attempt to load
    /// any previously unloadable files in the plugins directory with this new loader.
    ///
    /// # Arguments
    /// - `loader`: The custom plugin loader implementation to register.
    ///
    /// # Returns
    /// `true` if new plugins were loaded as a result of registering this loader, `false` otherwise.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Create and register a custom Lua plugin loader
    /// let lua_loader = Arc::new(LuaPluginLoader::new());
    /// context.register_plugin_loader(lua_loader).await;
    /// ```
    pub async fn register_plugin_loader(
        &self,
        loader: Arc<dyn crate::plugin::loader::PluginLoader>,
    ) -> bool {
        let before_count = self.plugin_manager.active_plugins().len();
        if !self
            .plugin_manager
            .add_loader_for(&self.server, Some(self), loader)
            .await
        {
            return false;
        }
        let after_count = self.plugin_manager.active_plugins().len();

        // Return true if any new plugins were loaded
        after_count > before_count
    }

    /// Initializes logging via the tracing crate for the plugin.
    pub fn init_log(&self) {
        if let Some(Some((_logger_impl, level, config))) = self.logger.get() {
            let fmt_layer = fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(config.color)
                .with_ansi_sanitization(false)
                .with_target(config.target)
                .with_thread_names(config.threads)
                .with_thread_ids(config.thread_ids);

            if config.timestamp {
                let fmt_layer = fmt_layer.with_timer(fmt::time::UtcTime::new(
                    time::macros::format_description!(
                        "[year]-[month]-[day] [hour]:[minute]:[second]"
                    ),
                ));
                let _ = tracing_subscriber::registry()
                    .with(*level)
                    .with(fmt_layer)
                    .try_init();
            } else {
                let fmt_layer = fmt_layer.without_time();
                let _ = tracing_subscriber::registry()
                    .with(*level)
                    .with(fmt_layer)
                    .try_init();
            }
        }
    }

    pub fn log(&self, message: impl std::fmt::Display) {
        let level = if let Some(Some((_, level, _))) = self.logger.get() {
            level.into_level().unwrap_or(Level::INFO)
        } else {
            Level::INFO
        };
        plugin_log!(level, &self.metadata.name, "{}", message);
    }
}

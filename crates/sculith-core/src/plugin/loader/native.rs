use std::{
    any::Any,
    sync::{Arc, LazyLock},
};

use libloading::Library;
use sculith_command::{
    argument_types::resource::{DYNAMIC_DAMAGE_TYPE_NAMES, DYNAMIC_DAMAGE_TYPE_RESOLVER},
    node::detached::NEXT_DETACHED_NODE_ID,
};
use sculith_data::item_stack::ITEM_STACK_ID_GEN;
use sculith_util::{host_static::HostBinding, translation::TRANSLATIONS};
use sculith_world::generation::structure::{
    structures::jigsaw::DYNAMIC_POOLS,
    template::{self, processor::DYNAMIC_PROCESSORS},
};

use crate::{
    SERVER_EXIT_CODE, SERVER_IS_STOPPING, SHOULD_STOP, STOP_INTERRUPT,
    command::BROADCAST_CONSOLE_TO_OPS,
    entity::{
        CURRENT_ID,
        player::{respawn::RESPAWN_PITCHES, world_transfer::ON_SIMULATION_THREAD},
    },
    net::{
        bedrock::{chunk_delivery::TERRAIN_LOADS, rejoin_respawn},
        lifecycle::VIEWER_CHANGES,
    },
    plugin::{
        PLUGIN_API_VERSION,
        loader::{PluginLoadFuture, PluginUnloadFuture},
    },
    server::tick_observation::RUNNING_SERVERS,
    world::{
        scoreboard::{LIVE_SCOREBOARD_TEAMS, holder_completions},
        ticking_area_completions,
    },
};

use super::{LoaderError, Path, Plugin, PluginLoader, PluginMetadata};

type HostState = &'static [&'static dyn HostBinding];

/// The statics that native plugins use the server's copy of.
///
/// A plugin finds them by their position, so changing this list changes the plugin API version.
static HOST_STATE: HostState = &[
    &SHOULD_STOP,
    &STOP_INTERRUPT,
    &SERVER_IS_STOPPING,
    &SERVER_EXIT_CODE,
    &BROADCAST_CONSOLE_TO_OPS,
    &CURRENT_ID,
    &ITEM_STACK_ID_GEN,
    &RESPAWN_PITCHES,
    &ON_SIMULATION_THREAD,
    &VIEWER_CHANGES,
    &rejoin_respawn::PENDING,
    &TERRAIN_LOADS,
    &RUNNING_SERVERS,
    &LIVE_SCOREBOARD_TEAMS,
    &holder_completions::SUBSCRIPTIONS,
    &ticking_area_completions::SUBSCRIPTIONS,
    &NEXT_DETACHED_NODE_ID,
    &DYNAMIC_DAMAGE_TYPE_RESOLVER,
    &DYNAMIC_DAMAGE_TYPE_NAMES,
    &DYNAMIC_POOLS,
    &DYNAMIC_PROCESSORS,
    &template::GLOBAL_CACHE,
    &TRANSLATIONS,
];

/// Connects a native plugin to the state of the server that loads it.
///
/// Every plugin exports this through the copy of the engine it links.
///
/// # Safety
/// `host` must be the [`HOST_STATE`] of a copy of the engine that has the same API version, was
/// built by the same compiler and stays loaded.
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn sculith_bind_host(host: HostState) {
    for (own, host) in HOST_STATE.iter().zip(host) {
        // SAFETY: the caller vouches that both lists hold the same statics.
        unsafe { own.bind(host.address()) };
    }
}

pub struct NativePluginLoader;

impl PluginLoader for NativePluginLoader {
    fn load<'a>(&'a self, path: &'a Path) -> PluginLoadFuture<'a> {
        Box::pin(async {
            let path = path.to_owned();

            // SAFETY: Loading dynamic library from path configured by server administrator.
            let library = unsafe { Library::new(&path) }
                .map_err(|e| LoaderError::LibraryLoad(e.to_string()))?;

            // Ensure this plugin was built against a compatible Sculith native plugin API.
            // SAFETY: Both version markers are exported `u32` constants in the native plugin ABI.
            let plugin_api_version = unsafe {
                match library
                    .get::<*const u32>(b"SCULITH_API_VERSION")
                    .or_else(|_| library.get::<*const u32>(b"PUMPKIN_API_VERSION"))
                {
                    Ok(symbol) => **symbol,
                    Err(_) => return Err(LoaderError::ApiVersionMissing),
                }
            };

            if plugin_api_version != PLUGIN_API_VERSION {
                return Err(LoaderError::ApiVersionMismatch {
                    plugin_version: plugin_api_version,
                    server_version: PLUGIN_API_VERSION,
                });
            }

            // Once code of the plugin runs, the server can get objects, callbacks and references
            // from it, and nothing tells when the last of them is gone. So the library stays in
            // memory from here on, even if the plugin is rejected or unloaded.
            let library: &'static Library = Box::leak(Box::new(library));

            // Connect the plugin to this copy of the engine before any of its code runs.
            // SAFETY: with the same API version, the symbol is the function above.
            let bind_host = unsafe { library.get::<unsafe fn(HostState)>(b"sculith_bind_host") }
                .map_err(|_| LoaderError::ApiVersionMissing)?;
            // SAFETY: the same version also means the same list, and this copy is never unloaded.
            unsafe { bind_host(HOST_STATE) };

            // 2. Extract Metadata (METADATA)
            // `#[plugin_impl]` exports this as a `LazyLock`, since `PluginMetadata`
            // owns its strings and can't be built in a const.
            // SAFETY: `METADATA` is an exported `LazyLock<PluginMetadata>` symbol created by `#[plugin_impl]`.
            let metadata = unsafe {
                let metadata = library
                    .get::<*const LazyLock<PluginMetadata>>(b"METADATA")
                    .map_err(|_| LoaderError::MetadataMissing)?;
                (**metadata).clone()
            };

            // 3. Extract Plugin Factory (plugin)
            // SAFETY: `plugin` is an exported constructor function symbol with signature `fn() -> Box<dyn Plugin>` created by `#[plugin_impl]`.
            let plugin_factory = unsafe {
                library
                    .get::<fn() -> Box<dyn Plugin>>(b"plugin")
                    .map_err(|_| LoaderError::EntrypointMissing)?
            };

            Ok((
                Arc::from(plugin_factory()),
                metadata,
                Box::new(library) as Box<dyn Any + Send + Sync>,
            ))
        })
    }

    fn can_load(&self, path: &Path) -> bool {
        let ext = path.extension().unwrap_or_default();

        if cfg!(target_os = "windows") {
            ext.eq_ignore_ascii_case("dll")
        } else if cfg!(target_os = "macos") {
            ext.eq_ignore_ascii_case("dylib")
        } else {
            ext.eq_ignore_ascii_case("so")
        }
    }

    /// Only checks `data`, because [`Self::load`] keeps the library in memory.
    fn unload(&self, data: Box<dyn Any + Send + Sync>) -> PluginUnloadFuture<'_> {
        Box::pin(async move {
            data.downcast::<&'static Library>()
                .map(|_| ())
                .map_err(|_| LoaderError::InvalidLoaderData)
        })
    }

    /// Windows specific issue: Windows locks DLLs, so we must indicate they cannot be unloaded.
    fn can_unload(&self) -> bool {
        !cfg!(target_os = "windows")
    }

    fn binding_language(&self, _data: &(dyn Any + Send + Sync)) -> Option<String> {
        Some("native".to_string())
    }
}

use std::{
    any::{Any, TypeId},
    hash::{DefaultHasher, Hash, Hasher},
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

// Cargo may select different feature sets for the very same package and
// compiler. In particular Tokio's runtime layout depends on its I/O features.
// TypeId includes the crate identity. This is a compatibility check for trusted
// libraries, not a stable Rust ABI or an authentication mechanism.
fn build_id<T: 'static>(revision: &str, compiler: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    (
        revision,
        compiler,
        env!("CARGO_PKG_VERSION"),
        cfg!(debug_assertions),
        cfg!(panic = "abort"),
        TypeId::of::<T>(),
        size_of::<T>(),
        align_of::<T>(),
    )
        .hash(&mut hash);
    hash.finish().max(1)
}

/// The native loader queries only C-compatible values before sharing the host.
#[unsafe(no_mangle)]
pub extern "C" fn sculith_native_build_id() -> u64 {
    build_id::<(
        crate::server::Server,
        crate::world::World,
        crate::entity::player::Player,
        sculith_data::item_stack::ItemStack,
        tokio::runtime::Runtime,
        tokio::runtime::Handle,
    )>(crate::SOURCE_REVISION, env!("RUSTC_VERSION"))
}

fn require_matching_build(plugin: u64) -> Result<(), LoaderError> {
    let server = sculith_native_build_id();
    if plugin != server {
        return Err(LoaderError::NativeBuildMismatch { plugin, server });
    }
    Ok(())
}

/// Connects a native plugin to the state of the server that loads it.
///
/// Every plugin exports this through the copy of the engine it links.
///
/// # Safety
/// `host` must be the [`HOST_STATE`] of a copy of the engine with the same API version and
/// native build ID, built together with the plugin and kept loaded.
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

            // Do this before binding statics, reading LazyLock<PluginMetadata>
            // or leaking the handle. The API version alone cannot validate
            // the types compiled into a separately built native library.
            // SAFETY: Since ABI 90 this symbol is a no-argument C function returning a u64.
            let plugin_build = unsafe {
                let build = library
                    .get::<unsafe extern "C" fn() -> u64>(b"sculith_native_build_id")
                    .map_err(|_| LoaderError::NativeBuildMissing)?;
                build()
            };
            require_matching_build(plugin_build)?;

            // Once code of the plugin runs, the server can get objects, callbacks and references
            // from it, and nothing tells when the last of them is gone. So the library stays in
            // memory from here on, even if the plugin is rejected or unloaded.
            let library: &'static Library = Box::leak(Box::new(library));

            // Connect the plugin to this copy of the engine before any of its code runs.
            // SAFETY: the API version and native build were checked above.
            let bind_host = unsafe { library.get::<unsafe fn(HostState)>(b"sculith_bind_host") }
                .map_err(|_| LoaderError::ApiVersionMissing)?;
            // SAFETY: both builds share the same list and this copy stays loaded.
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

#[cfg(test)]
mod build_tests {
    use super::{LoaderError, build_id, require_matching_build, sculith_native_build_id};

    #[test]
    fn mismatched_native_builds_are_rejected_before_binding() {
        let current = sculith_native_build_id();
        assert_ne!(current, 0);
        assert!(require_matching_build(current).is_ok());
        assert!(matches!(
            require_matching_build(current ^ 1),
            Err(LoaderError::NativeBuildMismatch { plugin, server })
                if server == current && plugin == current ^ 1
        ));
    }

    #[test]
    fn native_identity_tracks_revision_toolchain_and_types_of_equal_size() {
        let a = build_id::<u64>("rev", "compiler");
        assert_eq!(a, build_id::<u64>("rev", "compiler"));
        assert_ne!(a, build_id::<u64>("other", "compiler"));
        assert_ne!(a, build_id::<u64>("rev", "other"));
        assert_ne!(a, build_id::<i64>("rev", "compiler"));
    }
}

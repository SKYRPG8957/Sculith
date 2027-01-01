//! Takes a plugin out of service once an error has ended it, and starts it again.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use sculith_util::text::{TextComponent, color::NamedColor};
use tracing::{error, warn};

use super::{Context, LoaderError, ManagerError, PluginManager, PluginState};
use crate::server::Server;

/// A plugin that fails more often than this within the period stays off.
const MAX_RESTARTS: usize = 3;
const RESTART_PERIOD: Duration = Duration::from_mins(10);

/// When each plugin was started again after an error.
#[derive(Default)]
pub struct Restarts(Mutex<HashMap<String, Vec<Instant>>>);

impl Restarts {
    /// Records a restart, unless the plugin has used up its restarts.
    fn admit(&self, plugin: &str, now: Instant) -> bool {
        let mut plugins = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let times = plugins.entry(plugin.to_owned()).or_default();
        times.retain(|&time| now.saturating_duration_since(time) < RESTART_PERIOD);
        let admitted = times.len() < MAX_RESTARTS;
        if admitted {
            times.push(now);
        }
        admitted
    }
}

impl PluginManager {
    /// Cleans up after an active plugin whose code can no longer run because of `error`, tells the
    /// operators and loads the plugin again if the settings allow it.
    ///
    /// Loaders call this. Does nothing if the plugin is already being unloaded.
    pub async fn recover_plugin(self: &Arc<Self>, context: &Arc<Context>, error: &str) {
        let Some(path) = self.stop_failed_plugin(context, error).await else {
            return;
        };
        let name = &context.get_metadata().name;
        let server = &context.server;
        error!("Plugin {name} stopped because of an error: {error}");

        let running = match self.restart_plugin(server, name, &path).await {
            Ok(running) => running,
            // Nobody has to act on a plugin that is off because the server is stopping.
            Err(_) if server.stop_token.is_cancelled() => return,
            Err(error) => {
                error!("Failed to load plugin {name} again: {error}");
                false
            }
        };
        let (outcome, color) = if running {
            (
                "was loaded again. The server log has the details.".to_owned(),
                NamedColor::Yellow,
            )
        } else {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            (
                format!("is off. Load it again with /plugin load \"{file}\"."),
                NamedColor::Red,
            )
        };
        // A plugin that protects the world must not go missing without anyone noticing.
        let text = format!("Plugin {name} stopped because of an error and {outcome}");
        warn!("{text}");
        tell_operators(server, &TextComponent::text(text).color_named(color));
    }

    /// Returns the file the plugin was loaded from, or `None` if something else has stopped it.
    async fn stop_failed_plugin(&self, context: &Arc<Context>, error: &str) -> Option<PathBuf> {
        let name = &context.get_metadata().name;
        let (instance, loader, path) = loop {
            let changed = self.state_notify.notified();
            {
                let states = self.plugin_states.read().await;
                let mut plugins = self.plugins.write().unwrap_or_else(PoisonError::into_inner);
                let plugin = plugins
                    .iter_mut()
                    .find(|plugin| Arc::ptr_eq(&plugin.context, context))?;
                if plugin.is_active {
                    plugin.is_active = false;
                    break (
                        plugin.instance.take(),
                        Arc::clone(&plugin.loader),
                        plugin.path.clone(),
                    );
                }
                if states.get(name) != Some(&PluginState::Loading) {
                    return None;
                }
            }
            // Its handlers run as soon as `on_load` has registered them, which is before the
            // plugin counts as active.
            changed.await;
        };

        let server = Arc::clone(&context.server);
        let context = Arc::clone(context);
        let error = error.to_owned();
        // The server waits for this cleanup when it stops, like for any other unload.
        let stopped = server.spawn_task(async move {
            let owner = &context.plugin_manager;
            let result = owner
                .stop_instance(&context, instance, loader.as_ref(), Some(error))
                .await;
            owner.refresh_plugin_choices(&context.server).await;
            result
        });
        if let Err(error) = stopped
            .await
            .map_err(|error| ManagerError::from(LoaderError::RuntimeError(error.to_string())))
            .flatten()
        {
            warn!("Cleanup after plugin {name} failed: {error}");
        }
        Some(path)
    }

    /// Returns whether the plugin runs again.
    async fn restart_plugin(
        self: &Arc<Self>,
        server: &Arc<Server>,
        name: &str,
        path: &std::path::Path,
    ) -> Result<bool, ManagerError> {
        let config = &server.advanced_config.plugins;
        let restart = config
            .overrides
            .get(name)
            .and_then(|plugin| plugin.restart_after_error)
            .unwrap_or(config.restart_after_error);
        if !restart {
            return Ok(false);
        }
        if !self.restarts.admit(name, Instant::now()) {
            error!(
                "Plugin {name} is not loaded again because {MAX_RESTARTS} restarts within {} minutes did not help",
                RESTART_PERIOD.as_secs() / 60
            );
            return Ok(false);
        }
        self.try_load_plugin(server, path).await.map(|()| true)
    }
}

fn tell_operators(server: &Server, message: &TextComponent) {
    let level = server.basic_config.op_permission_level;
    // Capture every roster before sending, since a packet listener can move a player.
    let rosters: Vec<_> = server
        .worlds
        .load()
        .iter()
        .map(|world| world.players.load_full())
        .collect();
    for player in rosters.iter().flat_map(|players| players.iter()) {
        if player.permission_lvl.load() >= level {
            player.send_system_message(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_that_keeps_failing_stays_off_until_the_period_is_over() {
        let restarts = Restarts::default();
        let start = Instant::now();
        for _ in 0..MAX_RESTARTS {
            assert!(restarts.admit("shop", start));
        }
        let almost = start + RESTART_PERIOD.saturating_sub(Duration::from_secs(1));
        assert!(!restarts.admit("shop", almost));
        assert!(restarts.admit("guard", almost));
        assert!(restarts.admit("shop", start + RESTART_PERIOD));
    }
}

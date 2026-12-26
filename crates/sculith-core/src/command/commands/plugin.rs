use std::path::Path;

use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;
use sculith_util::text::color::NamedColor;
use sculith_util::text::hover::HoverEvent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::suggestion::provider::{SuggestionProvider, SuggestionProviderResult};
use crate::command::suggestion::suggestions::SuggestionsBuilder;
use crate::plugin::loader::{PluginLoader, native::NativePluginLoader};
use crate::plugin::{ManagerError, PLUGIN_DIR};

use super::tag::suggest_tag_names;

const DESCRIPTION: &str = "Manage server plugins.";
const PERMISSION: &str = "sculith:command.plugin";

struct ListExecutor;

impl CommandExecutor for ListExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let server_arc = context.server().clone();
        let plugins = server_arc.plugin_manager.active_plugins();

        let mut message = TextComponent::text(format!("Plugins ({}):", plugins.len()))
            .color_named(NamedColor::Gold)
            .add_child(TextComponent::text("\n"));

        for (i, plugin) in plugins.iter().enumerate() {
            let metadata = plugin;
            let version = metadata
                .version
                .strip_prefix('v')
                .unwrap_or(&metadata.version);
            let line = if i == plugins.len() - 1 {
                format!("- {} (v{version})", metadata.name)
            } else {
                format!("- {} (v{version})\n", metadata.name)
            };
            let hover_text = format!(
                "Version: {}\nAuthors: {}\nDescription: {}",
                metadata.version,
                metadata.authors.join(", "),
                metadata.description
            );
            let mut plugin_component = TextComponent::text(line)
                .color_named(NamedColor::Green)
                .hover_event(HoverEvent::show_text(TextComponent::text(hover_text)));

            if !metadata.permissions.is_empty() {
                plugin_component = plugin_component.add_child(
                    TextComponent::text(format!(" (Permissions: {:?})", metadata.permissions))
                        .color_named(NamedColor::Gray),
                );
            }

            message = message.add_child(plugin_component);
        }

        context.source.send_feedback(message, false);

        Ok(1)
    }
}

struct UnloadedFiles;

impl SuggestionProvider for UnloadedFiles {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let manager = &context.server().plugin_manager;
        suggest_tag_names(
            builder,
            manager.unloaded_plugin_files(Path::new(PLUGIN_DIR)),
        )
    }
}

struct ActivePlugins;

impl SuggestionProvider for ActivePlugins {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let plugins = context.server().plugin_manager.active_plugins();
        suggest_tag_names(builder, plugins.into_iter().map(|plugin| plugin.name))
    }
}

struct LoadExecutor;

impl CommandExecutor for LoadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let file = StringArgumentType::get(context, "file")?.to_string();
        let server_arc = context.server().clone();

        let source_clone = context.source.clone();
        let server_clone = server_arc.clone();
        server_arc.spawn_task(async move {
            let result = server_clone
                .plugin_manager
                .load_plugin_file(&server_clone, Path::new(PLUGIN_DIR), &file)
                .await;

            match result {
                Ok((path, metadata)) => {
                    source_clone.send_feedback(
                        TextComponent::text(format!(
                            "Plugin {} loaded successfully from {}",
                            metadata.name,
                            path.display()
                        ))
                        .color_named(NamedColor::Green),
                        true,
                    );
                    // A library that is still in memory is handed out again, whatever the file contains.
                    if NativePluginLoader.can_load(&path) {
                        source_clone.send_feedback(
                            TextComponent::text(
                                "Native plugins can stay in memory after they are unloaded. If this file was replaced since it was last loaded, restart the server to run the new version.",
                            )
                            .color_named(NamedColor::Yellow),
                            false,
                        );
                    }
                }
                Err(e @ ManagerError::AlreadyLoaded(_)) => {
                    source_clone.send_feedback(TextComponent::text(e.to_string()), false);
                }
                Err(e) => {
                    source_clone.send_feedback(
                        TextComponent::text(format!("Failed to load plugin {file}: {e}")),
                        false,
                    );
                }
            }
        });

        Ok(1)
    }
}

struct UnloadExecutor;

impl CommandExecutor for UnloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let plugin_name = StringArgumentType::get(context, "plugin")?.to_string();
        let server_arc = context.server().clone();

        if !server_arc.plugin_manager.is_plugin_active(&plugin_name) {
            context.source.send_feedback(
                TextComponent::text(format!("Plugin {plugin_name} is not loaded")),
                false,
            );
            return Ok(1);
        }

        let source_clone = context.source.clone();
        let plugin_name_clone = plugin_name;
        let server_clone = server_arc.clone();
        server_arc.spawn_task(async move {
            let result = server_clone
                .plugin_manager
                .unload_plugin(&plugin_name_clone)
                .await;

            match result {
                Ok(()) => {
                    source_clone.send_feedback(
                        TextComponent::text(format!(
                            "Plugin {plugin_name_clone} unloaded successfully"
                        ))
                        .color_named(NamedColor::Green),
                        true,
                    );
                }
                Err(e) => {
                    source_clone.send_feedback(
                        TextComponent::text(format!(
                            "Failed to unload plugin {plugin_name_clone}: {e}"
                        )),
                        false,
                    );
                }
            }
        });

        Ok(1)
    }
}

struct HotReloadExecutor(bool);

impl CommandExecutor for HotReloadExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let enabled = self.0;
        let server_arc = context.server().clone();
        let source_clone = context.source.clone();
        let server_clone = server_arc.clone();

        if enabled {
            server_arc.spawn_task(async move {
                if let Err(e) = server_clone.plugin_manager.start_watcher(&server_clone).await {
                    source_clone.send_feedback(
                        TextComponent::text(format!("Failed to start plugin watcher: {e}")),
                        false,
                    );
                    return;
                }

                source_clone.send_feedback(
                    TextComponent::text("Hot reloading has been enabled.")
                        .color_named(NamedColor::Green),
                    true,
                );
                source_clone.send_feedback(
                    TextComponent::text(
                        "WARNING: Hot reloading can impact performance and should only be enabled during plugin development.",
                    )
                    .color_named(NamedColor::Red),
                    false,
                );
            });
        } else {
            server_arc.spawn_task(async move {
                server_clone.plugin_manager.stop_watcher().await;
                source_clone.send_feedback(
                    TextComponent::text("Hot reloading has been disabled.")
                        .color_named(NamedColor::Yellow),
                    true,
                );
            });
        }

        Ok(1)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Three),
    ));

    dispatcher.register(
        command("plugin", DESCRIPTION)
            .requires(PERMISSION)
            .then(literal("list").executes(ListExecutor))
            .then(
                literal("load").then(
                    argument("file", StringArgumentType::QuotablePhrase)
                        .suggests(UnloadedFiles)
                        .executes(LoadExecutor),
                ),
            )
            .then(
                literal("unload").then(
                    argument("plugin", StringArgumentType::QuotablePhrase)
                        .suggests(ActivePlugins)
                        .executes(UnloadExecutor),
                ),
            )
            .then(
                literal("hotreload")
                    .then(literal("enable").executes(HotReloadExecutor(true)))
                    .then(literal("disable").executes(HotReloadExecutor(false))),
            ),
    );
}

//! The initial command catalog advertises the grammar only. Send the names
//! after the packet observers accept that catalog for this player.
use std::sync::{Arc, Mutex, PoisonError, Weak};

use rustc_hash::FxHashMap;
use sculith_protocol::bedrock::client::{CUpdateSoftEnum, SoftEnumAction};
use sculith_util::PermissionLvl;

use super::{
    BuilderContext, OverloadData, SoftEnumData, TEXT_PARAMETER, arg_flags,
    bedrock_literal_enum_index, supports_current_bedrock_catalog,
};
use crate::{
    command::{argument_types::tag_name::quote_command_string, string_reader::StringReader},
    net::bedrock::BedrockClient,
    server::Server,
};

const PERMISSION: &str = "sculith:command.plugin";
pub(crate) const PLUGIN_ENUMS: [&str; 2] = ["SculithPluginFiles", "SculithActivePlugins"];

pub(super) fn attach(overloads: &mut [OverloadData], ctx: &mut BuilderContext<'_>) {
    if !supports_current_bedrock_catalog(ctx.source) {
        return;
    }
    for overload in overloads {
        let [verb, argument] = overload.parameter_data.as_mut_slice() else {
            continue;
        };
        let Some(index) = bedrock_literal_enum_index(verb, ctx) else {
            continue;
        };
        if argument.parse_symbol != TEXT_PARAMETER {
            continue;
        }
        let literal = ctx.enums[index as usize].values[0] as usize;
        let name = match ctx.enum_values[literal].as_str() {
            "load" => PLUGIN_ENUMS[0],
            "unload" => PLUGIN_ENUMS[1],
            _ => continue,
        };
        let index = ctx
            .soft_enums
            .iter()
            .position(|entry| entry.enum_name == name)
            .unwrap_or_else(|| {
                ctx.soft_enums.push(SoftEnumData {
                    enum_name: name.into(),
                    enum_options: Vec::new(),
                });
                ctx.soft_enums.len() - 1
            });
        argument.parse_symbol =
            arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_SOFT_ENUM | index as u32;
    }
}

#[derive(Default)]
pub(crate) struct PluginChoices(Mutex<State>);

#[derive(Default)]
struct State {
    values: [Vec<String>; 2],
    viewers: FxHashMap<u64, (Weak<BedrockClient>, [bool; 2])>,
}

impl PluginChoices {
    pub(crate) fn files(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).values[0].clone()
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).values[1].clone()
    }

    #[cfg(test)]
    pub(crate) fn replace(&self, server: &Server, files: Vec<String>, names: Vec<String>) {
        self.broadcast(server, self.update(files, names));
    }

    /// Publish within the scan lock, then notify outside it. An older scan
    /// must never overwrite the catalog produced after a later file change.
    pub(crate) fn update(&self, files: Vec<String>, names: Vec<String>) -> Vec<Arc<BedrockClient>> {
        let mut values = [files, names];
        for items in &mut values {
            items.retain(|name| {
                !name.is_empty()
                    && name.len() <= super::BEDROCK_MAX_COMMAND_NAME_BYTES
                    && !name.chars().any(char::is_control)
            });
            items.sort_unstable();
            items.dedup();
        }
        {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.values == values {
                return Vec::new();
            }
            state.values = values;
            state
                .viewers
                .retain(|_, (viewer, _)| viewer.strong_count() != 0);
            state
                .viewers
                .values()
                .filter_map(|(viewer, _)| viewer.upgrade())
                .collect()
        }
    }

    pub(crate) fn broadcast(&self, server: &Server, viewers: Vec<Arc<BedrockClient>>) {
        for viewer in viewers {
            // Permission checks can run plugin code. Hold no choice or packet lock here.
            let level = permitted_level(server, &viewer);
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(&(_, installed)) = state.viewers.get(&viewer.id) else {
                continue;
            };
            if level.is_some_and(|level| current_level(&viewer) == Some(level)) {
                send(&viewer, installed, &state.values);
            } else {
                state.revoke(&viewer);
            }
        }
    }

    pub(crate) fn unsubscribe(&self, id: u64) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .viewers
            .remove(&id);
    }

    /// Serialize installation and updates so that old choices cannot arrive
    /// after a catalog that removed the command.
    pub(crate) fn queue_catalog(
        &self,
        server: &Server,
        client: &Arc<BedrockClient>,
        installed: [bool; 2],
        enqueue: impl FnOnce() -> bool,
    ) -> bool {
        let level = if installed.contains(&true) {
            permitted_level(server, client)
        } else {
            None
        };
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if level.is_none() || level != current_level(client) {
            state.revoke(client);
            return enqueue();
        }
        let queued = enqueue();
        if queued {
            state
                .viewers
                .insert(client.id, (Arc::downgrade(client), installed));
            send(client, installed, &state.values);
        } else {
            state.revoke(client);
        }
        queued
    }
}

impl State {
    fn revoke(&mut self, client: &BedrockClient) {
        if let Some((_, installed)) = self.viewers.remove(&client.id) {
            send(client, installed, &Default::default());
        }
    }
}

fn current_level(client: &BedrockClient) -> Option<PermissionLvl> {
    client
        .player
        .load()
        .as_deref()
        .map(|p| p.permission_lvl.load())
}

// Explicit role grants and denials follow the same rule as the command on
// both editions. A demotion during a permission hook invalidates the result.
fn permitted_level(server: &Server, client: &BedrockClient) -> Option<PermissionLvl> {
    if !client.is_current_protocol() || server.command_dispatcher.load().is_disabled("plugin") {
        return None;
    }
    let player = client.player.load_full();
    let player = player.as_ref().as_ref()?;
    let level = player.permission_lvl.load();
    player
        .has_permission_at_level(server, PERMISSION, level)
        .then_some(level)
}

fn send(client: &BedrockClient, installed: [bool; 2], values: &[Vec<String>; 2]) {
    for (i, name) in PLUGIN_ENUMS.iter().enumerate() {
        if !installed[i] {
            continue;
        }
        let packet = CUpdateSoftEnum {
            enum_name: (*name).to_owned(),
            values: values[i]
                .iter()
                .map(|value| {
                    if value
                        .chars()
                        .all(StringReader::is_allowed_in_unquoted_string)
                    {
                        value.to_owned()
                    } else {
                        quote_command_string(value, '"')
                    }
                })
                .collect(),
            action: SoftEnumAction::Set,
        };
        if let Ok(frame) = client.serialize_packet(&packet) {
            client.queue_translated_packet(frame, Vec::new());
        }
    }
}

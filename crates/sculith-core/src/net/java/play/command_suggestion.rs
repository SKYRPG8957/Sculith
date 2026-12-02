#[allow(clippy::wildcard_imports)]
use super::*;
use crate::net::ClientPlatform;
use sculith_command::context::string_range::StringRange;
use sculith_protocol::java::client::play::CommandSuggestion;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::PoisonError;

#[derive(Default)]
pub(in crate::net::java) struct PendingCommandSuggestions {
    latest: Option<(VarInt, String)>,
    running: bool,
    permission_revision: u64,
}

impl PendingCommandSuggestions {
    fn submit(&mut self, id: VarInt, command: &str) -> bool {
        self.latest = Some((id, command.to_owned()));
        !std::mem::replace(&mut self.running, true)
    }

    const fn finish(&mut self) -> bool {
        self.running = self.latest.is_some();
        self.running
    }
}

impl JavaClient {
    pub fn handle_command_suggestion(
        &self,
        player: &Arc<Player>,
        packet: &SCommandSuggestion<'_>,
        server: &Arc<Server>,
    ) {
        // Java cancels the previous completion future when it submits a newer request.
        let schedule = self
            .command_suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submit(packet.id, packet.command);
        if schedule {
            schedule_command_suggestion(player.clone(), server.clone());
        }
    }

    pub(crate) fn invalidate_command_suggestions(&self) {
        let mut pending = self
            .command_suggestions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending.permission_revision = pending.permission_revision.wrapping_add(1);
    }

    fn send_command_suggestion(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        id: VarInt,
        input: String,
        permission_revision: u64,
    ) {
        let cmd = input.strip_prefix('/').unwrap_or(&input);
        let permission_level = player.permission_lvl.load();
        let source = player.get_command_source(server);
        let dispatcher = server.command_dispatcher.load_full();
        let mut suggestions = dispatcher.suggest_with_range(cmd, &source);
        let offset = input.len() - cmd.len();
        let (start, length) = java_suggestion_range(&input, offset, suggestions.range)
            .unwrap_or_else(|| {
                suggestions.suggestions.clear();
                (VarInt(0), VarInt(0))
            });
        let response = CCommandSuggestions::new(
            id,
            start,
            length,
            suggestions
                .suggestions
                .into_iter()
                .map(|suggestion| {
                    CommandSuggestion::new(
                        suggestion.text.cached_text().clone(),
                        suggestion.tooltip,
                    )
                })
                .collect(),
        );

        {
            let mut pending = self
                .command_suggestions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if pending.latest.is_some() {
                return;
            }
            if permission_revision != pending.permission_revision
                || permission_level != player.permission_lvl.load()
                || !Arc::ptr_eq(&dispatcher, &server.command_dispatcher.load())
                || source
                    .world
                    .as_ref()
                    .is_some_and(|world| !Arc::ptr_eq(world, &player.world()))
            {
                pending.latest = Some((id, input));
                return;
            }
        }
        player.try_send_client_packet(&response);
    }
}

fn schedule_command_suggestion(player: Arc<Player>, server: Arc<Server>) {
    let pool = server.compute_pool.clone();
    pool.spawn_fifo(move || {
        let ClientPlatform::Java(client) = player.client.as_ref() else {
            return;
        };
        let (request, permission_revision) = {
            let mut pending = client
                .command_suggestions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (pending.latest.take(), pending.permission_revision)
        };
        if let Some((id, command)) = request
            && !client.is_closed()
        {
            // Wasm suggestion providers use Tokio's handle even when called from Rayon.
            let _runtime = server.runtime.enter();
            if catch_unwind(AssertUnwindSafe(|| {
                client.send_command_suggestion(&player, &server, id, command, permission_revision);
            }))
            .is_err()
            {
                error!(player = %player.gameprofile.name, "Java command suggestion worker panicked");
            }
        }
        let schedule = {
            let mut pending = client
                .command_suggestions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if client.is_closed() {
                pending.latest = None;
            }
            pending.finish()
        };
        if schedule {
            schedule_command_suggestion(player, server);
        }
    });
}

fn java_suggestion_range(
    input: &str,
    command_offset: usize,
    range: StringRange,
) -> Option<(VarInt, VarInt)> {
    let start = command_offset.checked_add(range.start)?;
    let end = command_offset.checked_add(range.end)?;
    // The dispatcher uses UTF-8 byte offsets. The Java client indexes UTF-16 code units.
    let prefix = input.get(..start)?.encode_utf16().count();
    let remaining = input.get(start..end)?.encode_utf16().count();
    Some((
        VarInt(i32::try_from(prefix).ok()?),
        VarInt(i32::try_from(remaining).ok()?),
    ))
}

#[cfg(test)]
mod test {
    use super::{PendingCommandSuggestions, java_suggestion_range};
    use sculith_command::context::string_range::StringRange;
    use sculith_protocol::VarInt;

    #[test]
    fn pending_completions_keep_the_newest_request() {
        let mut pending = PendingCommandSuggestions::default();
        assert!(pending.submit(VarInt(1), "/scoreboard"));
        assert!(!pending.submit(VarInt(2), "/scoreboard players"));
        assert_eq!(
            pending.latest.take(),
            Some((VarInt(2), "/scoreboard players".to_owned()))
        );
        assert!(!pending.submit(VarInt(3), "/scoreboard players list"));
        assert!(pending.finish());
        assert_eq!(
            pending.latest.take(),
            Some((VarInt(3), "/scoreboard players list".to_owned()))
        );
        assert!(!pending.finish());
        assert!(pending.submit(VarInt(4), "/help"));
    }

    #[test]
    fn java_suggestions_replace_only_the_dispatcher_range() {
        assert_eq!(
            java_suggestion_range("/kill @e[ty", 1, StringRange::between(8, 10)),
            Some((VarInt(9), VarInt(2)))
        );
        assert_eq!(
            java_suggestion_range("gi", 0, StringRange::between(0, 2)),
            Some((VarInt(0), VarInt(2)))
        );
    }

    #[test]
    fn java_suggestions_measure_utf16_instead_of_utf8() {
        let prefix = "tell 😀 ";
        let input = "tell 😀 가x";
        assert_eq!(
            java_suggestion_range(input, 0, StringRange::between(prefix.len(), input.len()),),
            Some((VarInt(8), VarInt(2)))
        );
    }
}

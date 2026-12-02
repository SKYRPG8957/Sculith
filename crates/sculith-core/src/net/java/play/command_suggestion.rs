#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_command::context::string_range::StringRange;
use sculith_protocol::java::client::play::CommandSuggestion;

impl JavaClient {
    pub fn handle_command_suggestion(
        &self,
        player: &Arc<Player>,
        packet: &SCommandSuggestion<'_>,
        server: &Arc<Server>,
    ) {
        let cmd = packet.command.strip_prefix('/').unwrap_or(packet.command);
        let mut suggestions = server
            .command_dispatcher
            .load()
            .suggest_with_range(cmd, &player.get_command_source(server));
        let offset = packet.command.len() - cmd.len();
        let (start, length) = java_suggestion_range(packet.command, offset, suggestions.range)
            .unwrap_or_else(|| {
                suggestions.suggestions.clear();
                (VarInt(0), VarInt(0))
            });
        let response = CCommandSuggestions::new(
            packet.id,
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

        player.try_send_client_packet(&response);
    }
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
    use super::java_suggestion_range;
    use sculith_command::context::string_range::StringRange;
    use sculith_protocol::VarInt;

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

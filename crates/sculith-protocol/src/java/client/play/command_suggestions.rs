use crate::ClientPacket;
use crate::VarInt;
use crate::ser::NetworkWriteExt;
use sculith_data::packet::clientbound::play::COMMAND_SUGGESTIONS;
use sculith_macros::java_packet;
use sculith_util::text::TextComponent;
use sculith_util::version::JavaMinecraftVersion;

const MAX_SUGGESTION_UTF16: usize = 32_767;
const MAX_SUGGESTION_UTF8: usize = MAX_SUGGESTION_UTF16 * 3;

/// Sent by the server to provide a list of "tab-completion" suggestions.
///
/// This packet responds to a client's request for help with commands,
/// appearing as a scrollable list of options while the player is typing
/// in the chat bar.
#[java_packet(COMMAND_SUGGESTIONS)]
pub struct CCommandSuggestions {
    /// The unique ID of the request this response is for.
    /// This must match the ID sent by the client in the request packet.
    pub id: VarInt,
    /// The starting character index in the chat bar where the completion
    /// should be inserted.
    pub start: VarInt,
    /// The number of characters in the original text to replace with
    /// the suggestion.
    pub length: VarInt,
    /// The list of possible completions, which can include tooltips
    /// for extra context.
    pub matches: Box<[CommandSuggestion]>,
}

impl CCommandSuggestions {
    #[must_use]
    pub const fn new(
        id: VarInt,
        start: VarInt,
        length: VarInt,
        matches: Box<[CommandSuggestion]>,
    ) -> Self {
        Self {
            id,
            start,
            length,
            matches,
        }
    }
}

#[derive(PartialEq, Eq, Hash, Debug)]
pub struct CommandSuggestion {
    pub suggestion: String,
    pub tooltip: Option<TextComponent>,
}

impl CommandSuggestion {
    #[must_use]
    pub const fn new(suggestion: String, tooltip: Option<TextComponent>) -> Self {
        Self {
            suggestion,
            tooltip,
        }
    }

    fn fits_on_wire(&self, uses_ranges: bool) -> bool {
        let bytes = self.suggestion.len();
        bytes <= MAX_SUGGESTION_UTF16
            || (uses_ranges
                && bytes <= MAX_SUGGESTION_UTF8
                && self
                    .suggestion
                    .encode_utf16()
                    .nth(MAX_SUGGESTION_UTF16)
                    .is_none())
    }

    pub fn write(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        if *version >= JavaMinecraftVersion::V_1_13 {
            if !self.fits_on_wire(true) {
                return Err(crate::ser::WritingError::Message(
                    "Command suggestion exceeds the client's UTF-16 string limit".into(),
                ));
            }
            write.write_string_bounded(&self.suggestion, MAX_SUGGESTION_UTF8)?;
        } else {
            write.write_string(&self.suggestion)?;
        }
        if let Some(tooltip) = &self.tooltip {
            write.write_bool(true)?;
            write.write_component(tooltip, version)?;
        } else {
            write.write_bool(false)?;
        }
        Ok(())
    }
}

impl ClientPacket for CCommandSuggestions {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        let uses_ranges = *version >= JavaMinecraftVersion::V_1_13;
        // Keep the reply usable when a provider returns an oversized match.
        let matches = self
            .matches
            .iter()
            .filter(|suggestion| suggestion.fits_on_wire(uses_ranges));
        let count = VarInt(matches.clone().count() as i32);
        if uses_ranges {
            write.write_var_int(&self.id)?;
            write.write_var_int(&self.start)?;
            write.write_var_int(&self.length)?;
            write.write_var_int(&count)?;
            for match_ in matches {
                match_.write(&mut write, version)?;
            }
        } else {
            write.write_var_int(&count)?;
            for match_ in matches {
                write.write_string(&match_.suggestion)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ser::{NetworkReadExt, NetworkReadSliceExt};

    #[test]
    fn modern_response_counts_all_matches_that_fit_the_clients_utf16_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let version = JavaMinecraftVersion::V_26_3;
        let hangul = "한".repeat(MAX_SUGGESTION_UTF16);
        let mut emoji = "😀".repeat(MAX_SUGGESTION_UTF16 / 2);
        emoji.push('x');
        let ascii = "x".repeat(MAX_SUGGESTION_UTF16);
        let tooltip = TextComponent::text("Completion tooltip");
        let packet = CCommandSuggestions::new(
            VarInt(42),
            VarInt(21),
            VarInt(3),
            Box::new([
                CommandSuggestion::new("first".into(), Some(tooltip)),
                CommandSuggestion::new("x".repeat(MAX_SUGGESTION_UTF16 + 1), None),
                CommandSuggestion::new(hangul.clone(), None),
                CommandSuggestion::new("😀".repeat(MAX_SUGGESTION_UTF16.div_ceil(2)), None),
                CommandSuggestion::new(emoji.clone(), None),
                CommandSuggestion::new(ascii.clone(), None),
                CommandSuggestion::new("last".into(), None),
            ]),
        );

        let mut encoded = Vec::new();
        packet.write_packet_data(&mut encoded, &version)?;
        let mut wire = encoded.as_slice();
        assert_eq!(wire.get_var_int()?, VarInt(42));
        assert_eq!(wire.get_var_int()?, VarInt(21));
        assert_eq!(wire.get_var_int()?, VarInt(3));
        assert_eq!(wire.get_var_int()?, VarInt(5));
        assert_eq!(wire.get_str_bounded_borrowed(MAX_SUGGESTION_UTF8)?, "first");
        assert!(wire.get_bool()?);
        assert_eq!(
            wire.get_component(&version)?.get_text(),
            "Completion tooltip"
        );
        for value in [hangul.as_str(), &emoji, &ascii, "last"] {
            assert_eq!(wire.get_str_bounded_borrowed(MAX_SUGGESTION_UTF8)?, value);
            assert!(!wire.get_bool()?);
        }
        assert!(wire.is_empty());
        Ok(())
    }
}

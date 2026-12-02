use sculith_data::packet::clientbound::play::SET_SCORE;
use sculith_util::text::TextComponent;

use sculith_macros::java_packet;

use crate::{
    ClientPacket, NumberFormat, VarInt,
    ser::{NetworkWriteExt, WritingError},
};

/// Sent by the server to create or update a score for an entity on a specific objective.
///
/// This packet is the primary way to manage scoreboard data. In the latest protocol,
/// it also supports optional custom formatting for how the numeric score is displayed.
#[java_packet(SET_SCORE)]
pub struct CUpdateScore {
    /// The name of the entity whose score is being updated (e.g., a player's username
    /// or a non-player entry like "Kills").
    pub entity_name: String,
    /// The internal name of the objective this score belongs to.
    pub objective_name: String,
    /// The actual integer value of the score.
    pub value: VarInt,
    /// An optional custom name for the entity to be displayed in the scoreboard.
    /// If `None`, the `entity_name` is used by default.
    pub display_name: Option<TextComponent>,
    /// Optional formatting for the number (e.g., blank, fixed text, or styled).
    /// This allows for scores to appear as something other than raw numbers.
    pub number_format: Option<NumberFormat>,
}

impl CUpdateScore {
    #[must_use]
    pub const fn new(
        entity_name: String,
        objective_name: String,
        value: VarInt,
        display_name: Option<TextComponent>,
        number_format: Option<NumberFormat>,
    ) -> Self {
        Self {
            entity_name,
            objective_name,
            value,
            display_name,
            number_format,
        }
    }

    #[must_use]
    pub const fn new_remove(entity_name: String, objective_name: String) -> Self {
        Self {
            entity_name,
            objective_name,
            value: VarInt(0),
            display_name: None,
            number_format: None,
        }
    }
}

impl ClientPacket for CUpdateScore {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &sculith_util::version::JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_string(&self.entity_name)?;
        if *version >= sculith_util::version::JavaMinecraftVersion::V_1_20_3 {
            write.write_string(&self.objective_name)?;
            write.write_var_int(&self.value)?;
            write.write_option(&self.display_name, |w, t| w.write_component(t, version))?;
            write.write_option(&self.number_format, |w, format| match format {
                NumberFormat::Styled(style) => NumberFormat::write_styled(w, style, *version),
                _ => format.write(w),
            })
        } else if *version <= sculith_util::version::JavaMinecraftVersion::V_1_7_6 {
            write.write_u8(0)?;
            write.write_string(&self.objective_name)?;
            write.write_i32_be(self.value.0)
        } else {
            write.write_u8(0)?;
            write.write_string(&self.objective_name)?;
            write.write_var_int(&self.value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_nbt::{Nbt, deserializer::NbtReadHelperJava};
    use sculith_util::text::{click::ClickEvent, color::ARGBColor, style::Style};
    use sculith_util::version::JavaMinecraftVersion;
    use std::io::Cursor;

    #[test]
    fn update_score_serialization() {
        let packet = CUpdateScore::new("Alex".into(), "kills".into(), VarInt(42), None, None);

        // Modern 1.20.3+
        let mut buf_modern = Vec::new();
        packet
            .write_packet_data(&mut buf_modern, &JavaMinecraftVersion::V_1_20_3)
            .unwrap();

        // 1.8 - 1.20.2
        let mut buf_legacy = Vec::new();
        packet
            .write_packet_data(&mut buf_legacy, &JavaMinecraftVersion::V_1_8)
            .unwrap();

        // 1.7.6
        let mut buf_v1_7 = Vec::new();
        packet
            .write_packet_data(&mut buf_v1_7, &JavaMinecraftVersion::V_1_7_6)
            .unwrap();

        assert!(!buf_modern.is_empty());
        assert!(!buf_legacy.is_empty());
        assert!(!buf_v1_7.is_empty());
    }

    #[test]
    fn styled_score_number_writes_unnamed_nbt() -> Result<(), WritingError> {
        let packet = CUpdateScore::new(
            "Alex".into(),
            "kills".into(),
            VarInt(42),
            None,
            Some(NumberFormat::Styled(Style::default().bold())),
        );
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)?;

        assert_eq!(
            bytes.as_slice(),
            b"\x04Alex\x05kills\x2a\x00\x01\x01\x0a\x01\x00\x04bold\x01\x00"
        );
        Ok(())
    }

    #[test]
    fn styled_score_number_writes_versioned_style_properties()
    -> Result<(), Box<dyn std::error::Error>> {
        let shadow = ARGBColor::new(255, 16, 32, 48);
        let packet = CUpdateScore::new(
            "Alex".into(),
            "kills".into(),
            VarInt(42),
            None,
            Some(NumberFormat::Styled(Style {
                bold: Some(false),
                click_event: Some(ClickEvent::SuggestCommand {
                    command: "/trigger kills".into(),
                }),
                shadow_color: Some(shadow),
                ..Style::default()
            })),
        );

        for (version, click_key, command_key, shadow_color) in [
            (JavaMinecraftVersion::V_1_20_3, "clickEvent", "value", None),
            (
                JavaMinecraftVersion::V_26_3,
                "click_event",
                "command",
                Some(shadow.to_argb_int()),
            ),
        ] {
            let mut bytes = Vec::new();
            packet.write_packet_data(&mut bytes, &version)?;
            let payload = bytes
                .strip_prefix(b"\x04Alex\x05kills\x2a\x00\x01\x01")
                .ok_or("missing Styled score header")?;
            let mut cursor = Cursor::new(payload);
            let style = Nbt::read_unnamed(&mut NbtReadHelperJava::new(&mut cursor))?;

            assert_eq!(style.get_bool("bold"), Some(false));
            assert_eq!(style.get_int("shadow_color"), shadow_color);
            assert!(!style.child_tags.contains_key("text"));
            let click = style.get_compound(click_key).ok_or("missing click event")?;
            assert_eq!(click.get_string("action"), Some("suggest_command"));
            assert_eq!(click.get_string(command_key), Some("/trigger kills"));
            assert_eq!(cursor.position(), payload.len() as u64);
        }
        Ok(())
    }
}

use std::io::Write;

use sculith_data::packet::clientbound::play::SET_OBJECTIVE;
use sculith_macros::java_packet;
use sculith_util::{text::TextComponent, version::JavaMinecraftVersion};

use crate::{ClientPacket, NumberFormat, VarInt, WritingError, ser::NetworkWriteExt};

#[java_packet(SET_OBJECTIVE)]
pub struct CUpdateObjectives {
    pub objective_name: String,
    pub mode: u8,
    pub display_name: TextComponent,
    pub render_type: VarInt,
    pub number_format: Option<NumberFormat>,
}

impl CUpdateObjectives {
    #[must_use]
    pub const fn new(
        objective_name: String,
        mode: Mode,
        display_name: TextComponent,
        render_type: RenderType,
        number_format: Option<NumberFormat>,
    ) -> Self {
        Self {
            objective_name,
            mode: mode as u8,
            display_name,
            render_type: VarInt(render_type as i32),
            number_format,
        }
    }
}

impl ClientPacket for CUpdateObjectives {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut write = write;

        write.write_string(&self.objective_name)?;
        write.write_u8(self.mode)?;
        if self.mode == 0 || self.mode == 2 {
            if *version < JavaMinecraftVersion::V_1_13 {
                write.write_string(&self.display_name.clone().to_pretty_console())?;
                let render_str = if self.render_type.0 == 1 {
                    "hearts"
                } else {
                    "integer"
                };
                write.write_string(render_str)?;
            } else {
                write.write_component(&self.display_name, version)?;
                write.write_var_int(&self.render_type)?;
                if *version >= JavaMinecraftVersion::V_1_20_3 {
                    write.write_option(&self.number_format, |p, v| match v {
                        NumberFormat::Blank => p.write_var_int(&VarInt(0)),
                        NumberFormat::Styled(style) => {
                            NumberFormat::write_styled(p, style, *version)
                        }
                        NumberFormat::Fixed(text_component) => {
                            p.write_var_int(&VarInt(2))?;
                            p.write_component(text_component, version)
                        }
                    })?;
                }
            }
        }
        Ok(())
    }
}

pub enum Mode {
    Add,
    Remove,
    Update,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderType {
    Integer,
    Hearts,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::text::style::Style;

    #[test]
    fn styled_objective_number_writes_unnamed_nbt() -> Result<(), WritingError> {
        let packet = CUpdateObjectives::new(
            "kills".into(),
            Mode::Add,
            TextComponent::text("Kills"),
            RenderType::Integer,
            Some(NumberFormat::Styled(Style::default().bold())),
        );
        let mut bytes = Vec::new();
        packet.write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)?;

        assert_eq!(
            bytes.as_slice(),
            b"\x05kills\x00\x08\x00\x05Kills\x00\x01\x01\x0a\x01\x00\x04bold\x01\x00"
        );
        Ok(())
    }
}

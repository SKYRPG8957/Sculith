//! Bedrock map updates for protocols 2225 and 2259.
use std::io::{Error, ErrorKind, Write};

use sculith_data::{map_color::MapColor, map_decoration::MapDecorationType};
use sculith_macros::packet;
use sculith_util::math::position::BlockPos;

use crate::{
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt},
    serial::PacketWrite,
};

/// Bedrock uses a signed map UUID. Reserve zero for items without a map.
#[must_use]
pub const fn bedrock_map_uuid(id: i32) -> i64 {
    id as i64 + 1
}

/// A player cursor or a fixed sign on a map.
#[derive(Clone, Debug)]
pub struct MapMarker {
    pub actor_id: Option<i64>,
    pub kind: &'static MapDecorationType,
    pub rotation: i8,
    pub x: i8,
    pub z: i8,
    pub label: String,
}

impl MapMarker {
    /// Translate names instead of treating Java decoration IDs as Bedrock IDs.
    #[must_use]
    pub fn icon(icon: &MapDecorationType) -> u8 {
        match icon.name {
            "player" => 0,
            "frame" => 1,
            "red_marker" => 2,
            "blue_marker" => 3,
            "target_x" | "red_x" => 4,
            "target_point" => 5,
            "player_off_map" => 6,
            "player_off_limits" => 13,
            "mansion" => 14,
            "monument" => 15,
            "village_desert" => 17,
            "village_plains" => 18,
            "village_savanna" => 19,
            "village_snowy" => 20,
            "village_taiga" => 21,
            "jungle_temple" => 22,
            "swamp_hut" => 23,
            "trial_chambers" => 24,
            "abandoned_camp" => 25,
            "ancient_city" => 26,
            "mineshaft" => 27,
            "desert_pyramid" => 28,
            "ocean_ruin_warm" => 29,
            _ => 7,
        }
    }
}

/// `colors` uses the shared Java palette, including its two shade bits. A
/// cursor-only packet omits all five image fields together.
#[packet(sculith_data::bedrock_packet::CLIENT_BOUND_MAP_ITEM_DATA)]
pub struct CClientBoundMapItemData<'a> {
    pub map_id: i32,
    pub dimension: u8,
    pub origin: BlockPos,
    pub locked: bool,
    pub scale: u8,
    pub markers: &'a [MapMarker],
    pub colors: Option<&'a [u8; 128 * 128]>,
}

fn pixel(index: u8) -> [u8; 4] {
    let Some(color) = MapColor::from_id(index >> 2) else {
        return [0; 4];
    };
    if color.id == 0 {
        return [0; 4];
    }
    let (r, g, b) = color.rgb;
    let brightness = [180u16, 220, 255, 135][usize::from(index & 3)];
    let shade = |x: u8| (u16::from(x) * brightness / 255) as u8;
    [shade(r), shade(g), shade(b), 255]
}

impl PacketWrite for CClientBoundMapItemData<'_> {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        if self.scale > 4
            || self.map_id < 0
            || self.dimension > 2
            || self.markers.len() > 256
            || self.markers.iter().any(|m| m.label.len() > 512)
        {
            return Err(Error::new(ErrorKind::InvalidInput, "Invalid map update"));
        }
        VarLong(bedrock_map_uuid(self.map_id)).write(writer)?;
        self.dimension.write(writer)?;
        self.locked.write(writer)?;
        self.origin.write(writer)?;
        false.write(writer)?; // no parent maps
        Some(self.scale).write(writer)?;
        true.write(writer)?;
        VarUInt(self.markers.iter().filter(|m| m.actor_id.is_some()).count() as u32)
            .write(writer)?;
        for actor in self.markers.iter().filter_map(|m| m.actor_id) {
            0i32.write(writer)?;
            Some(VarLong(actor)).write(writer)?;
            false.write(writer)?;
        }
        true.write(writer)?;
        VarUInt(self.markers.len() as u32).write(writer)?;
        for m in self.markers {
            MapMarker::icon(m.kind).write(writer)?;
            m.rotation.write(writer)?;
            m.x.write(writer)?;
            m.z.write(writer)?;
            m.label.write(writer)?;
            // BDS sends CrossWhite at full tint even for buried treasure. The
            // map variant selects the client artwork, not a second red tint.
            writer.write_all(&[255; 4])?;
        }
        let Some(colors) = self.colors else {
            return writer.write_all(&[0; 5]);
        };
        for v in [128, 128, 0, 0] {
            Some(VarInt(v)).write(writer)?;
        }
        true.write(writer)?;
        VarUInt(128 * 128).write(writer)?;
        // Raw map pixels are RGBA on the wire. Packing a native-endian
        // integer here swaps red and blue on some client libraries.
        let mut row = [0u8; 128 * 4];
        for line in colors.as_chunks::<128>().0 {
            for (dst, &index) in row.as_chunks_mut::<4>().0.iter_mut().zip(line) {
                dst.copy_from_slice(&pixel(index));
            }
            writer.write_all(&row)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Packet;
    #[test]
    fn map_bytes_include_the_full_image_and_both_red_and_blue_channels() -> std::io::Result<()> {
        let mut palette = Box::new([0u8; 128 * 128]);
        palette[1] = MapColor::COLOR_RED.id * 4 + 1;
        palette[2] = MapColor::COLOR_BLUE.id * 4 + 1;
        let packet = CClientBoundMapItemData {
            map_id: 0,
            dimension: 0,
            origin: BlockPos::new(0, 0, 0),
            locked: false,
            scale: 0,
            markers: &[],
            colors: Some(&palette),
        };
        let mut bytes = Vec::new();
        packet.write(&mut bytes)?;
        assert_eq!(CClientBoundMapItemData::PACKET_ID, 67);
        let header = [
            2, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 128, 2, 1, 128, 2, 1, 0, 1, 0, 1, 128, 128, 1,
        ];
        assert_eq!(bytes.len(), header.len() + 4 * 128 * 128);
        assert_eq!(&bytes[..header.len()], &header);
        assert_eq!(
            &bytes[header.len()..header.len() + 12],
            &[0, 0, 0, 0, 132, 44, 44, 255, 44, 65, 153, 255]
        );
        Ok(())
    }
    #[test]
    fn treasure_and_target_crosses_match_the_native_white_tint() -> std::io::Result<()> {
        let cross = |kind| MapMarker {
            actor_id: None,
            kind,
            rotation: 8,
            x: -55,
            z: 105,
            label: String::new(),
        };
        let markers = [
            cross(&MapDecorationType::RED_X),
            cross(&MapDecorationType::TARGET_X),
        ];
        let packet = CClientBoundMapItemData {
            map_id: 0,
            dimension: 0,
            origin: BlockPos::new(64, 0, -448),
            locked: false,
            scale: 1,
            markers: &markers,
            colors: None,
        };
        let mut bytes = Vec::new();
        packet.write(&mut bytes)?;
        assert!(bytes.ends_with(&[
            1, 0, 1, 2, // no tracked actors, two fixed decorations
            4, 8, 201, 105, 0, 255, 255, 255, 255, // treasure X
            4, 8, 201, 105, 0, 255, 255, 255, 255, // white X
            0, 0, 0, 0, 0, // no image patch
        ]));
        Ok(())
    }

    #[test]
    fn moving_player_marker_is_tracked_without_an_image_patch() -> std::io::Result<()> {
        let marker = MapMarker {
            kind: &MapDecorationType::PLAYER,
            actor_id: Some(7),
            rotation: -4,
            x: 18,
            z: 26,
            label: String::new(),
        };
        let mut packet = CClientBoundMapItemData {
            map_id: 1,
            dimension: 1,
            origin: BlockPos::new(-64, 0, 64),
            locked: true,
            scale: 1,
            markers: &[marker],
            colors: None,
        };
        let mut result = Vec::new();
        packet.write(&mut result)?;
        assert_eq!(
            result,
            &[
                4, 1, 1, 127, 0, 128, 1, 0, 1, 1, 1, 1, 0, 0, 0, 0, 1, 14, 0, 1, 1, 0, 252, 18, 26,
                0, 255, 255, 255, 255, 0, 0, 0, 0, 0
            ]
        );
        assert_eq!(MapMarker::icon(&MapDecorationType::MANSION), 14);
        assert_eq!(MapMarker::icon(&MapDecorationType::TRIAL_CHAMBERS), 24);
        packet.scale = 5;
        assert!(packet.write(&mut result).is_err());
        Ok(())
    }
}

use std::io::{Error, Write};

use pumpkin_data::{item::BedrockItem, trim_material::TrimMaterial, trim_pattern::TrimPattern};
use pumpkin_macros::packet;

use crate::{codec::var_uint::VarUInt, serial::PacketWrite};

// Bedrock 1.26.63 advertises these in creative inventory order.
const PATTERNS: [TrimPattern; 18] = [
    TrimPattern::Bolt,
    TrimPattern::Flow,
    TrimPattern::Host,
    TrimPattern::Shaper,
    TrimPattern::Raiser,
    TrimPattern::Wayfinder,
    TrimPattern::Tide,
    TrimPattern::Rib,
    TrimPattern::Eye,
    TrimPattern::Coast,
    TrimPattern::Wild,
    TrimPattern::Snout,
    TrimPattern::Spire,
    TrimPattern::Vex,
    TrimPattern::Sentry,
    TrimPattern::Dune,
    TrimPattern::Silence,
    TrimPattern::Ward,
];
const MATERIALS: [(TrimMaterial, &str, &BedrockItem); 11] = [
    (TrimMaterial::Quartz, "§h", &BedrockItem::QUARTZ),
    (TrimMaterial::Iron, "§i", &BedrockItem::IRON_INGOT),
    (TrimMaterial::Netherite, "§j", &BedrockItem::NETHERITE_INGOT),
    (TrimMaterial::Redstone, "§m", &BedrockItem::REDSTONE),
    (TrimMaterial::Copper, "§n", &BedrockItem::COPPER_INGOT),
    (TrimMaterial::Gold, "§p", &BedrockItem::GOLD_INGOT),
    (TrimMaterial::Emerald, "§q", &BedrockItem::EMERALD),
    (TrimMaterial::Diamond, "§s", &BedrockItem::DIAMOND),
    (TrimMaterial::Lapis, "§t", &BedrockItem::LAPIS_LAZULI),
    (TrimMaterial::Amethyst, "§u", &BedrockItem::AMETHYST_SHARD),
    (TrimMaterial::Resin, "§v", &BedrockItem::RESIN_BRICK),
];

/// Publishes the vanilla trim patterns and their materials on Bedrock login.
#[packet(pumpkin_data::bedrock_packet::TRIM_DATA)]
pub struct CTrimData;

impl PacketWrite for CTrimData {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        const PREFIX: &str = "minecraft:";
        const SUFFIX: &str = "_armor_trim_smithing_template";

        VarUInt(PATTERNS.len() as u32).write(writer)?;
        for pattern in PATTERNS {
            let name = pattern.to_name();
            VarUInt((PREFIX.len() + name.len() + SUFFIX.len()) as u32).write(writer)?;
            writer.write_all(PREFIX.as_bytes())?;
            writer.write_all(name.as_bytes())?;
            writer.write_all(SUFFIX.as_bytes())?;
            name.write(writer)?;
        }
        VarUInt(MATERIALS.len() as u32).write(writer)?;
        for (material, color, item) in MATERIALS {
            material.to_name().write(writer)?;
            color.write(writer)?;
            item.registry_key.write(writer)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::serial::PacketRead;

    use super::*;

    #[test]
    fn writes_trim_data_in_bedrock_field_order() {
        let mut payload = Vec::new();
        CTrimData.write(&mut payload).unwrap();
        let mut input = payload.as_slice();
        assert_eq!(VarUInt::read(&mut input).unwrap(), VarUInt(18));
        for pattern in PATTERNS {
            let item = String::read(&mut input).unwrap();
            let name = String::read(&mut input).unwrap();
            assert_eq!(name, pattern.to_name());
            assert_eq!(
                item,
                format!("minecraft:{name}_armor_trim_smithing_template")
            );
        }
        assert_eq!(VarUInt::read(&mut input).unwrap(), VarUInt(11));
        assert_eq!(String::read(&mut input).unwrap(), "quartz");
        assert_eq!(String::read(&mut input).unwrap(), "§h");
        assert_eq!(String::read(&mut input).unwrap(), "minecraft:quartz");
        for _ in 1..MATERIALS.len() {
            for _ in 0..3 {
                String::read(&mut input).unwrap();
            }
        }
        assert!(input.is_empty());
    }
}

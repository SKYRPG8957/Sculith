/* This file is generated. Do not edit manually. */
use crate::item::{BedrockItem, BedrockItemVersion};
impl BedrockItem {
    #[doc = r" Return this entry's wire definition without renumbering shared stacks."]
    #[must_use]
    pub fn registry_entry(&'static self, legacy: bool) -> Option<&'static Self> {
        match (legacy, self.id) {
            (
                true,
                -1249i16 | -1268i16 | -1270i16 | -1267i16 | -1266i16 | -1269i16 | -1258i16
                | -1281i16 | 885i16 | 886i16 | -1260i16 | -1256i16 | -1257i16 | -1259i16 | -1250i16
                | -1275i16 | -1278i16 | -1277i16 | -1276i16 | -1279i16 | -1280i16 | -1273i16
                | -1272i16 | -1271i16 | -1274i16 | -1264i16 | -1263i16 | -1262i16 | -1265i16
                | -1261i16,
            )
            | (false, -1251i16) => None,
            (true, 887i16) => Some(&Self {
                id: -1248i16,
                registry_key: "minecraft:ice_crystal",
                component_based: false,
                version: BedrockItemVersion::None,
                definition_components: b"\n\0\0",
            }),
            (true, 888i16) => Some(&Self {
                id: -1247i16,
                registry_key: "minecraft:icicle",
                component_based: false,
                version: BedrockItemVersion::None,
                definition_components: b"\n\0\0",
            }),
            _ => Some(self),
        }
    }
}

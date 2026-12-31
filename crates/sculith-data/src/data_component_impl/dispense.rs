//! Java 26.4 uses a named preset or a list of actions. Keep the two
//! representations distinct when persisting a stack and sending its patch.
use super::{DataComponentImpl, Digest, get_str_hash};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};

macro_rules! names {
    ($kind:ident, $($variant:ident => $key:literal,)+) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub enum $kind {
            $($variant,)+
        }

        impl $kind {
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name.strip_prefix("minecraft:").unwrap_or(name) {
                    $($key => Some(Self::$variant),)+
                    _ => None,
                }
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => concat!("minecraft:", $key),)+
                }
            }
        }
    };
}

names! {
    DispensePreset,
    ArmorStand => "armor_stand",
    Boat => "boat",
    BoneMeal => "bone_meal",
    Brush => "brush",
    CarvedPumpkin => "carved_pumpkin",
    Chest => "chest",
    Default => "default",
    DefaultProjectile => "default_projectile",
    Dropper => "dropper",
    EmptyBucket => "empty_bucket",
    Equipment => "equipment",
    FilledBucket => "filled_bucket",
    FireCharge => "fire_charge",
    FireworkRocket => "firework_rocket",
    FlintAndSteel => "flint_and_steel",
    GlassBottle => "glass_bottle",
    Glowstone => "glowstone",
    Honeycomb => "honeycomb",
    Minecart => "minecart",
    Potion => "potion",
    Shears => "shears",
    ShulkerBox => "shulker_box",
    SpawnEgg => "spawn_egg",
    ThrownPotion => "thrown_potion",
    Tnt => "tnt",
    WindCharge => "wind_charge",
    WitherSkeletonSkull => "wither_skeleton_skull",
}

// Only accept complete, argument-free operations. A parameterized or unknown
// operation must never be collapsed to a default drop.
names! {
    DispenseAction,
    DropItem => "drop_item",
    Equip => "equip",
    EquipSulfurCube => "equip_sulfur_cube",
    InsertIntoContainer => "insert_into_container",
    SpawnTnt => "spawn_tnt",
    BrushArmadillo => "brush_armadillo",
    ChargeRespawnAnchor => "charge_respawn_anchor",
    ConvertToMud => "convert_to_mud",
    EmptyBucket => "empty_bucket",
    EquipChest => "equip_chest",
    FillBottle => "fill_bottle",
    FillBucket => "fill_bucket",
    GrowPlant => "grow_plant",
    Ignite => "ignite",
    PlaceArmorStand => "place_armor_stand",
    PlaceBlock => "place_block",
    PlaceBoat => "place_boat",
    PlaceMinecart => "place_minecart",
    Shear => "shear",
    SpawnGolem => "spawn_golem_from_carved_pumpkin",
    SpawnMob => "spawn_mob",
    SpawnWither => "spawn_wither_from_wither_skeleton_skull",
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum DispenseBehaviorImpl {
    Named(DispensePreset),
    Inline(Vec<DispenseAction>),
}

impl DispenseBehaviorImpl {
    pub const MAX_ACTIONS: usize = 64;

    #[must_use]
    pub fn read_data(data: &NbtTag) -> Option<Self> {
        if let Some(name) = data.extract_string() {
            return Some(Self::Named(DispensePreset::from_name(name)?));
        }
        let steps = data.extract_list()?;
        if steps.len() > Self::MAX_ACTIONS {
            return None;
        }
        let mut actions = Vec::with_capacity(steps.len());
        for step in steps {
            let entry = step.extract_compound()?;
            if entry.child_tags.len() != 1 {
                return None;
            }
            actions.push(DispenseAction::from_name(entry.get_string("type")?)?);
        }
        Some(Self::Inline(actions))
    }
}

impl DataComponentImpl for DispenseBehaviorImpl {
    fn write_data(&self) -> NbtTag {
        match self {
            Self::Named(id) => NbtTag::String(id.name().into()),
            Self::Inline(steps) => NbtTag::List(
                steps
                    .iter()
                    .map(|action| {
                        let mut entry = NbtCompound::new();
                        entry.put_string("type", action.name().to_owned());
                        NbtTag::Compound(entry)
                    })
                    .collect(),
            ),
        }
    }

    fn get_hash(&self) -> i32 {
        match self {
            Self::Named(id) => get_str_hash(id.name()) as i32,
            Self::Inline(steps) => {
                let mut digest = Digest::new();
                // Java tags maps with 2/3 and lists with 4/5.
                digest.update(&[4]);
                for action in steps {
                    let mut entry = Digest::new();
                    entry.update(&[2]);
                    entry.update(&get_str_hash("type").to_le_bytes());
                    entry.update(&get_str_hash(action.name()).to_le_bytes());
                    entry.update(&[3]);
                    digest.update(&(entry.finalize() as u32).to_le_bytes());
                }
                digest.update(&[5]);
                digest.finalize() as i32
            }
        }
    }

    default_impl!(DispenseBehavior);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Java 26.4.1 HashOps.CRC32C_INSTANCE. Even an empty list is distinct
    // from a removed component. Action order participates in the inventory check.
    #[test]
    fn dispenser_item_checksums_match_java() {
        use DispenseAction::{DropItem, EquipSulfurCube, InsertIntoContainer, SpawnTnt};
        for (value, hash) in [
            (
                DispenseBehaviorImpl::Named(DispensePreset::Tnt),
                -282_485_766,
            ),
            (
                DispenseBehaviorImpl::Named(DispensePreset::Default),
                -1_414_794_277,
            ),
            (
                DispenseBehaviorImpl::Named(DispensePreset::Dropper),
                2_065_311_586,
            ),
            (DispenseBehaviorImpl::Inline(vec![]), -1_978_007_022),
            (DispenseBehaviorImpl::Inline(vec![DropItem]), -1_379_446_366),
            (DispenseBehaviorImpl::Inline(vec![SpawnTnt]), 615_735_535),
            (
                DispenseBehaviorImpl::Inline(vec![InsertIntoContainer, DropItem]),
                19_467_335,
            ),
            (
                DispenseBehaviorImpl::Inline(vec![EquipSulfurCube, SpawnTnt]),
                -1_762_933_897,
            ),
        ] {
            assert_eq!(value.get_hash(), hash);
        }
    }

    #[test]
    fn dispense_preserves_the_patch_form_and_rejects_unknown_actions() {
        for value in [
            DispenseBehaviorImpl::Named(DispensePreset::Dropper),
            DispenseBehaviorImpl::Inline(vec![]),
            DispenseBehaviorImpl::Inline(vec![
                DispenseAction::InsertIntoContainer,
                DispenseAction::DropItem,
            ]),
        ] {
            assert_eq!(
                DispenseBehaviorImpl::read_data(&value.write_data()),
                Some(value)
            );
        }
        assert_eq!(DispensePreset::from_name("tnt"), Some(DispensePreset::Tnt));
        assert_eq!(DispensePreset::from_name("example:tnt"), None);
        assert_eq!(DispensePreset::from_name("minecraft:other"), None);
        let mut extra = NbtCompound::new();
        extra.put_string("type", "minecraft:drop_item".to_owned());
        let action = NbtTag::Compound(extra.clone());
        assert!(
            DispenseBehaviorImpl::read_data(&NbtTag::List(vec![
                action;
                DispenseBehaviorImpl::MAX_ACTIONS
                    + 1
            ]))
            .is_none()
        );
        extra.put_int("count", 4);
        assert!(
            DispenseBehaviorImpl::read_data(&NbtTag::List(vec![NbtTag::Compound(extra)])).is_none()
        );
    }
}

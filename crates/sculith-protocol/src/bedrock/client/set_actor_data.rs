// Last verified for v2169

use std::{
    collections::HashMap,
    io::{Error, ErrorKind, Read, Write},
};

use crate::{
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    serial::{PacketRead, PacketWrite},
};
use sculith_macros::packet;
use sculith_nbt::{Nbt, NbtCompound};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

/// Sent by the server to update metadata and Molang properties of an entity (e.g. name tags, fire, scale).
#[derive(PacketRead, PacketWrite)]
#[packet(sculith_data::bedrock_packet::SET_ACTOR_DATA)]
pub struct CSetActorData {
    /// The unique runtime ID of the entity being updated
    pub target_runtime_id: VarULong,
    /// A map of entity metadata properties (e.g., flags, name tags, scale)
    pub actor_data: SyncedActorDataList,
    /// Dynamic properties synced between client and server
    pub synced_properties: PropertySyncData,
    /// The server tick at which this update occurred
    pub tick: VarULong,
}

/// A map of metadata property keys to their typed values.
#[derive(Clone)]
pub struct SyncedActorDataList(pub HashMap<u32, MetadataValue>);

impl Default for SyncedActorDataList {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncedActorDataList {
    #[must_use]
    pub fn new() -> Self {
        Self(HashMap::new())
    }
}

impl SyncedActorDataList {
    pub fn set(&mut self, key: u32, value: MetadataValue) {
        self.0.insert(key, value);
    }

    /// Lays `other` over `self`. Flag words are OR'd so base flags (gravity, collision, ...)
    /// survive, every other key is replaced.
    pub fn merge(&mut self, other: Self) {
        for (key, value) in other.0 {
            let value = match (self.0.get(&key), value) {
                (Some(MetadataValue::Int64(base)), MetadataValue::Int64(extra))
                    if key == entity_data_key::FLAGS || key == entity_data_key::FLAGS_TWO =>
                {
                    MetadataValue::Int64(base | extra)
                }
                (_, value) => value,
            };
            self.0.insert(key, value);
        }
    }

    pub fn set_flag(&mut self, key: u32, index: u8, value: bool) {
        if key == entity_data_key::PLAYER_FLAGS {
            let current_value = match self.0.get(&key) {
                Some(MetadataValue::Byte(v)) => *v,
                _ => 0,
            };
            let new_value = if value {
                current_value | (1i8 << index)
            } else {
                current_value & !(1i8 << index)
            };
            self.0.insert(key, MetadataValue::Byte(new_value));
        } else {
            let current_value = match self.0.get(&key) {
                Some(MetadataValue::Int64(v)) => *v,
                _ => 0,
            };
            let new_value = if value {
                current_value | (1i64 << index)
            } else {
                current_value & !(1i64 << index)
            };
            self.0.insert(key, MetadataValue::Int64(new_value));
        }
    }

    /// Sets an actor flag by index, automatically targeting [`entity_data_key::FLAGS`] for flags
    /// 0..63 and [`entity_data_key::FLAGS_TWO`] for flags 64..127.
    pub fn set_actor_flag(&mut self, flag_index: u32, value: bool) {
        if flag_index < 64 {
            self.set_flag(entity_data_key::FLAGS, flag_index as u8, value);
        } else {
            self.set_flag(entity_data_key::FLAGS_TWO, (flag_index - 64) as u8, value);
        }
    }
}

impl PacketWrite for SyncedActorDataList {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        write_indexed_values(writer, &self.0, |writer, value| {
            let kind = value.type_id();
            VarUInt(kind).write(writer)?;
            (kind as u8).write(writer)?;
            value.write(writer)
        })
    }
}

// Identical actor fields should compress together regardless of the map's seed.
// Sort references so a typical spawn needs no heap scratch or value clones.
fn write_indexed_values<W: Write, V>(
    writer: &mut W,
    values: &HashMap<u32, V>,
    mut write_value: impl FnMut(&mut W, &V) -> Result<(), Error>,
) -> Result<(), Error> {
    VarUInt(values.len() as u32).write(writer)?;
    let mut iter = values.iter();
    let Some(first) = iter.next() else {
        return Ok(());
    };
    let mut inline = [first; 8];
    let mut overflow;
    let entries = if values.len() <= inline.len() {
        let slots = &mut inline[..values.len()];
        for (slot, entry) in slots[1..].iter_mut().zip(iter) {
            *slot = entry;
        }
        slots
    } else {
        overflow = values.iter().collect::<Vec<_>>();
        overflow.as_mut_slice()
    };
    entries.sort_unstable_by_key(|entry| *entry.0);
    for &(key, value) in entries.iter() {
        VarUInt(*key).write(writer)?;
        write_value(writer, value)?;
    }
    Ok(())
}

fn read_indexed_values<R: Read, V>(
    reader: &mut R,
    mut read_value: impl FnMut(&mut R) -> Result<V, Error>,
) -> Result<HashMap<u32, V>, Error> {
    let count = VarUInt::read(reader)?.0 as usize;
    if count > 65_536 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "too many Bedrock actor data entries",
        ));
    }
    let mut values = HashMap::with_capacity(count.min(64));
    for _ in 0..count {
        values.insert(VarUInt::read(reader)?.0, read_value(reader)?);
    }
    Ok(values)
}

impl PacketRead for SyncedActorDataList {
    fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        read_indexed_values(reader, |reader| {
            let type_id = VarUInt::read(reader)?.0;
            if u32::from(u8::read(reader)?) != type_id {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "inconsistent Bedrock actor data type",
                ));
            }
            MetadataValue::read_for_type(reader, type_id)
        })
        .map(Self)
    }
}

#[derive(Clone)]
pub enum MetadataValue {
    Byte(i8),
    Short(i16),
    Int(i32),
    Float(f32),
    String(String),
    CompoundTag(NbtCompound),
    ItemPos(BlockPos),
    Int64(i64),
    Vec3(Vector3<f32>),
}

impl MetadataValue {
    #[must_use]
    pub const fn type_id(&self) -> u32 {
        match self {
            Self::Byte(_) => 0,
            Self::Short(_) => 1,
            Self::Int(_) => 2,
            Self::Float(_) => 3,
            Self::String(_) => 4,
            Self::CompoundTag(_) => 5,
            Self::ItemPos(_) => 6,
            Self::Int64(_) => 7,
            Self::Vec3(_) => 8,
        }
    }

    pub fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        match self {
            Self::Byte(v) => v.write(writer),
            Self::Short(v) => v.write(writer),
            Self::Int(v) => VarInt(*v).write(writer),
            Self::Float(v) => v.write(writer),
            Self::String(v) => v.write(writer),
            Self::CompoundTag(nbt) => {
                let bytes = Nbt::from(nbt.clone())
                    .write_bedrock_ordered()
                    .map_err(Error::other)?;
                writer.write_all(&bytes)
            }
            Self::ItemPos(v) => v.write(writer),
            Self::Int64(v) => VarLong(*v).write(writer),
            Self::Vec3(v) => v.write(writer),
        }
    }

    fn read_for_type<R: Read>(reader: &mut R, type_id: u32) -> Result<Self, Error> {
        Ok(match type_id {
            0 => Self::Byte(i8::read(reader)?),
            1 => Self::Short(i16::read(reader)?),
            2 => Self::Int(VarInt::read(reader)?.0),
            3 => Self::Float(f32::read(reader)?),
            4 => Self::String(String::read(reader)?),
            5 => Self::CompoundTag(NbtCompound::read(reader)?),
            6 => Self::ItemPos(BlockPos::read(reader)?),
            7 => Self::Int64(VarLong::read(reader)?.0),
            8 => Self::Vec3(Vector3::read(reader)?),
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "invalid Bedrock actor data type",
                ));
            }
        })
    }
}

#[derive(Default)]
pub struct PropertySyncData {
    pub int_entries_list: std::collections::HashMap<u32, i32>,
    pub float_entries_list: std::collections::HashMap<u32, f32>,
}

impl PacketWrite for PropertySyncData {
    fn write<W: Write>(&self, writer: &mut W) -> Result<(), Error> {
        write_indexed_values(writer, &self.int_entries_list, |writer, value| {
            VarInt(*value).write(writer)
        })?;
        write_indexed_values(writer, &self.float_entries_list, |writer, value| {
            value.write(writer)
        })
    }
}

impl PacketRead for PropertySyncData {
    fn read<R: Read>(reader: &mut R) -> Result<Self, Error> {
        let int_entries_list = read_indexed_values(reader, |reader| Ok(VarInt::read(reader)?.0))?;
        let float_entries_list = read_indexed_values(reader, f32::read)?;
        Ok(Self {
            int_entries_list,
            float_entries_list,
        })
    }
}
pub mod entity_data_key {
    pub const FLAGS: u32 = 0;
    pub const STRUCTURAL_INTEGRITY: u32 = 1;
    pub const VARIANT: u32 = 2;
    pub const COLOR_INDEX: u32 = 3;
    pub const NAME: u32 = 4;
    pub const OWNER: u32 = 5;
    pub const TARGET: u32 = 6;
    pub const AIR_SUPPLY: u32 = 7;
    pub const EFFECT_COLOR: u32 = 8;
    pub const EFFECT_AMBIENCE: u32 = 9;
    pub const JUMP_DURATION: u32 = 10;
    pub const HURT: u32 = 11;
    pub const HURT_DIRECTION: u32 = 12;
    pub const ROW_TIME_LEFT: u32 = 13;
    pub const ROW_TIME_RIGHT: u32 = 14;
    pub const VALUE: u32 = 15;
    pub const DISPLAY_TILE_RUNTIME_ID: u32 = 16;
    pub const DISPLAY_OFFSET: u32 = 17;
    pub const CUSTOM_DISPLAY: u32 = 18;
    pub const SWELL: u32 = 19;
    pub const OLD_SWELL: u32 = 20;
    pub const SWELL_DIRECTION: u32 = 21;
    pub const CHARGE_AMOUNT: u32 = 22;
    pub const CARRY_BLOCK_RUNTIME_ID: u32 = 23;
    pub const CLIENT_EVENT: u32 = 24;
    pub const USING_ITEM: u32 = 25;
    pub const PLAYER_FLAGS: u32 = 26;
    pub const PLAYER_INDEX: u32 = 27;
    pub const BED_POSITION: u32 = 28;
    pub const POWER_X: u32 = 29;
    pub const POWER_Y: u32 = 30;
    pub const POWER_Z: u32 = 31;
    pub const AUX_POWER: u32 = 32;
    pub const FISH_X: u32 = 33;
    pub const FISH_Z: u32 = 34;
    pub const FISH_ANGLE: u32 = 35;
    pub const AUX_VALUE_DATA: u32 = 36;
    pub const LEASH_HOLDER: u32 = 37;
    pub const SCALE: u32 = 38;
    pub const HAS_NPC: u32 = 39;
    pub const NPC_DATA: u32 = 40;
    pub const ACTIONS: u32 = 41;
    pub const AIR_SUPPLY_MAX: u32 = 42;
    pub const MARK_VARIANT: u32 = 43;
    pub const CONTAINER_TYPE: u32 = 44;
    pub const CONTAINER_SIZE: u32 = 45;
    pub const CONTAINER_STRENGTH_MODIFIER: u32 = 46;
    pub const BLOCK_TARGET: u32 = 47;
    pub const INVULNERABLE_TICKS: u32 = 48;
    pub const TARGET_A: u32 = 49;
    pub const TARGET_B: u32 = 50;
    pub const TARGET_C: u32 = 51;
    pub const AERIAL_ATTACK: u32 = 52;
    pub const WIDTH: u32 = 53;
    pub const HEIGHT: u32 = 54;
    pub const FUSE_TIME: u32 = 55;
    pub const SEAT_OFFSET: u32 = 56;
    pub const SEAT_LOCK_PASSENGER_ROTATION: u32 = 57;
    pub const SEAT_LOCK_PASSENGER_ROTATION_DEGREES: u32 = 58;
    pub const SEAT_ROTATION_OFFSET: u32 = 59;
    pub const SEAT_ROTATION_OFFSET_DEGREES: u32 = 60;
    pub const DATA_RADIUS: u32 = 61;
    pub const DATA_WAITING: u32 = 62;
    pub const DATA_PARTICLE: u32 = 63;
    pub const PEEK_ID: u32 = 64;
    pub const ATTACH_FACE: u32 = 65;
    pub const ATTACHED: u32 = 66;
    pub const ATTACHED_POSITION: u32 = 67;
    pub const TRADE_TARGET: u32 = 68;
    pub const CAREER: u32 = 69;
    pub const HAS_COMMAND_BLOCK: u32 = 70;
    pub const COMMAND_NAME: u32 = 71;
    pub const LAST_COMMAND_OUTPUT: u32 = 72;
    pub const TRACK_COMMAND_OUTPUT: u32 = 73;
    pub const CONTROLLING_SEAT_INDEX: u32 = 74;
    pub const STRENGTH: u32 = 75;
    pub const STRENGTH_MAX: u32 = 76;
    pub const DATA_SPELL_CASTING_COLOR: u32 = 77;
    pub const DATA_LIFETIME_TICKS: u32 = 78;
    pub const POSE_INDEX: u32 = 79;
    pub const DATA_TICK_OFFSET: u32 = 80;
    pub const ALWAYS_SHOW_NAME_TAG: u32 = 81;
    pub const COLOR_TWO_INDEX: u32 = 82;
    pub const NAME_AUTHOR: u32 = 83;
    pub const SCORE: u32 = 84;
    pub const BALLOON_ANCHOR: u32 = 85;
    pub const PUFFED_STATE: u32 = 86;
    pub const BUBBLE_TIME: u32 = 87;
    pub const AGENT: u32 = 88;
    pub const SITTING_AMOUNT: u32 = 89;
    pub const SITTING_AMOUNT_PREVIOUS: u32 = 90;
    pub const EATING_COUNTER: u32 = 91;
    pub const FLAGS_TWO: u32 = 92;
    pub const LAYING_AMOUNT: u32 = 93;
    pub const LAYING_AMOUNT_PREVIOUS: u32 = 94;
    pub const DATA_DURATION: u32 = 95;
    pub const DATA_SPAWN_TIME: u32 = 96;
    pub const DATA_CHANGE_RATE: u32 = 97;
    pub const DATA_CHANGE_ON_PICKUP: u32 = 98;
    pub const DATA_PICKUP_COUNT: u32 = 99;
    pub const INTERACT_TEXT: u32 = 100;
    pub const TRADE_TIER: u32 = 101;
    pub const MAX_TRADE_TIER: u32 = 102;
    pub const TRADE_EXPERIENCE: u32 = 103;
    pub const SKIN_ID: u32 = 104;
    pub const SPAWNING_FRAMES: u32 = 105;
    pub const COMMAND_BLOCK_TICK_DELAY: u32 = 106;
    pub const COMMAND_BLOCK_EXECUTE_ON_FIRST_TICK: u32 = 107;
    pub const AMBIENT_SOUND_INTERVAL: u32 = 108;
    pub const AMBIENT_SOUND_INTERVAL_RANGE: u32 = 109;
    pub const AMBIENT_SOUND_EVENT_NAME: u32 = 110;
    pub const FALL_DAMAGE_MULTIPLIER: u32 = 111;
    pub const NAME_RAW_TEXT: u32 = 112;
    pub const CAN_RIDE_TARGET: u32 = 113;
    pub const LOW_TIER_CURED_TRADE_DISCOUNT: u32 = 114;
    pub const HIGH_TIER_CURED_TRADE_DISCOUNT: u32 = 115;
    pub const NEARBY_CURED_TRADE_DISCOUNT: u32 = 116;
    pub const NEARBY_CURED_DISCOUNT_TIME_STAMP: u32 = 117;
    pub const HIT_BOX: u32 = 118;
    pub const IS_BUOYANT: u32 = 119;
    pub const FREEZING_EFFECT_STRENGTH: u32 = 120;
    pub const BUOYANCY_DATA: u32 = 121;
    pub const GOAT_HORN_COUNT: u32 = 122;
    pub const BASE_RUNTIME_ID: u32 = 123;
    pub const MOVEMENT_SOUND_DISTANCE_OFFSET: u32 = 124;
    pub const HEARTBEAT_INTERVAL_TICKS: u32 = 125;
    pub const HEARTBEAT_SOUND_EVENT: u32 = 126;
    pub const PLAYER_LAST_DEATH_POSITION: u32 = 127;
    pub const PLAYER_LAST_DEATH_DIMENSION: u32 = 128;
    pub const PLAYER_HAS_DIED: u32 = 129;
    pub const COLLISION_BOX: u32 = 130;
    pub const VISIBLE_MOB_EFFECTS: u32 = 131;
    pub const FILTERED_NAME: u32 = 132;
    pub const ENTER_BED_POSITION: u32 = 133;
    pub const SEAT_THIRD_PERSON_CAMERA_RADIUS: u32 = 134;
    pub const SEAT_CAMERA_RELAX_DISTANCE_SMOOTHING: u32 = 135;
    pub const AIM_ASSIST_PRIORITY_PRESET_ID: u32 = 136;
    pub const AIM_ASSIST_PRIORITY_CATEGORY_ID: u32 = 137;
    pub const AIM_ASSIST_PRIORITY_ACTOR_ID: u32 = 138;
    pub const ARROW_SHOOTER_ID: u32 = 139;
    pub const FIREWORK_DIRECTION: u32 = 140;
    pub const FIREWORK_SHOOTER_ID: u32 = 141;
}

pub mod entity_data_flag {
    pub const ON_FIRE: u32 = 0;
    pub const SNEAKING: u32 = 1;
    pub const RIDING: u32 = 2;
    pub const SPRINTING: u32 = 3;
    pub const USING_ITEM: u32 = 4;
    pub const INVISIBLE: u32 = 5;
    pub const TEMPTED: u32 = 6;
    pub const IN_LOVE: u32 = 7;
    pub const SADDLED: u32 = 8;
    pub const POWERED: u32 = 9;
    pub const IGNITED: u32 = 10;
    pub const BABY: u32 = 11;
    pub const CONVERTING: u32 = 12;
    pub const CRITICAL: u32 = 13;
    pub const SHOW_NAME: u32 = 14;
    pub const ALWAYS_SHOW_NAME: u32 = 15;
    pub const NO_AI: u32 = 16;
    pub const SILENT: u32 = 17;
    pub const WALL_CLIMBING: u32 = 18;
    pub const CLIMB: u32 = 19;
    pub const SWIM: u32 = 20;
    pub const FLY: u32 = 21;
    pub const WALK: u32 = 22;
    pub const RESTING: u32 = 23;
    pub const SITTING: u32 = 24;
    pub const ANGRY: u32 = 25;
    pub const INTERESTED: u32 = 26;
    pub const CHARGED: u32 = 27;
    pub const TAMED: u32 = 28;
    pub const ORPHANED: u32 = 29;
    pub const LEASHED: u32 = 30;
    pub const SHEARED: u32 = 31;
    pub const GLIDING: u32 = 32;
    pub const ELDER: u32 = 33;
    pub const MOVING: u32 = 34;
    pub const BREATHING: u32 = 35;
    pub const CHESTED: u32 = 36;
    pub const STACKABLE: u32 = 37;
    pub const SHOW_BOTTOM: u32 = 38;
    pub const STANDING: u32 = 39;
    pub const SHAKING: u32 = 40;
    pub const IDLING: u32 = 41;
    pub const CASTING: u32 = 42;
    pub const CHARGING: u32 = 43;
    pub const KEYBOARD_CONTROLLED: u32 = 44;
    pub const POWER_JUMP: u32 = 45;
    pub const DASH: u32 = 46;
    pub const LINGERING: u32 = 47;
    pub const HAS_COLLISION: u32 = 48;
    pub const HAS_GRAVITY: u32 = 49;
    pub const FIRE_IMMUNE: u32 = 50;
    pub const DANCING: u32 = 51;
    pub const ENCHANTED: u32 = 52;
    pub const RETURN_TRIDENT: u32 = 53;
    pub const CONTAINER_PRIVATE: u32 = 54;
    pub const TRANSFORMING: u32 = 55;
    pub const DAMAGE_NEARBY_MOBS: u32 = 56;
    pub const SWIMMING: u32 = 57;
    pub const BRIBED: u32 = 58;
    pub const PREGNANT: u32 = 59;
    pub const LAYING_EGG: u32 = 60;
    pub const PASSENGER_CAN_PICK: u32 = 61;
    pub const TRANSITION_SITTING: u32 = 62;
    pub const EATING: u32 = 63;
    pub const LAYING_DOWN: u32 = 64;
    pub const SNEEZING: u32 = 65;
    pub const TRUSTING: u32 = 66;
    pub const ROLLING: u32 = 67;
    pub const SCARED: u32 = 68;
    pub const IN_SCAFFOLDING: u32 = 69;
    pub const OVER_SCAFFOLDING: u32 = 70;
    pub const DESCEND_THROUGH_BLOCK: u32 = 71;
    pub const BLOCKING: u32 = 72;
    pub const TRANSITION_BLOCKING: u32 = 73;
    pub const BLOCKED_USING_SHIELD: u32 = 74;
    pub const BLOCKED_USING_DAMAGED_SHIELD: u32 = 75;
    pub const SLEEPING: u32 = 76;
    pub const WANTS_TO_WAKE: u32 = 77;
    pub const TRADE_INTEREST: u32 = 78;
    pub const DOOR_BREAKER: u32 = 79;
    pub const BREAKING_OBSTRUCTION: u32 = 80;
    pub const DOOR_OPENER: u32 = 81;
    pub const CAPTAIN: u32 = 82;
    pub const STUNNED: u32 = 83;
    pub const ROARING: u32 = 84;
    pub const DELAYED_ATTACK: u32 = 85;
    pub const AVOIDING_MOBS: u32 = 86;
    pub const AVOIDING_BLOCK: u32 = 87;
    pub const FACING_TARGET_TO_RANGE_ATTACK: u32 = 88;
    pub const HIDDEN_WHEN_INVISIBLE: u32 = 89;
    pub const IN_UI: u32 = 90;
    pub const STALKING: u32 = 91;
    pub const EMOTING: u32 = 92;
    pub const CELEBRATING: u32 = 93;
    pub const ADMIRING: u32 = 94;
    pub const CELEBRATING_SPECIAL: u32 = 95;
    pub const OUT_OF_CONTROL: u32 = 96;
    pub const RAM_ATTACK: u32 = 97;
    pub const PLAYING_DEAD: u32 = 98;
    pub const IN_ASCENDING_BLOCK: u32 = 99;
    pub const OVER_DESCENDING_BLOCK: u32 = 100;
    pub const CROAKING: u32 = 101;
    pub const DIGEST_MOB: u32 = 102;
    pub const JUMP_GOAL: u32 = 103;
    pub const EMERGING: u32 = 104;
    pub const SNIFFING: u32 = 105;
    pub const DIGGING: u32 = 106;
    pub const SONIC_BOOM: u32 = 107;
    pub const HAS_DASH_TIMEOUT: u32 = 108;
    pub const PUSH_TOWARDS_CLOSEST_SPACE: u32 = 109;
    pub const SCENTING: u32 = 110;
    pub const RISING: u32 = 111;
    pub const FEELING_HAPPY: u32 = 112;
    pub const SEARCHING: u32 = 113;
    pub const CRAWLING: u32 = 114;
    pub const TIMER_FLAG_1: u32 = 115;
    pub const TIMER_FLAG_2: u32 = 116;
    pub const TIMER_FLAG_3: u32 = 117;
    pub const BODY_ROTATION_BLOCKED: u32 = 118;
    pub const RENDER_WHEN_INVISIBLE: u32 = 119;
    pub const BODY_ROTATION_AXIS_ALIGNED: u32 = 120;
    pub const COLLIDABLE: u32 = 121;
    pub const WASD_AIR_CONTROLLED: u32 = 122;
    pub const DOES_SERVER_AUTH_ONLY_DISMOUNT: u32 = 123;
    pub const BODY_ROTATION_ALWAYS_FOLLOWS_HEAD: u32 = 124;
    pub const CAN_USE_VERTICAL_MOVEMENT_ACTION: u32 = 125;
    pub const ROTATION_LOCKED_TO_VEHICLE: u32 = 126;
    pub const COUNT: u32 = 127;
}

#[cfg(test)]
mod tests {
    use super::{SyncedActorDataList, entity_data_key};

    #[test]
    fn arrow_metadata_writes_the_same_bytes_in_numeric_key_order() -> Result<(), std::io::Error> {
        use super::{PacketRead, PacketWrite};

        // The five entries of a captured NoGravity arrow in arrival order.
        let captured: &[u8] = &[
            5, 92, 7, 7, 0, // flags two
            54, 3, 3, 0, 0, 0, 63, // height
            53, 3, 3, 0, 0, 0, 63, // width
            38, 3, 3, 0, 0, 128, 63, // scale
            0, 7, 7, 128, 128, 192, 128, 128, 130, 128, 1, // flags
        ];
        let mut input = captured;
        let fields = SyncedActorDataList::read(&mut input)?;
        assert!(input.is_empty());
        let expected = [
            5, 0, 7, 7, 128, 128, 192, 128, 128, 130, 128, 1, // flags
            38, 3, 3, 0, 0, 128, 63, // scale
            53, 3, 3, 0, 0, 0, 63, // width
            54, 3, 3, 0, 0, 0, 63, // height
            92, 7, 7, 0, // flags two
        ];
        let mut output = Vec::new();
        fields.write(&mut output)?;
        assert_eq!(output, expected);
        Ok(())
    }

    #[test]
    fn indexed_actor_fields_keep_all_types_across_the_inline_limit() -> Result<(), std::io::Error> {
        use super::*;

        let mut tag = NbtCompound::new();
        let mut nested = NbtCompound::new();
        for name in ["z", "b", "a"] {
            nested.put_string(name, name.into());
        }
        tag.put_compound("nested", nested);
        tag.put_int("data", -1);
        let fields = [
            (0, MetadataValue::Byte(-1)),
            (2, MetadataValue::Short(i16::MIN)),
            (5, MetadataValue::Int(i32::MIN)),
            (7, MetadataValue::Float(-0.0)),
            (11, MetadataValue::String("arrow".into())),
            (31, MetadataValue::CompoundTag(tag)),
            (127, MetadataValue::ItemPos(BlockPos::new(0, -64, 1))),
            (128, MetadataValue::Int64(i64::MIN)),
            (u32::MAX, MetadataValue::Vec3(Vector3::new(-1.0, 0.0, 1.0))),
        ];
        for len in [0, 1, 8, fields.len()] {
            let mut data = SyncedActorDataList::new();
            for (key, value) in fields[..len].iter().rev() {
                data.set(*key, value.clone());
            }
            let mut expected = vec![len as u8];
            for (key, value) in &fields[..len] {
                VarUInt(*key).write(&mut expected)?;
                expected.extend_from_slice(&[value.type_id() as u8; 2]);
                value.write(&mut expected)?;
            }
            let mut output = Vec::new();
            data.write(&mut output)?;
            assert_eq!(output, expected);
            let mut input = output.as_slice();
            let decoded = SyncedActorDataList::read(&mut input)?;
            assert!(input.is_empty());
            let mut round_trip = Vec::new();
            decoded.write(&mut round_trip)?;
            assert_eq!(round_trip, expected);
        }
        Ok(())
    }

    #[test]
    fn property_maps_keep_independent_numeric_key_order() -> Result<(), std::io::Error> {
        use super::*;

        let data = PropertySyncData {
            int_entries_list: (0..257).rev().map(|k| (k, -(k as i32))).collect(),
            float_entries_list: HashMap::from([(9, 1.5), (2, -0.5)]),
        };
        let mut output = Vec::new();
        data.write(&mut output)?;
        let mut input = output.as_slice();
        assert_eq!(VarUInt::read(&mut input)?.0, 257);
        for key in 0..257 {
            assert_eq!(VarUInt::read(&mut input)?.0, key);
            assert_eq!(VarInt::read(&mut input)?.0, -(key as i32));
        }
        assert_eq!(input, [2, 2, 0, 0, 0, 191, 9, 0, 0, 192, 63]);
        Ok(())
    }

    #[test]
    fn preserves_metadata_nbt_and_the_following_properties() {
        use super::*;

        let mut nbt = NbtCompound::new();
        nbt.put_string("key", "value".into());
        let mut actor_data = SyncedActorDataList::new();
        actor_data.set(2, MetadataValue::CompoundTag(nbt));
        let packet = CSetActorData {
            target_runtime_id: VarULong(4),
            actor_data,
            synced_properties: PropertySyncData {
                int_entries_list: HashMap::from([(7, -32)]),
                float_entries_list: HashMap::from([(8, 1.5)]),
            },
            tick: VarULong(9),
        };
        let mut encoded = Vec::new();
        packet.write(&mut encoded).unwrap();
        let mut body = encoded.as_slice();
        let decoded = CSetActorData::read(&mut body).unwrap();
        assert!(body.is_empty());
        let Some(MetadataValue::CompoundTag(nbt)) = decoded.actor_data.0.get(&2) else {
            panic!("expected a typed NBT metadata value");
        };
        assert_eq!(nbt.get_string("key"), Some("value"));
        assert_eq!(decoded.synced_properties.int_entries_list[&7], -32);
        assert_eq!(decoded.synced_properties.float_entries_list[&8], 1.5);
        assert_eq!(decoded.tick, VarULong(9));
    }

    #[test]
    fn partial_metadata_does_not_reset_flags() {
        let metadata = SyncedActorDataList::new();

        assert!(!metadata.0.contains_key(&entity_data_key::FLAGS));
        assert!(!metadata.0.contains_key(&entity_data_key::FLAGS_TWO));
        assert!(!metadata.0.contains_key(&entity_data_key::PLAYER_FLAGS));
    }

    #[test]
    fn actor_flag_sets_correct_flags_key() {
        use super::{MetadataValue, entity_data_flag};
        let mut metadata = SyncedActorDataList::new();

        metadata.set_actor_flag(entity_data_flag::BABY, true);
        metadata.set_actor_flag(entity_data_flag::SHAKING, true);

        if let Some(MetadataValue::Int64(flags)) = metadata.0.get(&entity_data_key::FLAGS) {
            assert_eq!(
                *flags & (1i64 << entity_data_flag::BABY),
                1i64 << entity_data_flag::BABY
            );
            assert_eq!(
                *flags & (1i64 << entity_data_flag::SHAKING),
                1i64 << entity_data_flag::SHAKING
            );
        } else {
            panic!("FLAGS key missing");
        }

        // Flag 64 (LAYING_DOWN) belongs to FLAGS_TWO
        metadata.set_actor_flag(entity_data_flag::LAYING_DOWN, true);
        if let Some(MetadataValue::Int64(flags_two)) = metadata.0.get(&entity_data_key::FLAGS_TWO) {
            assert_eq!(*flags_two & (1i64 << 0), 1i64 << 0);
        } else {
            panic!("FLAGS_TWO key missing");
        }
    }
}

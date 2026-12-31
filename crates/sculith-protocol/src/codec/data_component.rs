#![allow(clippy::wildcard_imports)]

use std::borrow::Cow;

use crate::codec::item_stack_seralizer::ItemStackSerializer;
use crate::codec::var_int::VarInt;
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use sculith_data::Enchantment;
use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::*;

use sculith_data::effect::StatusEffect;
use sculith_data::entity::EntityType;
use sculith_data::item::Item;
use sculith_data::jukebox_song::JukeboxSong;
use sculith_data::sound::Sound;
use sculith_data::trim_material::TrimMaterial;
use sculith_data::trim_pattern::TrimPattern;
use sculith_nbt::{compound::NbtCompound, serializer::NbtWriteHelperJava, tag::NbtTag};
use sculith_util::version::JavaMinecraftVersion;

const MAX_STATUS_EFFECTS: usize = 128;
const MAX_INITIAL_COLLECTION_SIZE: usize = 64;
const MAX_REGISTRY_LIST: usize = 65_536;
const MAX_HIDDEN: usize = 256;

fn checked_list_len(len: usize, max: usize) -> Result<i32, WritingError> {
    i32::try_from(len)
        .ok()
        .filter(|_| len <= max)
        .ok_or_else(|| WritingError::Message(format!("{len} elements exceed limit of {max}")))
}

fn read_count(seq: &mut impl NetworkReadExt, max_size: usize) -> Result<usize, ReadingError> {
    let count = seq.get_var_int()?.0;
    usize::try_from(count)
        .ok()
        .filter(|&count| count <= max_size)
        .ok_or_else(|| {
            ReadingError::TooLarge(format!("{count} elements exceeded max size of {max_size}"))
        })
}

#[must_use]
pub fn data_to_proto_sound(id_or: &IdOr<SoundEvent>) -> crate::IdOr<crate::SoundEvent> {
    match id_or {
        IdOr::Id(id) => crate::IdOr::Id(*id as u16),
        IdOr::Value(sound) => crate::IdOr::Value(crate::SoundEvent {
            sound_name: sound.sound_name.clone(),
            range: sound.range,
        }),
    }
}

#[must_use]
pub fn proto_to_data_sound(id_or: &crate::IdOr<crate::SoundEvent>) -> Option<IdOr<SoundEvent>> {
    match id_or {
        crate::IdOr::Id(id) => {
            let name = Sound::NAMES.get(*id as usize)?;
            Some(IdOr::Id(Sound::from_name(name)?))
        }
        crate::IdOr::Value(sound) => Some(IdOr::Value(SoundEvent {
            sound_name: sound.sound_name.clone(),
            range: sound.range,
        })),
    }
}

// Only numeric holder sets use registry IDs. Tags and unversioned plugin
// components retain their original names and server IDs.
trait JavaSetEntry: IDSetContent {
    fn wire_id(&self, _version: JavaMinecraftVersion) -> u16 {
        self.registry_id()
    }

    fn from_wire_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        Self::from_id(id).filter(|entry| entry.wire_id(version) == id)
    }
}

impl JavaSetEntry for StatusEffect {
    fn wire_id(&self, version: JavaMinecraftVersion) -> u16 {
        // Match PotionContentsImpl::legacy_view for both applying and removing effects.
        if self.id == Self::FREEZING.id && !version.uses_26_4_layout() {
            Self::SLOWNESS.registry_id()
        } else {
            self.registry_id()
        }
    }
}

impl JavaSetEntry for sculith_data::damage::DamageType {}

impl JavaSetEntry for Item {
    fn wire_id(&self, version: JavaMinecraftVersion) -> u16 {
        self.java_id(version)
    }

    fn from_wire_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        Self::from_java_id(id, version)
    }
}

impl JavaSetEntry for sculith_data::Block {
    fn wire_id(&self, version: JavaMinecraftVersion) -> u16 {
        sculith_data::java::block(self.registry_id(), version)
    }

    fn from_wire_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        IDSetContent::from_id(sculith_data::java::block_from_java_id(id, version)?)
    }
}

impl JavaSetEntry for EntityType {
    fn wire_id(&self, version: JavaMinecraftVersion) -> u16 {
        sculith_data::java::entity_type(self.registry_id(), version)
    }

    fn from_wire_id(id: u16, version: JavaMinecraftVersion) -> Option<&'static Self> {
        IDSetContent::from_id(sculith_data::java::entity_type_from_java_id(id, version)?)
    }
}

fn read_registry_entry<T: JavaSetEntry>(
    seq: &mut impl NetworkReadExt,
    version: Option<JavaMinecraftVersion>,
) -> Result<&'static T, ReadingError> {
    let raw = seq.get_var_int()?.0;
    let id = u16::try_from(raw)
        .map_err(|_| ReadingError::Message(format!("Invalid registry ID {raw}")))?;
    version
        .map_or_else(|| T::from_id(id), |v| T::from_wire_id(id, v))
        .ok_or_else(|| ReadingError::Message(format!("Unknown registry ID {id}")))
}

fn deserialize_idset<T: JavaSetEntry>(
    seq: &mut impl NetworkReadExt,
    version: Option<JavaMinecraftVersion>,
) -> Result<IDSet<T>, ReadingError> {
    let id_type = seq.get_var_int()?.0;

    match id_type.cmp(&0) {
        std::cmp::Ordering::Equal => {
            let tag = seq.get_str()?;
            Ok(IDSet::Tag(Cow::Owned(tag.into())))
        }
        std::cmp::Ordering::Greater => {
            let len = (id_type - 1) as usize;
            if len > MAX_REGISTRY_LIST {
                return Err(ReadingError::TooLarge("Too many registry IDs".into()));
            }
            let mut content_vec = Vec::with_capacity(len.min(MAX_INITIAL_COLLECTION_SIZE));

            for _ in 0..len {
                content_vec.push(read_registry_entry::<T>(seq, version)?);
            }
            Ok(IDSet::IDs(Cow::Owned(content_vec)))
        }
        std::cmp::Ordering::Less => Result::Err(ReadingError::Message(
            "Negative type/len VarInt in IDSet".into(),
        )),
    }
}

fn serialize_idset<C: JavaSetEntry>(
    idset: &IDSet<C>,
    seq: &mut impl NetworkWriteExt,
    version: Option<JavaMinecraftVersion>,
) -> Result<(), WritingError> {
    match idset {
        IDSet::Tag(tag) => {
            seq.write_var_int(&VarInt(0))?;
            seq.write_string(tag)
        }
        IDSet::IDs(elements) => {
            let count = checked_list_len(elements.len(), MAX_REGISTRY_LIST)? + 1;
            seq.write_var_int(&VarInt(count))?;
            for entry in elements.iter() {
                let id = version.map_or_else(|| entry.registry_id(), |v| entry.wire_id(v));
                seq.write_var_int(&VarInt(i32::from(id)))?;
            }
            Ok(())
        }
    }
}

fn deserialize_status_effects(
    seq: &mut impl NetworkReadExt,
    version: Option<JavaMinecraftVersion>,
) -> Result<Vec<StatusEffectInstance>, ReadingError> {
    let effects_len = seq.get_var_int()?.0 as usize;
    if effects_len > MAX_STATUS_EFFECTS {
        return Err(ReadingError::Message("Too many status effects".into()));
    }
    let mut custom_effects = Vec::with_capacity(effects_len);
    for _ in 0..effects_len {
        let effect = read_registry_entry::<StatusEffect>(seq, version)?;
        let effect_id = Cow::Borrowed(effect.minecraft_name);

        // Effect parameters
        let amplifier = seq.get_var_int()?.0;
        let duration = seq.get_var_int()?.0;
        let ambient = seq.get_bool()?;
        let show_particles = seq.get_bool()?;
        let show_icon = seq.get_bool()?;

        // Hidden effect (optional, recursive) - we skip it for now
        let has_hidden = seq.get_bool()?;
        if has_hidden {
            // Skip hidden effect parameters recursively
            skip_effect_parameters(seq)?;
        }

        custom_effects.push(StatusEffectInstance {
            effect_id,
            amplifier,
            duration,
            ambient,
            show_particles,
            show_icon,
        });
    }

    Ok(custom_effects)
}

fn serialize_status_effects(
    effects: &[StatusEffectInstance],
    seq: &mut impl NetworkWriteExt,
    version: Option<JavaMinecraftVersion>,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(effects.len() as i32))?;

    for effect in effects {
        let status = StatusEffect::from_minecraft_name(&effect.effect_id).ok_or_else(|| {
            WritingError::Message(format!("Invalid status effect: {}", effect.effect_id))
        })?;
        let id = version.map_or_else(|| status.registry_id(), |v| status.wire_id(v));
        seq.write_var_int(&VarInt(i32::from(id)))?;
        // Effect parameters
        seq.write_var_int(&VarInt::from(effect.amplifier))?;
        seq.write_var_int(&VarInt::from(effect.duration))?;
        seq.write_bool(effect.ambient)?;
        seq.write_bool(effect.show_particles)?;
        seq.write_bool(effect.show_icon)?;
        // No hidden effect for now
        seq.write_bool(false)?;
    }
    Ok(())
}

fn read_sound_holder(
    seq: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
) -> Result<IdOr<SoundEvent>, ReadingError> {
    let holder = seq.get_var_int()?.0;
    if holder == 0 {
        return Ok(IdOr::Value(SoundEvent {
            sound_name: seq.get_str()?.into(),
            range: seq.get_option(NetworkReadExt::get_f32)?,
        }));
    }
    // Validate the entire VarInt before any narrowing. The same number can
    // refer to different sounds in the wire and server registries.
    let wire = holder
        .checked_sub(1)
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| ReadingError::Message("Invalid sound holder".into()))?;
    if let Some(local) = sculith_data::java::sound_from_java_id(wire, version)
        && let Some(&sound) = Sound::slice().get(usize::from(local))
    {
        return Ok(IdOr::Id(sound));
    }
    let name = sculith_data::java::extra_sound_name(wire, version)
        .ok_or_else(|| ReadingError::Message("Unknown sound holder".into()))?;
    Ok(IdOr::Value(SoundEvent::new(name.into(), None)))
}

fn deserialize_consume_effect(
    seq: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<ConsumeEffect, ReadingError> {
    let effect_type = seq.get_var_int()?.0;
    match effect_type {
        0 => {
            let effects = Cow::Owned(deserialize_status_effects(seq, context.version)?);
            let probability = seq.get_f32()?;
            Ok(ConsumeEffect::ApplyEffects((effects, probability)))
        }
        1 => {
            let idset = deserialize_idset(seq, context.version)?;
            Ok(ConsumeEffect::RemoveEffects(idset))
        }
        2 => Ok(ConsumeEffect::ClearAllEffects),
        3 => {
            let diameter = seq.get_f32()?;
            Ok(ConsumeEffect::TeleportRandomly(diameter))
        }
        4 => Ok(ConsumeEffect::PlaySound(read_sound_holder(
            seq,
            context.registry(),
        )?)),
        _ => Err(ReadingError::Message(
            "Invalid effect_type in ConsumeEffect".into(),
        )),
    }
}

fn serialize_consume_effect(
    consume_effect: &ConsumeEffect,
    seq: &mut impl NetworkWriteExt,
    context: ComponentContext,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(consume_effect.registry_id() as i32))?;
    match consume_effect {
        ConsumeEffect::ApplyEffects((effects, probability)) => {
            serialize_status_effects(effects, seq, context.version)?;
            seq.write_f32(*probability)?;
        }
        ConsumeEffect::RemoveEffects(idset) => serialize_idset(idset, seq, context.version)?,
        ConsumeEffect::ClearAllEffects => (),
        ConsumeEffect::TeleportRandomly(diameter) => seq.write_f32(*diameter)?,
        ConsumeEffect::PlaySound(id_or) => {
            data_to_proto_sound(id_or).write_sound(seq, context.registry())?;
        }
    }
    Ok(())
}

fn write_consume_effects(
    effects: &[ConsumeEffect],
    seq: &mut impl NetworkWriteExt,
    context: ComponentContext,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(effects.len() as i32))?;
    for effect in effects {
        serialize_consume_effect(effect, seq, context)?;
    }
    Ok(())
}

fn read_consume_effects(
    seq: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<Cow<'static, [ConsumeEffect]>, ReadingError> {
    const MAX_CONSUME_EFFECTS: usize = 256;
    let len = read_count(seq, MAX_CONSUME_EFFECTS)?;
    let mut effects = Vec::with_capacity(len);
    for _ in 0..len {
        effects.push(deserialize_consume_effect(seq, context)?);
    }
    Ok(Cow::Owned(effects))
}

// Wasm components use stable server IDs. Only network traffic should apply
// the Java registry or its fallbacks, including inside nested templates.
#[derive(Clone, Copy, Default)]
pub(super) struct ComponentContext {
    pub(super) version: Option<JavaMinecraftVersion>,
    depth: u8,
}

const MAX_TEMPLATE_DEPTH: u8 = 16;
const MAX_BUNDLE_ITEMS: usize = 64;
const MAX_CONTAINER_SLOTS: usize = 256;

impl ComponentContext {
    pub(super) const fn java(version: JavaMinecraftVersion) -> Self {
        Self {
            version: Some(version),
            depth: 0,
        }
    }

    pub(super) const fn registry(self) -> JavaMinecraftVersion {
        match self.version {
            Some(version) => version,
            None => JavaMinecraftVersion::V_26_3,
        }
    }

    pub(super) fn supports(self, id: DataComponent) -> bool {
        id != DataComponent::DispenseBehavior
            || self
                .version
                .is_none_or(JavaMinecraftVersion::uses_26_4_layout)
    }

    pub(super) fn decode_id(self, wire: u8) -> Option<DataComponent> {
        self.version.map_or_else(
            || DataComponent::try_from_id(wire),
            |version| DataComponent::from_java_id(wire, version),
        )
    }

    const fn nested(self) -> Option<Self> {
        if self.depth >= MAX_TEMPLATE_DEPTH {
            return None;
        }
        Some(Self {
            depth: self.depth + 1,
            ..self
        })
    }
}

trait VersionedComponentCodec: DataComponentImpl + Sized {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError>;
    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError>;
}

pub(crate) trait DataComponentCodec<Impl: DataComponentImpl> {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError>;
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Impl, ReadingError>;
}

impl<T: VersionedComponentCodec> DataComponentCodec<T> for T {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_versioned(seq, ComponentContext::default())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Self::read_versioned(seq, ComponentContext::default())
    }
}

impl DataComponentCodec<Self> for MaxStackSizeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.size))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let size = u8::try_from(seq.get_var_int()?.0)
            .map_err(|_| ReadingError::Message("No MaxStackSize VarInt!".into()))?;
        Ok(Self { size })
    }
}

impl DataComponentCodec<Self> for DamageImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.damage))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let damage = seq.get_var_int()?.0;
        Ok(Self { damage })
    }
}

impl DataComponentCodec<Self> for RepairCostImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.cost))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let cost = seq.get_var_int()?.0;
        Ok(Self { cost })
    }
}

impl DataComponentCodec<Self> for EnchantmentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.enchantment.len() as i32))?;
        for (enc, level) in self.enchantment.iter() {
            seq.write_var_int(&VarInt::from(enc.id))?;
            seq.write_var_int(&VarInt::from(*level))?;
        }
        Ok(())
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_ENCHANTMENTS: usize = 256;

        let len = seq.get_var_int()?.0 as usize;
        if len > MAX_ENCHANTMENTS {
            return Err(ReadingError::Message("Too many enchantments".into()));
        }
        let mut enc = Vec::with_capacity(len);
        for _ in 0..len {
            let id = seq.get_var_int()?.0 as u8;
            let level = seq.get_var_int()?.0;
            if !(1..=MAX_ENCHANTMENT_LEVEL).contains(&level) {
                return Err(ReadingError::Message(format!(
                    "Enchantment level {level} out of range"
                )));
            }
            enc.push((
                Enchantment::from_id(id).ok_or(ReadingError::Message(
                    "EnchantmentsImpl Enchantment VarInt Incorrect!".into(),
                ))?,
                level,
            ));
        }
        Ok(Self {
            enchantment: Cow::from(enc),
        })
    }
}

impl DataComponentCodec<Self> for UnbreakableImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }
    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for ItemModelImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.id)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_str()?;
        Ok(Self {
            id: Cow::Owned(id.into()),
        })
    }
}

impl DataComponentCodec<Self> for CustomNameImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut bytes = Vec::new();
        NbtTag::String(self.name.clone().get_text().into_boxed_str())
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|e| WritingError::Message(e.to_string()))?;
        seq.write_slice(&bytes)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq.get_nbt_with_version(&sculith_util::version::JavaMinecraftVersion::V_26_2)?;
        let name = tag.as_ref().map_or_else(
            sculith_util::text::TextComponent::empty,
            sculith_util::text::TextComponent::from_nbt,
        );
        Ok(Self { name })
    }
}

impl DataComponentCodec<Self> for LoreImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.lines.len() as i32))?;
        for line in &self.lines {
            seq.write_slice(
                &line.encode_for_version(&sculith_util::version::JavaMinecraftVersion::V_26_2),
            )?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // TODO: Could probably be extracted?
        const MAX_LORE_LINES: i32 = 256;

        let count = seq.get_var_int()?.0;
        if !(0..=MAX_LORE_LINES).contains(&count) {
            return Err(ReadingError::Message(format!(
                "LoreImpl line count {count} is out of bounds (0-{MAX_LORE_LINES})"
            )));
        }

        let mut lines = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let tag =
                seq.get_nbt_with_version(&sculith_util::version::JavaMinecraftVersion::V_26_2)?;
            let text = tag.as_ref().map_or_else(
                sculith_util::text::TextComponent::empty,
                sculith_util::text::TextComponent::from_nbt,
            );
            lines.push(text);
        }
        Ok(Self { lines })
    }
}

impl DataComponentCodec<Self> for ItemNameImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut name = sculith_nbt::compound::NbtCompound::new();
        name.put_string("translate", self.name.to_string());
        let mut bytes = Vec::new();
        NbtTag::Compound(name)
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|error| WritingError::Message(error.to_string()))?;
        seq.write_slice(&bytes)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq.get_nbt_with_version(&sculith_util::version::JavaMinecraftVersion::V_26_2)?;
        let name = match tag {
            Some(NbtTag::Compound(c)) => c
                .get_string("translate")
                .or_else(|| c.get_string("text"))
                .unwrap_or("")
                .to_string(),
            Some(NbtTag::String(s)) => s.to_string(),
            Some(t) => sculith_util::text::TextComponent::from_nbt(&t).get_text(),
            None => String::new(),
        };
        Ok(Self {
            name: Cow::Owned(name),
        })
    }
}

impl DataComponentCodec<Self> for DyedColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_i32(self.rgb)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            rgb: seq.get_i32()?,
        })
    }
}

impl DataComponentCodec<Self> for SuspiciousStewEffectsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let effect_count = i32::try_from(self.effects.len())
            .map_err(|_| WritingError::Message("Too many suspicious stew effects".into()))?;
        seq.write_var_int(&VarInt(effect_count))?;
        for effect in self.effects.iter() {
            let id = StatusEffect::from_minecraft_name(&effect.effect)
                .ok_or_else(|| WritingError::Message("Unknown suspicious stew effect".into()))?
                .id;
            seq.write_var_int(&VarInt(i32::from(id)))?;
            seq.write_var_int(&VarInt(effect.duration))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_EFFECTS: i32 = 128;

        let count = seq.get_var_int()?.0;
        if !(0..=MAX_EFFECTS).contains(&count) {
            return Err(ReadingError::Message(
                "Invalid suspicious stew effect count".into(),
            ));
        }

        let mut effects =
            Vec::with_capacity(usize::try_from(count).map_err(|_| {
                ReadingError::Message("Invalid suspicious stew effect count".into())
            })?);
        for _ in 0..count {
            let id = u16::try_from(seq.get_var_int()?.0)
                .map_err(|_| ReadingError::Message("Invalid suspicious stew effect id".into()))?;
            let effect = StatusEffect::from_id(id)
                .ok_or_else(|| ReadingError::Message("Unknown suspicious stew effect id".into()))?;
            let duration = seq.get_var_int()?.0;
            effects.push(SuspiciousStewEffect {
                effect: Cow::Borrowed(effect.minecraft_name),
                duration,
            });
        }
        Ok(Self {
            effects: Cow::Owned(effects),
        })
    }
}

impl DataComponentCodec<Self> for CustomDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut bytes = Vec::new();
        NbtTag::Compound(self.data.clone())
            .serialize(&mut NbtWriteHelperJava::new(&mut bytes))
            .map_err(|e| WritingError::Message(e.to_string()))?;
        seq.write_slice(&bytes)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let data = seq
            .get_compound_nbt_with_version(&sculith_util::version::JavaMinecraftVersion::V_26_2)?
            .unwrap_or_else(sculith_nbt::compound::NbtCompound::new);
        Ok(Self { data })
    }
}

impl VersionedComponentCodec for ConsumableImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_f32(self.consume_seconds)?;
        seq.write_var_int(&VarInt(self.animation as i32))?;
        data_to_proto_sound(&self.sound_event).write_sound(seq, context.registry())?;
        seq.write_bool(self.consume_particles)?;
        write_consume_effects(&self.effects, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let consume_seconds = seq.get_f32()?;
        let animation_id = seq.get_var_int()?;

        let animation: ConsumeAnimation = animation_id
            .0
            .try_into()
            .map_err(|()| ReadingError::Message("Invalid ConsumableImpl animation id!".into()))?;
        let sound_event = read_sound_holder(seq, context.registry())?;
        let consume_particles = seq.get_bool()?;
        let effects = read_consume_effects(seq, context)?;

        Ok(Self {
            consume_seconds,
            animation,
            sound_event,
            consume_particles,
            effects,
        })
    }
}

impl VersionedComponentCodec for EquippableImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(self.slot.get_slot_index()))?;
        data_to_proto_sound(&self.equip_sound).write_sound(seq, context.registry())?;

        seq.write_bool(self.asset_id.is_some())?;
        if let Some(asset) = &self.asset_id {
            seq.write_string(asset)?;
        }

        seq.write_bool(self.camera_overlay.is_some())?;
        if let Some(overlay) = &self.camera_overlay {
            seq.write_string(overlay)?;
        }

        seq.write_bool(self.allowed_entities.is_some())?;
        if let Some(allowed) = &self.allowed_entities {
            serialize_idset(allowed, seq, context.version)?;
        }

        seq.write_bool(self.dispensable)?;
        seq.write_bool(self.swappable)?;
        seq.write_bool(self.damage_on_hurt)?;
        seq.write_bool(self.equip_on_interact)?;
        seq.write_bool(self.can_be_sheared)?;
        data_to_proto_sound(&self.shearing_sound).write_sound(seq, context.registry())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let slot_index = seq.get_var_int()?.0;
        let slot = EquipmentSlot::from_slot_index(slot_index).ok_or(ReadingError::Message(
            format!("Invalid equipment slot index {slot_index}"),
        ))?;
        let equip_sound = read_sound_holder(seq, context.registry())?;

        let asset_id = if seq.get_bool()? {
            Some(Cow::Owned(seq.get_str()?.into()))
        } else {
            None
        };

        let camera_overlay = if seq.get_bool()? {
            Some(Cow::Owned(seq.get_str()?.into()))
        } else {
            None
        };

        let has_allowed_entities = seq.get_bool()?;

        let allowed_entities: Option<IDSet<EntityType>> = if has_allowed_entities {
            Some(deserialize_idset(seq, context.version)?)
        } else {
            None
        };

        let dispensable = seq.get_bool()?;
        let swappable = seq.get_bool()?;
        let damage_on_hurt = seq.get_bool()?;
        let equip_on_interact = seq.get_bool()?;
        let can_be_sheared = seq.get_bool()?;
        let shearing_sound = read_sound_holder(seq, context.registry())?;

        Ok(Self {
            slot,
            equip_sound,
            asset_id,
            camera_overlay,
            allowed_entities,
            dispensable,
            swappable,
            damage_on_hurt,
            equip_on_interact,
            can_be_sheared,
            shearing_sound,
        })
    }
}

impl DataComponentCodec<Self> for PotionContentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Potion ID (optional)
        if let Some(potion_id) = self.potion_id {
            seq.write_bool(true)?;
            seq.write_var_int(&VarInt::from(potion_id))?;
        } else {
            seq.write_bool(false)?;
        }

        // Custom color (optional)
        if let Some(color) = self.custom_color {
            seq.write_bool(true)?;
            seq.write_i32(color)?;
        } else {
            seq.write_bool(false)?;
        }

        // Custom effects list
        serialize_status_effects(&self.custom_effects, seq, None)?;

        // Custom name (optional)
        if let Some(name) = &self.custom_name {
            seq.write_bool(true)?;
            seq.write_string(name.as_str())?;
        } else {
            seq.write_bool(false)?;
        }

        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Potion ID (optional)
        let has_potion = seq.get_bool()?;
        let potion_id = has_potion
            .then(|| seq.get_var_int().map(|value| value.0))
            .transpose()?;

        // Custom color (optional)
        let has_color = seq.get_bool()?;
        let custom_color = has_color.then(|| seq.get_i32()).transpose()?;

        // Custom effects list
        let custom_effects = deserialize_status_effects(seq, None)?;

        // Custom name (optional)
        let has_name = seq.get_bool()?;
        let custom_name = has_name
            .then(|| seq.get_str().map(String::from))
            .transpose()?;

        Ok(Self {
            potion_id,
            custom_color,
            custom_effects,
            custom_name,
        })
    }
}

/// Helper to skip hidden effect parameters iteratively with a depth cap
fn skip_effect_parameters(seq: &mut impl NetworkReadExt) -> Result<(), ReadingError> {
    const MAX_EFFECT_DEPTH: usize = 32;
    let mut depth = 0;
    loop {
        // amplifier
        seq.get_var_int()?;
        // duration
        seq.get_var_int()?;
        // ambient
        seq.get_bool()?;
        // show_particles
        seq.get_bool()?;
        // show_icon
        seq.get_bool()?;
        // has_hidden
        let has_hidden = seq.get_bool()?;
        if !has_hidden {
            break;
        }
        depth += 1;
        if depth > MAX_EFFECT_DEPTH {
            return Err(ReadingError::TooLarge(
                "Potion effect hidden depth exceeded".into(),
            ));
        }
    }
    Ok(())
}

impl DataComponentCodec<Self> for FireworkExplosionImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Shape (VarInt enum)
        seq.write_var_int(&VarInt::from(self.shape.to_id()))?;
        // Colors list
        seq.write_var_int(&VarInt::from(self.colors.len() as i32))?;
        for color in &self.colors {
            seq.write_i32(*color)?;
        }
        // Fade colors list
        seq.write_var_int(&VarInt::from(self.fade_colors.len() as i32))?;
        for color in &self.fade_colors {
            seq.write_i32(*color)?;
        }
        // hasTrail
        seq.write_bool(self.has_trail)?;
        // hasTwinkle
        seq.write_bool(self.has_twinkle)?;
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Needs a length cap during deserialization to prevent OOM from malicious packets
        // Vanilla doesn't have any limits (Integer.MAX_VALUE is technically a limit but not enforced in practice)
        const MAX_COLORS: usize = 256;
        const MAX_FADE_COLORS: usize = 256;

        // Shape (VarInt enum)
        let shape_id = seq.get_var_int()?.0;
        let shape = FireworkExplosionShape::from_id(shape_id).ok_or(ReadingError::Message(
            "Invalid FireworkExplosionShape id!".into(),
        ))?;

        // Colors list
        let colors_len = seq.get_var_int()?.0 as usize;
        if colors_len > MAX_COLORS {
            return Err(ReadingError::Message(format!(
                "FireworkExplosionImpl colors_len {colors_len} exceeds maximum of {MAX_COLORS}"
            )));
        }
        let mut colors = Vec::with_capacity(colors_len);
        for _ in 0..colors_len {
            let color = seq.get_i32()?;
            colors.push(color);
        }

        // Fade colors list
        let fade_colors_len = seq.get_var_int()?.0 as usize;
        if fade_colors_len > MAX_FADE_COLORS {
            return Err(ReadingError::Message(format!(
                "FireworkExplosionImpl fade_colors_len {fade_colors_len} exceeds maximum of {MAX_FADE_COLORS}"
            )));
        }
        let mut fade_colors = Vec::with_capacity(fade_colors_len);
        for _ in 0..fade_colors_len {
            let color = seq.get_i32()?;
            fade_colors.push(color);
        }

        // hasTrail
        let has_trail = seq.get_bool()?;

        // hasTwinkle
        let has_twinkle = seq.get_bool()?;

        Ok(Self::new(
            shape,
            colors,
            fade_colors,
            has_trail,
            has_twinkle,
        ))
    }
}

impl DataComponentCodec<Self> for FireworksImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Flight duration (VarInt)
        seq.write_var_int(&VarInt::from(self.flight_duration))?;
        // Explosions list
        seq.write_var_int(&VarInt::from(self.explosions.len() as i32))?;
        for explosion in &self.explosions {
            explosion.serialize(seq)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        // Needs a length cap during deserialization to prevent OOM from malicious packets
        // Vanilla doesn't have any limits
        const MAX_EXPLOSIONS: usize = 256;
        // Vanilla restricts to 0-255 (UNSIGNED_BYTE in data component codec) (do not trust client NBT to limit it)
        const MAX_FLIGHT_DURATION: i32 = 255;

        // Flight duration
        let flight_duration = seq.get_var_int()?.0;
        if !(0..=MAX_FLIGHT_DURATION).contains(&flight_duration) {
            return Err(ReadingError::Message(format!(
                "FireworksImpl flight_duration {flight_duration} is out of bounds (0-{MAX_FLIGHT_DURATION})"
            )));
        }

        // Explosions list
        let explosions_len = seq.get_var_int()?.0 as usize;
        if explosions_len > MAX_EXPLOSIONS {
            return Err(ReadingError::Message(format!(
                "FireworksImpl explosions_len {explosions_len} exceeds maximum of {MAX_EXPLOSIONS}"
            )));
        }
        let mut explosions = Vec::with_capacity(explosions_len);
        for _ in 0..explosions_len {
            // Recursively deserialize each explosion
            let explosion = FireworkExplosionImpl::deserialize(seq)?;
            explosions.push(explosion);
        }

        Ok(Self::new(flight_duration, explosions))
    }
}

impl DataComponentCodec<Self> for StoredEnchantmentsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.enchantment.len() as i32))?;
        for (enc, level) in self.enchantment.iter() {
            seq.write_var_int(&VarInt::from(enc.id))?;
            seq.write_var_int(&VarInt::from(*level))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_ENCHANTMENTS: usize = 256;

        let len = seq.get_var_int()?.0 as usize;

        if len > MAX_ENCHANTMENTS {
            return Err(ReadingError::Message("Too many enchantments".into()));
        }

        let mut stored_enchantments = Vec::with_capacity(len);
        for _ in 0..len {
            let id = seq.get_var_int()?.0 as u8;
            let level = seq.get_var_int()?.0;
            if !(1..=MAX_ENCHANTMENT_LEVEL).contains(&level) {
                return Err(ReadingError::Message(format!(
                    "Enchantment level {level} out of range"
                )));
            }
            stored_enchantments.push((
                Enchantment::from_id(id).ok_or(ReadingError::Message(
                    "StoredEnchantmentsImpl Enchantment VarInt Incorrect!".into(),
                ))?,
                level,
            ));
        }
        Ok(Self {
            enchantment: Cow::from(stored_enchantments),
        })
    }
}

impl VersionedComponentCodec for RepairableImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        serialize_idset(&self.items, seq, context.version)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        Ok(Self {
            items: deserialize_idset(seq, context.version)?,
        })
    }
}

impl DataComponentCodec<Self> for SwingAnimationImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.animation_type.to_id()))?;
        seq.write_var_int(&VarInt::from(self.duration))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let animation_type = SwingAnimationType::from_id(type_id).ok_or_else(|| {
            ReadingError::Message(format!("Invalid SwingAnimationType id {type_id}"))
        })?;
        let duration = seq.get_var_int()?.0;
        Ok(Self {
            animation_type,
            duration,
        })
    }
}

impl DataComponentCodec<Self> for RarityImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.rarity.to_id()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let rarity = Rarity::from_id(id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid Rarity id {id}")))?;
        Ok(Self { rarity })
    }
}

pub fn deserialize(
    id: DataComponent,
    seq: &mut impl NetworkReadExt,
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    read_component(id, seq, ComponentContext::default())
}

#[allow(clippy::too_many_lines)]
pub(super) fn read_component(
    id: DataComponent,
    seq: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    if let Some(version) = context.version
        && id == DataComponent::JukeboxPlayable
    {
        return Ok(read_jukebox(seq, version)?.to_dyn());
    }
    match id {
        DataComponent::DispenseBehavior => Ok(read_dispense_behavior(seq)?.to_dyn()),
        DataComponent::CustomData => Ok(CustomDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MaxStackSize => Ok(MaxStackSizeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MaxDamage => Ok(MaxDamageImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Damage => Ok(DamageImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Unbreakable => Ok(UnbreakableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::UseEffects => Ok(UseEffectsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CustomName => Ok(CustomNameImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MinimumAttackCharge => {
            Ok(MinimumAttackChargeImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::DamageType => Ok(DamageTypeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ItemName => Ok(ItemNameImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ItemModel => Ok(ItemModelImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Lore => Ok(LoreImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Rarity => Ok(RarityImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Enchantments => Ok(EnchantmentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CanPlaceOn => Ok(CanPlaceOnImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::CanBreak => Ok(CanBreakImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::AttributeModifiers => Ok(AttributeModifiersImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CustomModelData => Ok(CustomModelDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TooltipDisplay => {
            Ok(TooltipDisplayImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::RepairCost => Ok(RepairCostImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CreativeSlotLock => Ok(CreativeSlotLockImpl::deserialize(seq)?.to_dyn()),
        DataComponent::EnchantmentGlintOverride => {
            Ok(EnchantmentGlintOverrideImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::IntangibleProjectile => {
            Ok(IntangibleProjectileImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::Food => Ok(FoodImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Consumable => Ok(ConsumableImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::UseRemainder => Ok(UseRemainderImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::UseCooldown => Ok(UseCooldownImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DamageResistant => Ok(DamageResistantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Tool => Ok(ToolImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::Weapon => Ok(WeaponImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AttackRange => Ok(AttackRangeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Enchantable => Ok(EnchantableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Equippable => Ok(EquippableImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::Repairable => Ok(RepairableImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::Glider => Ok(GliderImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TooltipStyle => Ok(TooltipStyleImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DeathProtection => {
            Ok(DeathProtectionImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::BlocksAttacks => {
            Ok(BlocksAttacksImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::PiercingWeapon => {
            Ok(PiercingWeaponImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::KineticWeapon => {
            Ok(KineticWeaponImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::AttackAnimation => Ok(SwingAnimationImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AdditionalTradeCost => {
            Ok(AdditionalTradeCostImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::StoredEnchantments => Ok(StoredEnchantmentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Dye => Ok(DyeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DyedColor => Ok(DyedColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapId => Ok(MapIdImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapDecorations => Ok(MapDecorationsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MapPostProcessing => Ok(MapPostProcessingImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChargedProjectiles => {
            Ok(ChargedProjectilesImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::BundleContents => {
            Ok(BundleContentsImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::PotionContents => Ok(PotionContentsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PotionDurationScale => {
            Ok(PotionDurationScaleImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::SuspiciousStewEffects => {
            Ok(SuspiciousStewEffectsImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::WritableBookContent => {
            Ok(WritableBookContentImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::WrittenBookContent => Ok(WrittenBookContentImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Trim => Ok(TrimImpl::deserialize(seq)?.to_dyn()),
        DataComponent::DebugStickState => Ok(DebugStickStateImpl::deserialize(seq)?.to_dyn()),
        DataComponent::EntityData => Ok(EntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BucketEntityData => Ok(BucketEntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BlockEntityData => Ok(BlockEntityDataImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Instrument => Ok(InstrumentImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ProvidesTrimMaterial => {
            Ok(ProvidesTrimMaterialImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::OminousBottleAmplifier => {
            Ok(OminousBottleAmplifierImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::JukeboxPlayable => Ok(JukeboxPlayableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ProvidesBannerPatterns => {
            Ok(ProvidesBannerPatternsImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::Recipes => Ok(RecipesImpl::deserialize(seq)?.to_dyn()),
        DataComponent::LodestoneTracker => Ok(LodestoneTrackerImpl::deserialize(seq)?.to_dyn()),
        DataComponent::FireworkExplosion => Ok(FireworkExplosionImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Fireworks => Ok(FireworksImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Profile => Ok(ProfileImpl::deserialize(seq)?.to_dyn()),
        DataComponent::NoteBlockSound => Ok(NoteBlockSoundImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BannerPatterns => Ok(BannerPatternsImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BaseColor => Ok(BaseColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PotDecorations => {
            Ok(PotDecorationsImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::Container => Ok(ContainerImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::BlockState => Ok(BlockStateImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Bees => Ok(BeesImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SulfurCubeContent => {
            Ok(SulfurCubeContentImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::Lock => Ok(LockImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ContainerLoot => Ok(ContainerLootImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BreakSound => Ok(BreakSoundImpl::read_versioned(seq, context)?.to_dyn()),
        DataComponent::VillagerVariant => Ok(VillagerVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfVariant => Ok(WolfVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfSoundVariant => Ok(WolfSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::WolfCollar => Ok(WolfCollarImpl::deserialize(seq)?.to_dyn()),
        DataComponent::FoxVariant => Ok(FoxVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SalmonSize => Ok(SalmonSizeImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ParrotVariant => Ok(ParrotVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::TropicalFishPattern => {
            Ok(TropicalFishPatternImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::TropicalFishBaseColor => {
            Ok(TropicalFishBaseColorImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::TropicalFishPatternColor => {
            Ok(TropicalFishPatternColorImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::MooshroomVariant => Ok(MooshroomVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::RabbitVariant => Ok(RabbitVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PigVariant => Ok(PigVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PigSoundVariant => Ok(PigSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CowVariant => Ok(CowVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CowSoundVariant => Ok(CowSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChickenVariant => Ok(ChickenVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ChickenSoundVariant => {
            Ok(ChickenSoundVariantImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::ZombieNautilusVariant => {
            Ok(ZombieNautilusVariantImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::FrogVariant => Ok(FrogVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::HorseVariant => Ok(HorseVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::PaintingVariant => Ok(PaintingVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::LlamaVariant => Ok(LlamaVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::AxolotlVariant => Ok(AxolotlVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatVariant => Ok(CatVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatSoundVariant => Ok(CatSoundVariantImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CatCollar => Ok(CatCollarImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SheepColor => Ok(SheepColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::ShulkerColor => Ok(ShulkerColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::InteractAnimation => Ok(InteractAnimationImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BlockTransformer => Ok(BlockTransformerImpl::deserialize(seq)?.to_dyn()),
        DataComponent::VillagerFood => Ok(VillagerFoodImpl::deserialize(seq)?.to_dyn()),
        DataComponent::MobVisibility => {
            Ok(MobVisibilityImpl::read_versioned(seq, context)?.to_dyn())
        }
        DataComponent::ProvidesPotteryPattern => {
            Ok(ProvidesPotteryPatternImpl::deserialize(seq)?.to_dyn())
        }
        DataComponent::SignTextFront => Ok(SignTextFrontImpl::deserialize(seq)?.to_dyn()),
        DataComponent::SignTextBack => Ok(SignTextBackImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CushionColor => Ok(CushionColorImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Compostable => Ok(CompostableImpl::deserialize(seq)?.to_dyn()),
        DataComponent::CookingFuel => Ok(CookingFuelImpl::deserialize(seq)?.to_dyn()),
        DataComponent::BrewingFuel => Ok(BrewingFuelImpl::deserialize(seq)?.to_dyn()),
        DataComponent::Waxed => Ok(WaxedImpl::deserialize(seq)?.to_dyn()),
    }
}

pub(super) fn deserialize_for_version(
    id: DataComponent,
    seq: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    read_component(id, seq, ComponentContext::java(version))
}

pub(super) fn serialize_for_version(
    id: DataComponent,
    value: &dyn DataComponentImpl,
    seq: &mut impl NetworkWriteExt,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write_component(id, value, seq, ComponentContext::java(version))
}

pub fn serialize(
    id: DataComponent,
    value: &dyn DataComponentImpl,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    write_component(id, value, seq, ComponentContext::default())
}

#[allow(clippy::too_many_lines)]
pub(super) fn write_component(
    id: DataComponent,
    value: &dyn DataComponentImpl,
    seq: &mut impl NetworkWriteExt,
    context: ComponentContext,
) -> Result<(), WritingError> {
    if let Some(version) = context.version {
        if id == DataComponent::JukeboxPlayable {
            return write_jukebox(get::<JukeboxPlayableImpl>(value), seq, version);
        }
        if version < JavaMinecraftVersion::V_26_4 && id == DataComponent::PotionContents {
            return get::<PotionContentsImpl>(value)
                .legacy_view()
                .serialize(seq);
        }
    }
    match id {
        DataComponent::DispenseBehavior => {
            write_dispense_behavior(get::<DispenseBehaviorImpl>(value), seq)
        }
        DataComponent::CustomData => get::<CustomDataImpl>(value).serialize(seq),
        DataComponent::MaxStackSize => get::<MaxStackSizeImpl>(value).serialize(seq),
        DataComponent::MaxDamage => get::<MaxDamageImpl>(value).serialize(seq),
        DataComponent::Damage => get::<DamageImpl>(value).serialize(seq),
        DataComponent::Unbreakable => get::<UnbreakableImpl>(value).serialize(seq),
        DataComponent::UseEffects => get::<UseEffectsImpl>(value).serialize(seq),
        DataComponent::CustomName => get::<CustomNameImpl>(value).serialize(seq),
        DataComponent::MinimumAttackCharge => get::<MinimumAttackChargeImpl>(value).serialize(seq),
        DataComponent::DamageType => get::<DamageTypeImpl>(value).serialize(seq),
        DataComponent::ItemName => get::<ItemNameImpl>(value).serialize(seq),
        DataComponent::ItemModel => get::<ItemModelImpl>(value).serialize(seq),
        DataComponent::Lore => get::<LoreImpl>(value).serialize(seq),
        DataComponent::Rarity => get::<RarityImpl>(value).serialize(seq),
        DataComponent::Enchantments => get::<EnchantmentsImpl>(value).serialize(seq),
        DataComponent::CanPlaceOn => get::<CanPlaceOnImpl>(value).write_versioned(seq, context),
        DataComponent::CanBreak => get::<CanBreakImpl>(value).write_versioned(seq, context),
        DataComponent::AttributeModifiers => get::<AttributeModifiersImpl>(value).serialize(seq),
        DataComponent::CustomModelData => get::<CustomModelDataImpl>(value).serialize(seq),
        DataComponent::TooltipDisplay => {
            get::<TooltipDisplayImpl>(value).write_versioned(seq, context)
        }
        DataComponent::RepairCost => get::<RepairCostImpl>(value).serialize(seq),
        DataComponent::CreativeSlotLock => get::<CreativeSlotLockImpl>(value).serialize(seq),
        DataComponent::EnchantmentGlintOverride => {
            get::<EnchantmentGlintOverrideImpl>(value).serialize(seq)
        }
        DataComponent::IntangibleProjectile => {
            get::<IntangibleProjectileImpl>(value).serialize(seq)
        }
        DataComponent::Food => get::<FoodImpl>(value).serialize(seq),
        DataComponent::Consumable => get::<ConsumableImpl>(value).write_versioned(seq, context),
        DataComponent::UseRemainder => get::<UseRemainderImpl>(value).write_versioned(seq, context),
        DataComponent::UseCooldown => get::<UseCooldownImpl>(value).serialize(seq),
        DataComponent::DamageResistant => get::<DamageResistantImpl>(value).serialize(seq),
        DataComponent::Tool => get::<ToolImpl>(value).write_versioned(seq, context),
        DataComponent::Weapon => get::<WeaponImpl>(value).serialize(seq),
        DataComponent::AttackRange => get::<AttackRangeImpl>(value).serialize(seq),
        DataComponent::Enchantable => get::<EnchantableImpl>(value).serialize(seq),
        DataComponent::Equippable => get::<EquippableImpl>(value).write_versioned(seq, context),
        DataComponent::Repairable => get::<RepairableImpl>(value).write_versioned(seq, context),
        DataComponent::Glider => get::<GliderImpl>(value).serialize(seq),
        DataComponent::TooltipStyle => get::<TooltipStyleImpl>(value).serialize(seq),
        DataComponent::DeathProtection => {
            get::<DeathProtectionImpl>(value).write_versioned(seq, context)
        }
        DataComponent::BlocksAttacks => {
            get::<BlocksAttacksImpl>(value).write_versioned(seq, context)
        }
        DataComponent::PiercingWeapon => {
            get::<PiercingWeaponImpl>(value).write_versioned(seq, context)
        }
        DataComponent::KineticWeapon => {
            get::<KineticWeaponImpl>(value).write_versioned(seq, context)
        }
        DataComponent::AttackAnimation => get::<SwingAnimationImpl>(value).serialize(seq),
        DataComponent::AdditionalTradeCost => get::<AdditionalTradeCostImpl>(value).serialize(seq),
        DataComponent::StoredEnchantments => get::<StoredEnchantmentsImpl>(value).serialize(seq),
        DataComponent::Dye => get::<DyeImpl>(value).serialize(seq),
        DataComponent::DyedColor => get::<DyedColorImpl>(value).serialize(seq),
        DataComponent::MapId => get::<MapIdImpl>(value).serialize(seq),
        DataComponent::MapDecorations => get::<MapDecorationsImpl>(value).serialize(seq),
        DataComponent::MapPostProcessing => get::<MapPostProcessingImpl>(value).serialize(seq),
        DataComponent::ChargedProjectiles => {
            get::<ChargedProjectilesImpl>(value).write_versioned(seq, context)
        }
        DataComponent::BundleContents => {
            get::<BundleContentsImpl>(value).write_versioned(seq, context)
        }
        DataComponent::PotionContents => get::<PotionContentsImpl>(value).serialize(seq),
        DataComponent::PotionDurationScale => get::<PotionDurationScaleImpl>(value).serialize(seq),
        DataComponent::SuspiciousStewEffects => {
            get::<SuspiciousStewEffectsImpl>(value).serialize(seq)
        }
        DataComponent::WritableBookContent => get::<WritableBookContentImpl>(value).serialize(seq),
        DataComponent::WrittenBookContent => get::<WrittenBookContentImpl>(value).serialize(seq),
        DataComponent::Trim => get::<TrimImpl>(value).serialize(seq),
        DataComponent::DebugStickState => get::<DebugStickStateImpl>(value).serialize(seq),
        DataComponent::EntityData => get::<EntityDataImpl>(value).serialize(seq),
        DataComponent::BucketEntityData => get::<BucketEntityDataImpl>(value).serialize(seq),
        DataComponent::BlockEntityData => get::<BlockEntityDataImpl>(value).serialize(seq),
        DataComponent::Instrument => get::<InstrumentImpl>(value).serialize(seq),
        DataComponent::ProvidesTrimMaterial => {
            get::<ProvidesTrimMaterialImpl>(value).serialize(seq)
        }
        DataComponent::OminousBottleAmplifier => {
            get::<OminousBottleAmplifierImpl>(value).serialize(seq)
        }
        DataComponent::JukeboxPlayable => get::<JukeboxPlayableImpl>(value).serialize(seq),
        DataComponent::ProvidesBannerPatterns => {
            get::<ProvidesBannerPatternsImpl>(value).serialize(seq)
        }
        DataComponent::Recipes => get::<RecipesImpl>(value).serialize(seq),
        DataComponent::LodestoneTracker => get::<LodestoneTrackerImpl>(value).serialize(seq),
        DataComponent::FireworkExplosion => get::<FireworkExplosionImpl>(value).serialize(seq),
        DataComponent::Fireworks => get::<FireworksImpl>(value).serialize(seq),
        DataComponent::Profile => get::<ProfileImpl>(value).serialize(seq),
        DataComponent::NoteBlockSound => get::<NoteBlockSoundImpl>(value).serialize(seq),
        DataComponent::BannerPatterns => get::<BannerPatternsImpl>(value).serialize(seq),
        DataComponent::BaseColor => get::<BaseColorImpl>(value).serialize(seq),
        DataComponent::PotDecorations => {
            get::<PotDecorationsImpl>(value).write_versioned(seq, context)
        }
        DataComponent::Container => get::<ContainerImpl>(value).write_versioned(seq, context),
        DataComponent::BlockState => get::<BlockStateImpl>(value).serialize(seq),
        DataComponent::Bees => get::<BeesImpl>(value).serialize(seq),
        DataComponent::SulfurCubeContent => {
            get::<SulfurCubeContentImpl>(value).write_versioned(seq, context)
        }
        DataComponent::Lock => get::<LockImpl>(value).serialize(seq),
        DataComponent::ContainerLoot => get::<ContainerLootImpl>(value).serialize(seq),
        DataComponent::BreakSound => get::<BreakSoundImpl>(value).write_versioned(seq, context),
        DataComponent::VillagerVariant => get::<VillagerVariantImpl>(value).serialize(seq),
        DataComponent::WolfVariant => get::<WolfVariantImpl>(value).serialize(seq),
        DataComponent::WolfSoundVariant => get::<WolfSoundVariantImpl>(value).serialize(seq),
        DataComponent::WolfCollar => get::<WolfCollarImpl>(value).serialize(seq),
        DataComponent::FoxVariant => get::<FoxVariantImpl>(value).serialize(seq),
        DataComponent::SalmonSize => get::<SalmonSizeImpl>(value).serialize(seq),
        DataComponent::ParrotVariant => get::<ParrotVariantImpl>(value).serialize(seq),
        DataComponent::TropicalFishPattern => get::<TropicalFishPatternImpl>(value).serialize(seq),
        DataComponent::TropicalFishBaseColor => {
            get::<TropicalFishBaseColorImpl>(value).serialize(seq)
        }
        DataComponent::TropicalFishPatternColor => {
            get::<TropicalFishPatternColorImpl>(value).serialize(seq)
        }
        DataComponent::MooshroomVariant => get::<MooshroomVariantImpl>(value).serialize(seq),
        DataComponent::RabbitVariant => get::<RabbitVariantImpl>(value).serialize(seq),
        DataComponent::PigVariant => get::<PigVariantImpl>(value).serialize(seq),
        DataComponent::PigSoundVariant => get::<PigSoundVariantImpl>(value).serialize(seq),
        DataComponent::CowVariant => get::<CowVariantImpl>(value).serialize(seq),
        DataComponent::CowSoundVariant => get::<CowSoundVariantImpl>(value).serialize(seq),
        DataComponent::ChickenVariant => get::<ChickenVariantImpl>(value).serialize(seq),
        DataComponent::ChickenSoundVariant => get::<ChickenSoundVariantImpl>(value).serialize(seq),
        DataComponent::ZombieNautilusVariant => {
            get::<ZombieNautilusVariantImpl>(value).serialize(seq)
        }
        DataComponent::FrogVariant => get::<FrogVariantImpl>(value).serialize(seq),
        DataComponent::HorseVariant => get::<HorseVariantImpl>(value).serialize(seq),
        DataComponent::PaintingVariant => get::<PaintingVariantImpl>(value).serialize(seq),
        DataComponent::LlamaVariant => get::<LlamaVariantImpl>(value).serialize(seq),
        DataComponent::AxolotlVariant => get::<AxolotlVariantImpl>(value).serialize(seq),
        DataComponent::CatVariant => get::<CatVariantImpl>(value).serialize(seq),
        DataComponent::CatSoundVariant => get::<CatSoundVariantImpl>(value).serialize(seq),
        DataComponent::CatCollar => get::<CatCollarImpl>(value).serialize(seq),
        DataComponent::SheepColor => get::<SheepColorImpl>(value).serialize(seq),
        DataComponent::ShulkerColor => get::<ShulkerColorImpl>(value).serialize(seq),
        DataComponent::InteractAnimation => get::<InteractAnimationImpl>(value).serialize(seq),
        DataComponent::BlockTransformer => get::<BlockTransformerImpl>(value).serialize(seq),
        DataComponent::VillagerFood => get::<VillagerFoodImpl>(value).serialize(seq),
        DataComponent::MobVisibility => {
            get::<MobVisibilityImpl>(value).write_versioned(seq, context)
        }
        DataComponent::ProvidesPotteryPattern => {
            get::<ProvidesPotteryPatternImpl>(value).serialize(seq)
        }
        DataComponent::SignTextFront => get::<SignTextFrontImpl>(value).serialize(seq),
        DataComponent::SignTextBack => get::<SignTextBackImpl>(value).serialize(seq),
        DataComponent::CushionColor => get::<CushionColorImpl>(value).serialize(seq),
        DataComponent::Compostable => get::<CompostableImpl>(value).serialize(seq),
        DataComponent::CookingFuel => get::<CookingFuelImpl>(value).serialize(seq),
        DataComponent::BrewingFuel => get::<BrewingFuelImpl>(value).serialize(seq),
        DataComponent::Waxed => get::<WaxedImpl>(value).serialize(seq),
    }
}

impl DataComponentCodec<Self> for MapIdImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        Ok(Self { id })
    }
}

impl DataComponentCodec<Self> for UseCooldownImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.seconds)?;
        seq.write_bool(self.cooldown_group.is_some())?;
        if let Some(group) = &self.cooldown_group {
            seq.write_string(group)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let seconds = seq.get_f32()?;
        let cooldown_group = if seq.get_bool()? {
            Some(seq.get_str()?.into())
        } else {
            None
        };
        Ok(Self {
            seconds,
            cooldown_group,
        })
    }
}

fn deserialize_item_stack_template(
    seq: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<sculith_data::item_stack::ItemStack, ReadingError> {
    let child = context
        .nested()
        .ok_or_else(|| ReadingError::TooLarge("Nested item templates".into()))?;
    Ok(ItemStackSerializer::read_template_in(seq, child)?.to_stack())
}

fn serialize_item_stack_template(
    stack: &sculith_data::item_stack::ItemStack,
    seq: &mut impl NetworkWriteExt,
    context: ComponentContext,
) -> Result<(), WritingError> {
    let child = context
        .nested()
        .ok_or_else(|| WritingError::Message("Too many nested item templates".into()))?;
    ItemStackSerializer(Cow::Borrowed(stack)).write_template_in(seq, child)
}

impl VersionedComponentCodec for BundleContentsImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        if self.items.len() > MAX_BUNDLE_ITEMS {
            return Err(WritingError::Message(
                "Too many items in BundleContents".into(),
            ));
        }
        seq.write_var_int(&VarInt::from(self.items.len() as i32))?;
        for item in &self.items {
            serialize_item_stack_template(item, seq, context)?;
        }
        Ok(())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let len = read_count(seq, MAX_BUNDLE_ITEMS)?;
        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            items.push(deserialize_item_stack_template(seq, context)?);
        }
        Ok(Self::new(items))
    }
}

fn unknown_variant(component: &str, value: &str) -> WritingError {
    WritingError::Message(format!("unknown {component} value {value}"))
}

/// Vanilla `ByteBufCodecs.holderRegistry`: the entry's id in the synced registry.
macro_rules! codec_registry_variant {
    ($struct_name:ident, $variant:ty) => {
        impl DataComponentCodec<Self> for $struct_name {
            fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
                let variant = <$variant>::from_name(&self.value)
                    .ok_or_else(|| unknown_variant(stringify!($struct_name), &self.value))?;
                let id = i32::try_from(variant.id())
                    .map_err(|_| unknown_variant(stringify!($struct_name), &self.value))?;
                seq.write_var_int(&VarInt(id))
            }
            fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
                let id = seq.get_var_int()?.0;
                let variant = usize::try_from(id)
                    .ok()
                    .and_then(|id| <$variant>::all().get(id))
                    .ok_or_else(|| {
                        ReadingError::Message(format!(
                            "unknown {} id {id}",
                            stringify!($struct_name)
                        ))
                    })?;
                Ok(Self {
                    value: Cow::Owned(format!("minecraft:{}", variant.to_name())),
                })
            }
        }
    };
}

codec_registry_variant!(WolfVariantImpl, sculith_data::wolf_variant::WolfVariant);
codec_registry_variant!(
    WolfSoundVariantImpl,
    sculith_data::wolf_sound_variant::WolfSoundVariant
);
codec_registry_variant!(PigVariantImpl, sculith_data::pig_variant::PigVariant);
codec_registry_variant!(
    PigSoundVariantImpl,
    sculith_data::pig_sound_variant::PigSoundVariant
);
codec_registry_variant!(CowVariantImpl, sculith_data::cow_variant::CowVariant);
codec_registry_variant!(
    CowSoundVariantImpl,
    sculith_data::cow_sound_variant::CowSoundVariant
);
codec_registry_variant!(
    ChickenVariantImpl,
    sculith_data::chicken_variant::ChickenVariant
);
codec_registry_variant!(
    ChickenSoundVariantImpl,
    sculith_data::chicken_sound_variant::ChickenSoundVariant
);
codec_registry_variant!(
    ZombieNautilusVariantImpl,
    sculith_data::zombie_nautilus_variant::ZombieNautilusVariant
);
codec_registry_variant!(FrogVariantImpl, sculith_data::frog_variant::FrogVariant);
codec_registry_variant!(CatVariantImpl, sculith_data::cat_variant::CatVariant);
codec_registry_variant!(
    CatSoundVariantImpl,
    sculith_data::cat_sound_variant::CatSoundVariant
);

impl DataComponentCodec<Self> for VillagerVariantImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let variant = sculith_data::villager::VillagerType::from_name(&self.value)
            .ok_or_else(|| unknown_variant("VillagerVariantImpl", &self.value))?;
        seq.write_var_int(&VarInt(variant as i32))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let variant = sculith_data::villager::VillagerType::from_i32(id)
            .ok_or_else(|| ReadingError::Message(format!("unknown VillagerVariantImpl id {id}")))?;
        Ok(Self {
            value: Cow::Owned(format!("minecraft:{}", variant.to_name())),
        })
    }
}

/// Vanilla `ByteBufCodecs.holder`: 0 for an inline value, otherwise the registry id plus one.
impl DataComponentCodec<Self> for PaintingVariantImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let variant = sculith_data::painting_variant::PaintingVariant::from_name(&self.value)
            .ok_or_else(|| unknown_variant("PaintingVariantImpl", &self.value))?;
        let id = i32::try_from(variant.id())
            .map_err(|_| unknown_variant("PaintingVariantImpl", &self.value))?;
        seq.write_var_int(&VarInt(id + 1))
    }
    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let variant = id
            .checked_sub(1)
            .and_then(|id| usize::try_from(id).ok())
            .and_then(|id| sculith_data::painting_variant::PaintingVariant::all().get(id))
            .ok_or_else(|| {
                ReadingError::Message(format!("unsupported PaintingVariantImpl holder {id}"))
            })?;
        Ok(Self {
            value: Cow::Owned(format!("minecraft:{}", variant.to_name())),
        })
    }
}

/// Vanilla `ByteBufCodecs.idMapper` over a Java enum; unknown ids follow its `ByIdMap` strategy.
macro_rules! codec_id_mapped_variant {
    ($struct_name:ident, $variant:ty) => {
        impl DataComponentCodec<Self> for $struct_name {
            fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
                let variant = <$variant>::from_name(&self.value)
                    .ok_or_else(|| unknown_variant(stringify!($struct_name), &self.value))?;
                seq.write_var_int(&VarInt(variant.id()))
            }
            fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
                let id = seq.get_var_int()?.0;
                Ok(Self {
                    value: Cow::Borrowed(<$variant>::by_id(id).name()),
                })
            }
        }
    };
}

codec_id_mapped_variant!(FoxVariantImpl, sculith_data::entity_variant::FoxVariant);
codec_id_mapped_variant!(SalmonSizeImpl, sculith_data::entity_variant::SalmonSize);
codec_id_mapped_variant!(
    ParrotVariantImpl,
    sculith_data::entity_variant::ParrotVariant
);
codec_id_mapped_variant!(
    TropicalFishPatternImpl,
    sculith_data::entity_variant::TropicalFishPattern
);
codec_id_mapped_variant!(
    MooshroomVariantImpl,
    sculith_data::entity_variant::MooshroomVariant
);
codec_id_mapped_variant!(
    RabbitVariantImpl,
    sculith_data::entity_variant::RabbitVariant
);
codec_id_mapped_variant!(HorseVariantImpl, sculith_data::entity_variant::HorseVariant);
codec_id_mapped_variant!(LlamaVariantImpl, sculith_data::entity_variant::LlamaVariant);
codec_id_mapped_variant!(
    AxolotlVariantImpl,
    sculith_data::entity_variant::AxolotlVariant
);

/// Vanilla `DyeColor.STREAM_CODEC`: the color id, unknown ids read as white.
macro_rules! codec_dye_color {
    ($struct_name:ident) => {
        impl DataComponentCodec<Self> for $struct_name {
            fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
                let color = sculith_data::dye_color::DyeColor::by_name(&self.value)
                    .ok_or_else(|| unknown_variant(stringify!($struct_name), &self.value))?;
                seq.write_var_int(&VarInt(i32::from(color.id())))
            }
            fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
                let color = sculith_data::dye_color::DyeColor::by_id_or_white(seq.get_var_int()?.0);
                Ok(Self {
                    value: Cow::Borrowed(color.name()),
                })
            }
        }
    };
}

codec_dye_color!(WolfCollarImpl);
codec_dye_color!(TropicalFishBaseColorImpl);
codec_dye_color!(TropicalFishPatternColorImpl);
codec_dye_color!(CatCollarImpl);
codec_dye_color!(SheepColorImpl);
codec_dye_color!(ShulkerColorImpl);

impl DataComponentCodec<Self> for MaxDamageImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.max_damage))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let max_damage = seq.get_var_int()?.0;
        Ok(Self { max_damage })
    }
}

impl DataComponentCodec<Self> for UseEffectsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_bool(self.can_sprint)?;
        seq.write_bool(self.interact_vibrations)?;
        seq.write_f32(self.speed_multiplier)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let can_sprint = seq.get_bool()?;
        let interact_vibrations = seq.get_bool()?;
        let speed_multiplier = seq.get_f32()?;
        Ok(Self {
            can_sprint,
            interact_vibrations,
            speed_multiplier,
        })
    }
}

impl DataComponentCodec<Self> for MinimumAttackChargeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.charge)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let charge = seq.get_f32()?;
        Ok(Self { charge })
    }
}

impl DataComponentCodec<Self> for DamageTypeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.damage_type.id as i32))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0 as u8;
        let damage_type = sculith_data::damage::DamageType::from_id(id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid DamageType id {id}")))?;
        Ok(Self { damage_type })
    }
}

fn write_predicate_state(
    seq: &mut impl NetworkWriteExt,
    state: &NbtCompound,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt(checked_list_len(
        state.child_tags.len(),
        MAX_REGISTRY_LIST,
    )?))?;
    for (key, value) in &state.child_tags {
        seq.write_string(key)?;
        match value {
            NbtTag::String(exact) => {
                seq.write_bool(true)?;
                seq.write_string(exact)?;
            }
            NbtTag::Compound(range) => {
                seq.write_bool(false)?;
                for bound in ["min", "max"] {
                    seq.write_option(&range.get(bound), |w, tag| {
                        w.write_string(tag.extract_string().ok_or_else(|| {
                            WritingError::Message("Invalid block property bound".into())
                        })?)
                    })?;
                }
            }
            _ => return Err(WritingError::Message("Invalid block property".into())),
        }
    }
    Ok(())
}

fn read_predicate_state(seq: &mut impl NetworkReadExt) -> Result<NbtCompound, ReadingError> {
    let mut state = NbtCompound::new();
    for _ in 0..read_count(seq, MAX_REGISTRY_LIST)? {
        let key = seq.get_str()?;
        if state.has(&key) {
            return Err(ReadingError::Message("Duplicate block property".into()));
        }
        if seq.get_bool()? {
            state.put_string(&key, seq.get_str()?.into());
        } else {
            let mut range = NbtCompound::new();
            for bound in ["min", "max"] {
                if seq.get_bool()? {
                    range.put_string(bound, seq.get_str()?.into());
                }
            }
            state.put_compound(&key, range);
        }
    }
    Ok(state)
}

fn serialize_adventure_predicate(
    predicate: &NbtTag,
    seq: &mut impl NetworkWriteExt,
    context: ComponentContext,
) -> Result<(), WritingError> {
    let list = match predicate {
        NbtTag::Compound(c) => c
            .get_list("predicates")
            .unwrap_or_else(|| std::slice::from_ref(predicate)),
        NbtTag::List(preds) => preds.as_slice(),
        _ => return Err(WritingError::Message("Invalid adventure predicate".into())),
    };
    checked_list_len(list.len(), MAX_REGISTRY_LIST)?;
    // Dropping only an unknown constraint would broaden an adventure-mode
    // predicate. Omit that alternative in its entirety for older viewers.
    let visible = list.iter().filter(|tag| {
        context.supports(DataComponent::DispenseBehavior)
            || !tag
                .extract_compound()
                .and_then(|c| c.get_compound("components"))
                .is_some_and(|components| {
                    components.child_tags.iter().any(|(key, _)| {
                        DataComponent::try_from_name(key) == Some(DataComponent::DispenseBehavior)
                    })
                })
    });
    seq.write_var_int(&VarInt(checked_list_len(
        visible.clone().count(),
        MAX_REGISTRY_LIST,
    )?))?;
    for tag in visible {
        let c = tag
            .extract_compound()
            .ok_or_else(|| WritingError::Message("Invalid block predicate".into()))?;
        if c.has("predicates")
            && !c
                .get_compound("predicates")
                .is_some_and(NbtCompound::is_empty)
        {
            return Err(WritingError::Message(
                "Unsupported partial component predicate".into(),
            ));
        }
        seq.write_option(&c.get("blocks"), |w, tag| {
            let set = IDSet::<sculith_data::Block>::read(tag)
                .ok_or_else(|| WritingError::Message("Invalid block predicate ID".into()))?;
            // IDSet::read tolerates unknown list entries in saved data.
            if let (NbtTag::List(blocks), IDSet::IDs(ids)) = (*tag, &set)
                && blocks.len() != ids.len()
            {
                return Err(WritingError::Message("Unknown block in predicate".into()));
            }
            serialize_idset(&set, w, context.version)
        })?;
        seq.write_option(&c.get("state"), |w, tag| {
            write_predicate_state(
                w,
                tag.extract_compound()
                    .ok_or_else(|| WritingError::Message("Invalid block predicate state".into()))?,
            )
        })?;
        seq.write_option(&c.get("nbt"), |w, tag| {
            if tag.extract_compound().is_none() {
                return Err(WritingError::Message(
                    "Expected compound for block predicate NBT".into(),
                ));
            }
            w.write_nbt_with_version(Some(tag), &context.registry())
        })?;

        // Exact matches contain typed components without a length prefix.
        let components = c
            .get("components")
            .map(|tag| {
                tag.extract_compound().ok_or_else(|| {
                    WritingError::Message("Invalid block predicate components".into())
                })
            })
            .transpose()?;
        let mut exact = Vec::new();
        if let Some(components) = components {
            for (key, value) in &components.child_tags {
                let id = DataComponent::try_from_name(key)
                    .filter(|id| id.is_persistent())
                    .ok_or_else(|| {
                        WritingError::Message(format!("Unknown predicate component {key}"))
                    })?;
                exact.push((id, value));
            }
            exact.sort_unstable_by_key(|(id, _)| id.java_id(context.registry()));
            if exact.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err(WritingError::Message(
                    "Duplicate predicate component".into(),
                ));
            }
        }
        seq.write_var_int(&VarInt(exact.len() as i32))?;
        for (id, data) in exact {
            let child = context
                .nested()
                .ok_or_else(|| WritingError::Message("Too many nested predicates".into()))?;
            let value = read_data(id, data).ok_or_else(|| {
                WritingError::Message(format!("Invalid predicate component {id:?}"))
            })?;
            seq.write_var_int(&VarInt(i32::from(id.java_id(context.registry()))))?;
            write_component(id, value.as_ref(), seq, child)?;
        }
        seq.write_var_int(&VarInt(0))?;
    }
    Ok(())
}

fn deserialize_adventure_predicate(
    seq: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<NbtTag, ReadingError> {
    let count = read_count(seq, MAX_REGISTRY_LIST)?;
    let mut preds = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let mut comp = NbtCompound::new();
        if seq.get_bool()? {
            let idset = deserialize_idset::<sculith_data::Block>(seq, context.version)?;
            idset.write(&mut comp, "blocks");
        }
        if seq.get_bool()? {
            comp.put_compound("state", read_predicate_state(seq)?);
        }
        if seq.get_bool()? {
            let nbt = seq
                .get_compound_nbt_with_version(&context.registry())?
                .ok_or_else(|| ReadingError::Message("Missing block predicate NBT".into()))?;
            comp.put_compound("nbt", nbt);
        }
        let mut exact = NbtCompound::new();
        for _ in 0..read_count(seq, 256)? {
            let child = context
                .nested()
                .ok_or_else(|| ReadingError::TooLarge("Nested block predicates".into()))?;
            let id = u8::try_from(seq.get_var_int()?.0)
                .ok()
                .and_then(|wire| context.decode_id(wire))
                .filter(|id| id.is_persistent() && !exact.has(id.to_name()))
                .ok_or_else(|| ReadingError::Message("Invalid block predicate component".into()))?;
            let data = read_component(id, seq, child)?.write_data();
            if matches!(data, NbtTag::End) {
                return Err(ReadingError::Message(
                    "Unsupported exact component predicate".into(),
                ));
            }
            exact.put(id.to_name(), data);
        }
        if !exact.is_empty() {
            comp.put_compound("components", exact);
        }
        // A partial predicate's payload depends on its type. Skipping just its
        // ID would make the rest of the template read from the wrong offset.
        if seq.get_var_int()?.0 != 0 {
            return Err(ReadingError::Message(
                "Unsupported partial component predicate".into(),
            ));
        }
        preds.push(NbtTag::Compound(comp));
    }
    Ok(NbtTag::List(preds))
}

impl VersionedComponentCodec for CanPlaceOnImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        serialize_adventure_predicate(&self.predicate, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        Ok(Self {
            predicate: deserialize_adventure_predicate(seq, context)?,
        })
    }
}

impl VersionedComponentCodec for CanBreakImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        serialize_adventure_predicate(&self.predicate, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        Ok(Self {
            predicate: deserialize_adventure_predicate(seq, context)?,
        })
    }
}

impl DataComponentCodec<Self> for AttributeModifiersImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.attribute_modifiers.len() as i32))?;
        for modifier in self.attribute_modifiers.iter() {
            seq.write_var_int(&VarInt::from(modifier.r#type.id as i32))?;
            seq.write_string(&modifier.id)?;
            seq.write_f64(modifier.amount)?;
            seq.write_var_int(&VarInt::from(modifier.operation as i32))?;
            seq.write_var_int(&VarInt(sculith_data::data_component_impl::slot_to_id(
                &modifier.slot,
            )))?;
            match &modifier.display {
                sculith_data::data_component_impl::ModifierDisplay::Default => {
                    seq.write_var_int(&VarInt(0))?;
                }
                sculith_data::data_component_impl::ModifierDisplay::Hidden => {
                    seq.write_var_int(&VarInt(1))?;
                }
                sculith_data::data_component_impl::ModifierDisplay::Override(text) => {
                    seq.write_var_int(&VarInt(2))?;
                    seq.write_slice(&text.encode_for_version(&JavaMinecraftVersion::V_26_3))?;
                }
            }
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_MODIFIERS: usize = 256;
        let len = read_count(seq, MAX_MODIFIERS)?;
        let mut modifiers = Vec::with_capacity(len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..len {
            let attr_id = u8::try_from(seq.get_var_int()?.0)
                .ok()
                .and_then(sculith_data::data_component_impl::attribute_from_id)
                .ok_or_else(|| ReadingError::Message("Unknown attribute ID".into()))?;
            let id = Cow::Owned(seq.get_str()?.to_string());
            let amount = seq.get_f64()?;
            let operation =
                sculith_data::data_component_impl::Operation::from_id(seq.get_var_int()?.0)
                    .ok_or_else(|| {
                        ReadingError::Message("Invalid attribute modifier operation".into())
                    })?;
            let slot = sculith_data::data_component_impl::slot_from_id(seq.get_var_int()?.0)
                .ok_or_else(|| ReadingError::Message("Invalid attribute modifier slot".into()))?;
            let display_type = seq.get_var_int()?.0;
            let display = match display_type {
                0 => sculith_data::data_component_impl::ModifierDisplay::Default,
                1 => sculith_data::data_component_impl::ModifierDisplay::Hidden,
                2 => {
                    let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_3)?;
                    let text = tag.as_ref().map_or_else(
                        sculith_util::text::TextComponent::empty,
                        sculith_util::text::TextComponent::from_nbt,
                    );
                    sculith_data::data_component_impl::ModifierDisplay::Override(text)
                }
                _ => {
                    return Err(ReadingError::Message(
                        "Invalid attribute modifier display type".into(),
                    ));
                }
            };
            modifiers.push(sculith_data::data_component_impl::Modifier {
                r#type: attr_id,
                id,
                amount,
                operation,
                slot,
                display,
            });
        }
        Ok(Self {
            attribute_modifiers: Cow::Owned(modifiers),
        })
    }
}

impl DataComponentCodec<Self> for CustomModelDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.floats.len() as i32))?;
        for f in &self.floats {
            seq.write_f32(*f)?;
        }
        seq.write_var_int(&VarInt::from(self.flags.len() as i32))?;
        for b in &self.flags {
            seq.write_bool(*b)?;
        }
        seq.write_var_int(&VarInt::from(self.strings.len() as i32))?;
        for s in &self.strings {
            seq.write_string(s)?;
        }
        seq.write_var_int(&VarInt::from(self.colors.len() as i32))?;
        for c in &self.colors {
            seq.write_i32(*c)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let floats_len = read_count(seq, usize::MAX)?;
        let mut floats = Vec::with_capacity(floats_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..floats_len {
            floats.push(seq.get_f32()?);
        }
        let flags_len = read_count(seq, usize::MAX)?;
        let mut flags = Vec::with_capacity(flags_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..flags_len {
            flags.push(seq.get_bool()?);
        }
        let strings_len = read_count(seq, usize::MAX)?;
        let mut strings = Vec::with_capacity(strings_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..strings_len {
            strings.push(seq.get_str()?.to_string());
        }
        let colors_len = read_count(seq, usize::MAX)?;
        let mut colors = Vec::with_capacity(colors_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..colors_len {
            colors.push(seq.get_i32()?);
        }
        Ok(Self {
            floats,
            flags,
            strings,
            colors,
        })
    }
}

impl VersionedComponentCodec for TooltipDisplayImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_bool(self.hide_tooltip)?;
        checked_list_len(self.hidden_components.len(), MAX_HIDDEN)?;
        let visible = self
            .hidden_components
            .iter()
            .copied()
            .filter(|&id| context.supports(id));
        seq.write_var_int(&VarInt(checked_list_len(
            visible.clone().count(),
            MAX_HIDDEN,
        )?))?;
        for comp in visible {
            seq.write_var_int(&VarInt(i32::from(comp.java_id(context.registry()))))?;
        }
        Ok(())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let hide_tooltip = seq.get_bool()?;
        let len = read_count(seq, MAX_HIDDEN)?;
        let mut hidden_components = Vec::with_capacity(len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..len {
            let comp_id = u8::try_from(seq.get_var_int()?.0)
                .ok()
                .and_then(|id| context.decode_id(id))
                .ok_or_else(|| ReadingError::Message("Unknown hidden DataComponent ID".into()))?;
            if !hidden_components.contains(&comp_id) {
                hidden_components.push(comp_id);
            }
        }
        Ok(Self {
            hide_tooltip,
            hidden_components: Cow::Owned(hidden_components),
        })
    }
}

impl DataComponentCodec<Self> for CreativeSlotLockImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for EnchantmentGlintOverrideImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_bool(self.glint)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let glint = seq.get_bool()?;
        Ok(Self { glint })
    }
}

impl DataComponentCodec<Self> for IntangibleProjectileImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for FoodImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.nutrition))?;
        seq.write_f32(self.saturation)?;
        seq.write_bool(self.can_always_eat)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let nutrition = seq.get_var_int()?.0;
        let saturation = seq.get_f32()?;
        let can_always_eat = seq.get_bool()?;
        Ok(Self {
            nutrition,
            saturation,
            can_always_eat,
        })
    }
}

impl VersionedComponentCodec for UseRemainderImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        let stack = self.remainder.as_ref().ok_or_else(|| {
            WritingError::Message("UseRemainderImpl has no remainder stack".into())
        })?;
        serialize_item_stack_template(stack, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let stack = deserialize_item_stack_template(seq, context)?;
        Ok(Self {
            remainder: Some(stack),
        })
    }
}

impl DataComponentCodec<Self> for DamageResistantImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        serialize_idset(&self.types, seq, None)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            types: deserialize_idset(seq, None)?,
        })
    }
}

impl VersionedComponentCodec for ToolImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt(checked_list_len(
            self.rules.len(),
            MAX_REGISTRY_LIST,
        )?))?;
        for rule in self.rules.iter() {
            serialize_idset(&rule.blocks, seq, context.version)?;
            seq.write_bool(rule.speed.is_some())?;
            if let Some(speed) = rule.speed {
                seq.write_f32(speed)?;
            }
            seq.write_bool(rule.correct_for_drops.is_some())?;
            if let Some(correct) = rule.correct_for_drops {
                seq.write_bool(correct)?;
            }
        }
        seq.write_f32(self.default_mining_speed)?;
        seq.write_var_int(&VarInt::from(self.damage_per_block as i32))?;
        seq.write_bool(self.can_destroy_blocks_in_creative)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let rules_len = read_count(seq, MAX_REGISTRY_LIST)?;
        let mut rules = Vec::with_capacity(rules_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..rules_len {
            let blocks = deserialize_idset(seq, context.version)?;
            let speed = if seq.get_bool()? {
                Some(seq.get_f32()?)
            } else {
                None
            };
            let correct_for_drops = if seq.get_bool()? {
                Some(seq.get_bool()?)
            } else {
                None
            };
            rules.push(sculith_data::data_component_impl::ToolRule {
                blocks,
                speed,
                correct_for_drops,
            });
        }
        let default_mining_speed = seq.get_f32()?;
        let damage_per_block = seq.get_var_int()?.0 as u32;
        let can_destroy_blocks_in_creative = seq.get_bool()?;
        Ok(Self {
            rules: Cow::Owned(rules),
            default_mining_speed,
            damage_per_block,
            can_destroy_blocks_in_creative,
        })
    }
}

impl DataComponentCodec<Self> for WeaponImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.item_damage_per_attack as i32))?;
        seq.write_f32(self.disable_blocking_for_seconds)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let item_damage_per_attack = seq.get_var_int()?.0 as u32;
        let disable_blocking_for_seconds = seq.get_f32()?;
        Ok(Self {
            item_damage_per_attack,
            disable_blocking_for_seconds,
        })
    }
}

impl DataComponentCodec<Self> for AttackRangeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.min_reach)?;
        seq.write_f32(self.max_reach)?;
        seq.write_f32(self.min_creative_reach)?;
        seq.write_f32(self.max_creative_reach)?;
        seq.write_f32(self.hitbox_margin)?;
        seq.write_f32(self.mob_factor)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let min_reach = seq.get_f32()?;
        let max_reach = seq.get_f32()?;
        let min_creative_reach = seq.get_f32()?;
        let max_creative_reach = seq.get_f32()?;
        let hitbox_margin = seq.get_f32()?;
        let mob_factor = seq.get_f32()?;
        Ok(Self {
            min_reach,
            max_reach,
            min_creative_reach,
            max_creative_reach,
            hitbox_margin,
            mob_factor,
        })
    }
}

impl DataComponentCodec<Self> for EnchantableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.value))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let value = seq.get_var_int()?.0;
        Ok(Self { value })
    }
}

impl DataComponentCodec<Self> for GliderImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

impl DataComponentCodec<Self> for TooltipStyleImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.id)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_str()?.to_string();
        Ok(Self { id })
    }
}

impl VersionedComponentCodec for DeathProtectionImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        write_consume_effects(&self.death_effects, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        Ok(Self {
            death_effects: read_consume_effects(seq, context)?,
        })
    }
}

impl VersionedComponentCodec for BlocksAttacksImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_f32(self.block_delay_seconds)?;
        seq.write_f32(self.disable_cooldown_scale)?;
        seq.write_var_int(&VarInt(self.damage_reductions.len() as i32))?;
        for r in self.damage_reductions.iter() {
            seq.write_f32(r.horizontal_blocking_angle)?;
            if let Some(dt) = &r.damage_type {
                seq.write_bool(true)?;
                serialize_idset(dt, seq, context.version)?;
            } else {
                seq.write_bool(false)?;
            }
            seq.write_f32(r.base)?;
            seq.write_f32(r.factor)?;
        }
        seq.write_f32(self.item_damage.threshold)?;
        seq.write_f32(self.item_damage.base)?;
        seq.write_f32(self.item_damage.factor)?;
        if let Some(bypassed) = &self.bypassed_by {
            seq.write_bool(true)?;
            serialize_idset(bypassed, seq, context.version)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_option(&self.block_sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })?;
        seq.write_option(&self.disabled_sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        const MAX_REDUCTIONS: usize = 256;
        let block_delay_seconds = seq.get_f32()?;
        let disable_cooldown_scale = seq.get_f32()?;
        let red_len = read_count(seq, MAX_REDUCTIONS)?;
        let mut damage_reductions = Vec::with_capacity(red_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..red_len {
            let horizontal_blocking_angle = seq.get_f32()?;
            let damage_type = if seq.get_bool()? {
                Some(deserialize_idset(seq, context.version)?)
            } else {
                None
            };
            let base = seq.get_f32()?;
            let factor = seq.get_f32()?;
            damage_reductions.push(sculith_data::data_component_impl::DamageReduction {
                horizontal_blocking_angle,
                damage_type,
                base,
                factor,
            });
        }
        let item_damage = sculith_data::data_component_impl::ItemDamageFunction {
            threshold: seq.get_f32()?,
            base: seq.get_f32()?,
            factor: seq.get_f32()?,
        };
        let bypassed_by = if seq.get_bool()? {
            Some(deserialize_idset(seq, context.version)?)
        } else {
            None
        };
        let block_sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        let disabled_sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        Ok(Self {
            block_delay_seconds,
            disable_cooldown_scale,
            damage_reductions: Cow::Owned(damage_reductions),
            item_damage,
            bypassed_by,
            block_sound,
            disabled_sound,
        })
    }
}

impl VersionedComponentCodec for PiercingWeaponImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_bool(self.deals_knockback)?;
        seq.write_bool(self.dismounts)?;
        seq.write_option(&self.sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })?;
        seq.write_option(&self.hit_sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let deals_knockback = seq.get_bool()?;
        let dismounts = seq.get_bool()?;
        let sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        let hit_sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        Ok(Self {
            deals_knockback,
            dismounts,
            sound,
            hit_sound,
        })
    }
}

fn serialize_kinetic_condition(
    cond: &sculith_data::data_component_impl::KineticConditionImpl,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    seq.write_var_int(&VarInt::from(cond.max_duration_ticks))?;
    seq.write_f32(cond.min_speed)?;
    seq.write_f32(cond.min_relative_speed)
}

fn deserialize_kinetic_condition(
    seq: &mut impl NetworkReadExt,
) -> Result<sculith_data::data_component_impl::KineticConditionImpl, ReadingError> {
    let max_duration_ticks = seq.get_var_int()?.0;
    let min_speed = seq.get_f32()?;
    let min_relative_speed = seq.get_f32()?;
    Ok(sculith_data::data_component_impl::KineticConditionImpl {
        max_duration_ticks,
        min_speed,
        min_relative_speed,
    })
}

impl VersionedComponentCodec for KineticWeaponImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.contact_cooldown_ticks))?;
        seq.write_var_int(&VarInt::from(self.delay_ticks))?;
        if let Some(cond) = &self.dismount_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cond) = &self.knockback_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cond) = &self.damage_conditions {
            seq.write_bool(true)?;
            serialize_kinetic_condition(cond, seq)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_f32(self.forward_movement)?;
        seq.write_f32(self.damage_multiplier)?;
        seq.write_option(&self.sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })?;
        seq.write_option(&self.hit_sound, |w, sound| {
            data_to_proto_sound(sound).write_sound(w, context.registry())
        })
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let contact_cooldown_ticks = seq.get_var_int()?.0;
        let delay_ticks = seq.get_var_int()?.0;
        let dismount_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let knockback_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let damage_conditions = if seq.get_bool()? {
            Some(deserialize_kinetic_condition(seq)?)
        } else {
            None
        };
        let forward_movement = seq.get_f32()?;
        let damage_multiplier = seq.get_f32()?;
        let sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        let hit_sound = seq.get_option(|r| read_sound_holder(r, context.registry()))?;
        Ok(Self {
            contact_cooldown_ticks,
            delay_ticks,
            dismount_conditions,
            knockback_conditions,
            damage_conditions,
            forward_movement,
            damage_multiplier,
            sound,
            hit_sound,
        })
    }
}

impl DataComponentCodec<Self> for AdditionalTradeCostImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.cost))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let cost = seq.get_var_int()?.0;
        Ok(Self { cost })
    }
}

impl DataComponentCodec<Self> for DyeImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.color.id() as i32))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let color = u8::try_from(id)
            .ok()
            .and_then(sculith_data::dye_color::DyeColor::by_id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid DyeColor id {id}")))?;
        Ok(Self { color })
    }
}

// Only identifiers and an argument-free list of action compounds are supported.
// Do not deserialize an arbitrary NBT tree to learn which form we received.
fn read_dispense_behavior(
    seq: &mut impl NetworkReadExt,
) -> Result<DispenseBehaviorImpl, ReadingError> {
    use sculith_nbt::{COMPOUND_ID, END_ID, LIST_ID, STRING_ID};

    fn name(seq: &mut impl NetworkReadExt) -> Result<String, ReadingError> {
        let mut buf = [0; 96];
        let len = usize::from(seq.get_u16_be()?);
        let bytes = buf
            .get_mut(..len)
            .ok_or_else(|| ReadingError::TooLarge("Dispenser identifier".into()))?;
        seq.read_bytes_to_buf(bytes)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ReadingError::Message("Invalid dispenser identifier".into()))
    }

    let invalid = || ReadingError::Message("Invalid dispense behavior".into());
    match seq.get_u8()? {
        STRING_ID => Ok(DispenseBehaviorImpl::Named(
            DispensePreset::from_name(&name(seq)?).ok_or_else(invalid)?,
        )),
        LIST_ID => {
            let element = seq.get_u8()?;
            let count = usize::try_from(seq.get_i32_be()?).map_err(|_| invalid())?;
            if count > DispenseBehaviorImpl::MAX_ACTIONS
                || !(element == COMPOUND_ID || (count == 0 && element == END_ID))
            {
                return Err(invalid());
            }
            let mut steps = Vec::with_capacity(count);
            for _ in 0..count {
                if seq.get_u8()? != STRING_ID || name(seq)? != "type" {
                    return Err(invalid());
                }
                steps.push(DispenseAction::from_name(&name(seq)?).ok_or_else(invalid)?);
                if seq.get_u8()? != END_ID {
                    return Err(invalid());
                }
            }
            Ok(DispenseBehaviorImpl::Inline(steps))
        }
        _ => Err(invalid()),
    }
}

fn write_dispense_behavior(
    value: &DispenseBehaviorImpl,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if let DispenseBehaviorImpl::Inline(steps) = value {
        checked_list_len(steps.len(), DispenseBehaviorImpl::MAX_ACTIONS)?;
    }
    seq.write_nbt(value.write_data())
}

fn map_decoration_string(seq: &mut impl NetworkReadExt) -> Result<String, ReadingError> {
    // Modified UTF-8 uses at most twice the UTF-8 length (including NUL).
    let mut bytes = [0; 2 * MapDecorationsImpl::MAX_NAME_BYTES];
    let length = usize::from(seq.get_u16_be()?);
    let data = bytes
        .get_mut(..length)
        .ok_or_else(|| ReadingError::TooLarge("Map decoration string".into()))?;
    seq.read_bytes_to_buf(data)?;
    sculith_nbt::cesu8::from_java_cesu8(data)
        .map(Cow::into_owned)
        .map_err(|_| ReadingError::Message("Invalid map decoration string".into()))
}

impl DataComponentCodec<Self> for MapDecorationsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        // Java uses the persistent codec through fromCodecWithRegistries.
        seq.write_nbt(self.write_data())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        use sculith_nbt::{COMPOUND_ID, DOUBLE_ID, END_ID, FLOAT_ID, STRING_ID};

        // Accept only the two compound levels and four scalar fields. Do
        // not decode arbitrary nested tags before applying the entry limit.
        let invalid = || ReadingError::Message("Invalid map decorations".into());
        if seq.get_u8()? != COMPOUND_ID {
            return Err(invalid());
        }
        let mut tags = NbtCompound::new();
        loop {
            match seq.get_u8()? {
                END_ID => break,
                COMPOUND_ID if tags.child_tags.len() < Self::MAX_DECORATIONS => {}
                _ => return Err(invalid()),
            }
            let key = map_decoration_string(seq)?;
            if tags.has(&key) {
                return Err(invalid());
            }
            let mut entry = NbtCompound::new();
            for _ in 0..4 {
                let tag = seq.get_u8()?;
                let name = map_decoration_string(seq)?;
                match (tag, name.as_str()) {
                    (STRING_ID, "type") => entry.put_string("type", map_decoration_string(seq)?),
                    (DOUBLE_ID, "x" | "z") => entry.put_double(&name, seq.get_f64_be()?),
                    (FLOAT_ID, "rotation") => entry.put_float("rotation", seq.get_f32_be()?),
                    _ => return Err(invalid()),
                }
            }
            if seq.get_u8()? != END_ID {
                return Err(invalid());
            }
            tags.put_compound(&key, entry);
        }
        Self::read_data(&NbtTag::Compound(tags)).ok_or_else(invalid)
    }
}

impl DataComponentCodec<Self> for MapPostProcessingImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.processing.map_or(0, |p| p as i32)))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let val = seq.get_var_int()?.0;
        let processing = match val {
            0 => Some(sculith_data::data_component_impl::MapPostProcessing::Lock),
            1 => Some(sculith_data::data_component_impl::MapPostProcessing::Scale),
            _ => None,
        };
        Ok(Self { processing })
    }
}

const MAX_CHARGED_PROJECTILES: usize = 1024;

impl VersionedComponentCodec for ChargedProjectilesImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        if self.projectiles.len() > MAX_CHARGED_PROJECTILES {
            return Err(WritingError::Message("Too many charged projectiles".into()));
        }
        // Older Java decoders stored empty compounds. A template must contain a real item.
        let projectiles: Vec<_> = self.projectile_stacks().collect();
        seq.write_var_int(&VarInt::from(projectiles.len() as i32))?;
        for projectile in &projectiles {
            serialize_item_stack_template(projectile, seq, context)?;
        }
        Ok(())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let len = read_count(seq, MAX_CHARGED_PROJECTILES)?;
        let mut projectiles = Vec::with_capacity(len);
        for _ in 0..len {
            let projectile = deserialize_item_stack_template(seq, context)?;
            if projectile.item_count > 99 {
                return Err(ReadingError::Message(
                    "Invalid charged projectile count".into(),
                ));
            }
            let mut data = NbtCompound::new();
            projectile.write_item_stack(&mut data);
            projectiles.push(data);
        }
        Ok(Self { projectiles })
    }
}

impl DataComponentCodec<Self> for PotionDurationScaleImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_f32(self.scale)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let scale = seq.get_f32()?;
        Ok(Self { scale })
    }
}

impl DataComponentCodec<Self> for WritableBookContentImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.pages.len() as i32))?;
        for page in &self.pages {
            seq.write_string(page)?;
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_PAGES: usize = 100;
        let len = read_count(seq, MAX_PAGES)?;
        let mut pages = Vec::with_capacity(len);
        for _ in 0..len {
            let raw = seq.get_str()?.to_string();
            let has_filtered = seq.get_bool()?;
            if has_filtered {
                let _ = seq.get_str()?;
            }
            pages.push(raw);
        }
        Ok(Self { pages })
    }
}

impl DataComponentCodec<Self> for WrittenBookContentImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.title)?;
        seq.write_bool(false)?;
        seq.write_string(&self.author)?;
        seq.write_var_int(&VarInt(self.generation))?;
        seq.write_var_int(&VarInt::from(self.pages.len() as i32))?;
        for page in &self.pages {
            seq.write_slice(&page.encode_for_version(&JavaMinecraftVersion::V_26_3))?;
            seq.write_bool(false)?;
        }
        seq.write_bool(self.resolved)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_BOOK_PAGES: usize = 100;
        let title = seq.get_str()?.to_string();
        if seq.get_bool()? {
            let _ = seq.get_str()?;
        }
        let author = seq.get_str()?.to_string();
        let generation = seq.get_var_int()?.0.clamp(0, 3);
        let pages_len = read_count(seq, MAX_BOOK_PAGES)?;
        let mut pages = Vec::with_capacity(pages_len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..pages_len {
            let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_3)?;
            let comp = tag.as_ref().map_or_else(
                sculith_util::text::TextComponent::empty,
                sculith_util::text::TextComponent::from_nbt,
            );
            if seq.get_bool()? {
                let _ = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_3)?;
            }
            pages.push(comp);
        }
        let resolved = seq.get_bool()?;
        Ok(Self {
            title,
            author,
            generation,
            pages,
            resolved,
        })
    }
}

fn read_holder_reference<T: Copy>(
    seq: &mut impl NetworkReadExt,
    entries: &[T],
    kind: &str,
) -> Result<T, ReadingError> {
    // Not IdOr::read: it truncates to u16, so out-of-range ids would alias valid entries.
    let id = seq.get_var_int()?.0;
    if id == 0 {
        return Err(ReadingError::Message(format!(
            "Inline {kind} is not supported"
        )));
    }
    usize::try_from(id)
        .ok()
        .and_then(|id| entries.get(id - 1))
        .copied()
        .ok_or_else(|| ReadingError::Message(format!("Unknown {kind} reference {id}")))
}

impl DataComponentCodec<Self> for TrimImpl {
    // ArmorTrim.STREAM_CODEC: two ByteBufCodecs.holder values, written as registry id + 1.
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let material = self.material_enum().ok_or_else(|| {
            WritingError::Message(format!("Unknown trim material {:?}", self.material))
        })?;
        let pattern = self.pattern_enum().ok_or_else(|| {
            WritingError::Message(format!("Unknown trim pattern {:?}", self.pattern))
        })?;
        seq.write_var_int(&VarInt(material.id() as i32 + 1))?;
        seq.write_var_int(&VarInt(pattern.id() as i32 + 1))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let material = read_holder_reference(seq, TrimMaterial::all(), "trim material")?;
        let pattern = read_holder_reference(seq, TrimPattern::all(), "trim pattern")?;
        Ok(Self::new(material, pattern))
    }
}

impl DataComponentCodec<Self> for DebugStickStateImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            properties: Vec::new(),
        })
    }
}

impl DataComponentCodec<Self> for EntityDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let entity_type = self
            .get_entity_type()
            .ok_or_else(|| WritingError::Message("entity_data has no entity type".into()))?;
        let mut nbt = self.nbt.clone().unwrap_or_default();
        nbt.child_tags.remove("id");
        seq.write_var_int(&VarInt(i32::from(entity_type.id)))?;
        seq.write_nbt(NbtTag::Compound(nbt))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_3)?;
        let entity_type = u16::try_from(type_id)
            .ok()
            .and_then(EntityType::from_raw)
            .ok_or_else(|| ReadingError::Message(format!("Unknown entity type id {type_id}")))?;
        let mut nbt = match tag {
            Some(NbtTag::Compound(c)) => c,
            _ => sculith_nbt::compound::NbtCompound::new(),
        };
        nbt.child_tags.remove("id");
        Ok(Self {
            entity_type: Some(entity_type),
            nbt: (!nbt.child_tags.is_empty()).then_some(nbt),
        })
    }
}

impl DataComponentCodec<Self> for BucketEntityDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_nbt(NbtTag::Compound(self.nbt.clone().unwrap_or_default()))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
        let nbt = match tag {
            Some(NbtTag::Compound(c)) => Some(c),
            _ => None,
        };
        Ok(Self { nbt })
    }
}

impl DataComponentCodec<Self> for BlockEntityDataImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let mut nbt = self.nbt.clone();
        let type_id = if let Some(id) = nbt.get_string("id") {
            let bare = id.strip_prefix("minecraft:").unwrap_or(id);
            sculith_data::block_properties::BLOCK_ENTITY_TYPES
                .iter()
                .position(|&name| name == bare)
                .ok_or_else(|| WritingError::Message(format!("Unknown block entity type {id}")))?
                as i32
        } else {
            0
        };
        nbt.child_tags.remove("id");
        seq.write_var_int(&VarInt(type_id))?;
        seq.write_nbt(NbtTag::Compound(nbt))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let type_id = seq.get_var_int()?.0;
        let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_3)?;
        let type_name = usize::try_from(type_id)
            .ok()
            .and_then(|idx| {
                sculith_data::block_properties::BLOCK_ENTITY_TYPES
                    .get(idx)
                    .copied()
            })
            .ok_or_else(|| {
                ReadingError::Message(format!("Unknown block entity type id {type_id}"))
            })?;
        let mut nbt = if let Some(NbtTag::Compound(c)) = tag {
            c
        } else {
            sculith_nbt::compound::NbtCompound::new()
        };
        nbt.put_string("id", format!("minecraft:{type_name}"));
        Ok(Self { nbt })
    }
}

impl DataComponentCodec<Self> for InstrumentImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = sculith_data::instrument::Instrument::from_name(&self.instrument)
            .map_or(1, |inst| inst.id() as i32 + 1);
        seq.write_var_int(&VarInt(id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let raw_id = seq.get_var_int()?.0;
        let instrument = if raw_id <= 0 {
            let _sound = crate::IdOr::<crate::SoundEvent>::read(seq, |r| {
                let sound_name = r.get_str()?.to_string();
                let range = r.get_option(NetworkReadExt::get_f32)?;
                Ok(crate::SoundEvent { sound_name, range })
            })
            .map_err(|e| ReadingError::Message(format!("No sound: {e}")))?;
            let _use_duration = seq.get_f32()?;
            let _range = seq.get_f32()?;
            let _description = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            Cow::Borrowed("minecraft:ponder_goat_horn")
        } else {
            let idx = (raw_id - 1) as usize;
            sculith_data::instrument::Instrument::all()
                .get(idx)
                .map_or(Cow::Borrowed("minecraft:ponder_goat_horn"), |inst| {
                    Cow::Borrowed(inst.asset_id())
                })
        };
        Ok(Self { instrument })
    }
}

impl DataComponentCodec<Self> for ProvidesTrimMaterialImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = sculith_data::trim_material::TrimMaterial::from_name(&self.material)
            .map_or(1, |mat| mat.id() as i32 + 1);
        seq.write_var_int(&VarInt(id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let raw_id = seq.get_var_int()?.0;
        let material = if raw_id <= 0 {
            let _base_asset = seq.get_str()?;
            let overrides_len = seq.get_var_int()?.0 as usize;
            for _ in 0..overrides_len.min(256) {
                let _key = seq.get_str()?;
                let _val = seq.get_str()?;
            }
            let _description = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            Cow::Borrowed("minecraft:quartz")
        } else {
            let idx = (raw_id - 1) as usize;
            sculith_data::trim_material::TrimMaterial::all()
                .get(idx)
                .map_or(Cow::Borrowed("minecraft:quartz"), |mat| {
                    Cow::Borrowed(mat.asset_id())
                })
        };
        Ok(Self { material })
    }
}

impl DataComponentCodec<Self> for OminousBottleAmplifierImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.amplifier))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let amplifier = seq.get_var_int()?.0;
        Ok(Self { amplifier })
    }
}

fn write_jukebox(
    value: &JukeboxPlayableImpl,
    seq: &mut impl NetworkWriteExt,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let name = value.song.strip_prefix("minecraft:").unwrap_or(value.song);
    let song = JukeboxSong::from_name(name)
        .ok_or_else(|| WritingError::Message("Unknown jukebox song".into()))?;
    // Registry holders reserve zero for an inline definition.
    seq.write_var_int(&VarInt(song.java_id(version) as i32 + 1))
}

fn read_jukebox(
    seq: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
) -> Result<JukeboxPlayableImpl, ReadingError> {
    read_jukebox_holder(seq, version, 0)?
        .ok_or_else(|| ReadingError::Message("Unsupported inline jukebox song".into()))
}

// None denotes a real holder that the static song component cannot represent.
// The creative handler can decline that edit and return the original slot.
pub(super) fn read_jukebox_holder(
    seq: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
    song_count: u32,
) -> Result<Option<JukeboxPlayableImpl>, ReadingError> {
    let raw = u32::try_from(seq.get_var_int()?.0)
        .map_err(|_| ReadingError::Message("negative JukeboxSong holder id".into()))?;
    if raw == 0 {
        let sound_raw = seq.get_var_int()?.0;
        if sound_raw < 0 {
            return Err(ReadingError::Message("negative sound holder id".into()));
        }
        if sound_raw == 0 {
            let _ = seq.get_str()?;
            if seq.get_bool()? {
                let _ = seq.get_f32()?;
            }
        }
        let description = seq.get_nbt_with_version(&version)?;
        let length = seq.get_f32()?;
        let output = seq.get_var_int()?.0;
        if description.is_none()
            || !length.is_finite()
            || length <= 0.0
            || !(0..=15).contains(&output)
        {
            return Err(ReadingError::Message("Invalid inline jukebox song".into()));
        }
        return Ok(None);
    }
    if song_count != 0 && raw > song_count {
        return Err(ReadingError::Message(
            "Jukebox song outside login registry".into(),
        ));
    }
    if let Some(song) = JukeboxSong::from_java_id(raw - 1, version) {
        return Ok(Some(JukeboxPlayableImpl {
            song: song.registry_key(),
        }));
    }
    if song_count != 0 {
        return Ok(None);
    }
    Err(ReadingError::Message("Unknown jukebox song holder".into()))
}

impl DataComponentCodec<Self> for JukeboxPlayableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        write_jukebox(self, seq, JavaMinecraftVersion::V_26_4)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        read_jukebox(seq, JavaMinecraftVersion::V_26_4)
    }
}

impl DataComponentCodec<Self> for ProvidesBannerPatternsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(self.key.strip_prefix('#').unwrap_or(&self.key))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let tag = seq.get_str()?;
        let key = if tag.starts_with('#') {
            Cow::Owned(tag.to_string())
        } else {
            Cow::Owned(format!("#{tag}"))
        };
        Ok(Self { key })
    }
}

impl DataComponentCodec<Self> for RecipesImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            recipes: Cow::Borrowed(&[]),
        })
    }
}

impl DataComponentCodec<Self> for LodestoneTrackerImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        if let Some(target) = &self.target {
            seq.write_bool(true)?;
            seq.write_string(&target.dimension)?;
            let pos = sculith_util::math::position::BlockPos::new(target.x, target.y, target.z);
            seq.write_block_pos(&pos, &JavaMinecraftVersion::V_26_2)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_bool(self.tracked)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let target = if seq.get_bool()? {
            let dimension = seq.get_str()?.to_string();
            let pos = seq.get_block_pos(&JavaMinecraftVersion::V_26_2)?;
            Some(sculith_data::data_component_impl::LodestoneTarget {
                dimension,
                x: pos.0.x,
                y: pos.0.y,
                z: pos.0.z,
            })
        } else {
            None
        };
        let tracked = seq.get_bool()?;
        Ok(Self { target, tracked })
    }
}

impl DataComponentCodec<Self> for ProfileImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_bool(false)?;
        if let Some(name) = &self.name {
            seq.write_bool(true)?;
            seq.write_string(name)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(id) = &self.id {
            seq.write_bool(true)?;
            let uuid = uuid::Uuid::from_u128(
                ((id[0] as u128) << 96)
                    | ((id[1] as u128 & 0xFFFFFFFF) << 64)
                    | ((id[2] as u128 & 0xFFFFFFFF) << 32)
                    | (id[3] as u128 & 0xFFFFFFFF),
            );
            seq.write_uuid(&uuid)?;
        } else {
            seq.write_bool(false)?;
        }
        seq.write_var_int(&VarInt::from(self.properties.len() as i32))?;
        for prop in &self.properties {
            seq.write_string(&prop.name)?;
            seq.write_string(&prop.value)?;
            if let Some(sig) = &prop.signature {
                seq.write_bool(true)?;
                seq.write_string(sig)?;
            } else {
                seq.write_bool(false)?;
            }
        }
        if let Some(texture) = &self.texture {
            seq.write_bool(true)?;
            seq.write_string(texture)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(cape) = &self.cape {
            seq.write_bool(true)?;
            seq.write_string(cape)?;
        } else {
            seq.write_bool(false)?;
        }
        if let Some(elytra) = &self.elytra {
            seq.write_bool(true)?;
            seq.write_string(elytra)?;
        } else {
            seq.write_bool(false)?;
        }
        if self.model.is_some() {
            seq.write_bool(true)?;
            seq.write_var_int(&VarInt(0))?;
        } else {
            seq.write_bool(false)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let full_profile = seq.get_bool()?;
        let mut name = None;
        let mut id = None;
        let mut properties = Vec::new();
        if full_profile {
            let uuid = seq.get_uuid()?;
            let u = uuid.as_u128();
            id = Some([
                (u >> 96) as i32,
                (u >> 64) as i32,
                (u >> 32) as i32,
                u as i32,
            ]);
            name = Some(seq.get_str()?.to_string());
        } else {
            if seq.get_bool()? {
                name = Some(seq.get_str()?.to_string());
            }
            if seq.get_bool()? {
                let uuid = seq.get_uuid()?;
                let u = uuid.as_u128();
                id = Some([
                    (u >> 96) as i32,
                    (u >> 64) as i32,
                    (u >> 32) as i32,
                    u as i32,
                ]);
            }
        }
        let props_len = seq.get_var_int()?.0 as usize;
        for _ in 0..props_len {
            let prop_name = seq.get_str()?.to_string();
            let prop_value = seq.get_str()?.to_string();
            let sig = if seq.get_bool()? {
                Some(seq.get_str()?.to_string())
            } else {
                None
            };
            properties.push(sculith_data::data_component_impl::ProfileProperty {
                name: prop_name,
                value: prop_value,
                signature: sig,
            });
        }
        let texture = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let cape = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let elytra = if seq.get_bool()? {
            Some(seq.get_str()?.to_string())
        } else {
            None
        };
        let model = if seq.get_bool()? {
            let _ = seq.get_var_int()?;
            Some("wide".to_string())
        } else {
            None
        };
        Ok(Self {
            name,
            id,
            properties,
            texture,
            cape,
            elytra,
            model,
        })
    }
}

impl DataComponentCodec<Self> for NoteBlockSoundImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_string(&self.sound)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let sound = seq.get_str()?.to_string();
        Ok(Self { sound })
    }
}

impl DataComponentCodec<Self> for BannerPatternsImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.layers.len() as i32))?;
        for layer in &self.layers {
            seq.write_var_int(&VarInt(0))?;
            seq.write_var_int(&VarInt::from(layer.color.id() as i32))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let len = read_count(seq, usize::MAX)?;
        let mut layers = Vec::with_capacity(len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..len {
            let _pattern = seq.get_var_int()?.0;
            let color_id = seq.get_var_int()?.0 as u8;
            let color = sculith_data::dye_color::DyeColor::by_id(color_id).unwrap_or_default();
            layers.push(sculith_data::data_component_impl::BannerPatternLayer {
                pattern: String::new(),
                color,
            });
        }
        Ok(Self { layers })
    }
}

impl DataComponentCodec<Self> for BaseColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let color_id =
            sculith_data::dye_color::DyeColor::by_name(&self.color).map_or(0, |c| c.id() as i32);
        seq.write_var_int(&VarInt::from(color_id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0 as u8;
        let color = sculith_data::dye_color::DyeColor::by_id(id)
            .map_or("white", |c| c.name())
            .to_string();
        Ok(Self { color })
    }
}

impl VersionedComponentCodec for PotDecorationsImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        for side in [&self.back, &self.left, &self.right, &self.front] {
            if let Some(stack) = side {
                seq.write_bool(true)?;
                serialize_item_stack_template(stack, seq, context)?;
            } else {
                seq.write_bool(false)?;
            }
        }
        Ok(())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let mut read_side =
            || -> Result<Option<sculith_data::item_stack::ItemStack>, ReadingError> {
                if seq.get_bool()? {
                    Ok(Some(deserialize_item_stack_template(seq, context)?))
                } else {
                    Ok(None)
                }
            };
        Ok(Self {
            back: read_side()?,
            left: read_side()?,
            right: read_side()?,
            front: read_side()?,
        })
    }
}

impl VersionedComponentCodec for ContainerImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        // The wire slot is the list index. Sparse or unordered saved items
        // must keep their positions when the component is sent back.
        let mut slots = [None; MAX_CONTAINER_SLOTS];
        let mut len = 0;
        for (slot, stack) in &self.items {
            let index = usize::from(*slot);
            if slots[index].replace(stack).is_some() {
                return Err(WritingError::Message("Duplicate container slot".into()));
            }
            len = len.max(index + 1);
        }
        seq.write_var_int(&VarInt(len as i32))?;
        for slot in &slots[..len] {
            seq.write_option(slot, |w, stack| {
                serialize_item_stack_template(stack, w, context)
            })?;
        }
        Ok(())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let len = read_count(seq, MAX_CONTAINER_SLOTS)?;
        let mut items = Vec::with_capacity(len);
        for slot in 0..len {
            if seq.get_bool()? {
                let stack = deserialize_item_stack_template(seq, context)?;
                items.push((slot as u8, stack));
            }
        }
        Ok(Self { items })
    }
}

impl DataComponentCodec<Self> for BlockStateImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.properties.len() as i32))?;
        for (k, v) in self.properties.iter() {
            seq.write_string(k)?;
            seq.write_string(v)?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let len = read_count(seq, usize::MAX)?;
        let mut properties = Vec::with_capacity(len.min(MAX_INITIAL_COLLECTION_SIZE));
        for _ in 0..len {
            let k = seq.get_str()?.to_string();
            let v = seq.get_str()?.to_string();
            properties.push((Cow::Owned(k), Cow::Owned(v)));
        }
        Ok(Self {
            properties: Cow::Owned(properties),
        })
    }
}

impl DataComponentCodec<Self> for BeesImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.bees.len() as i32))?;
        for bee in &self.bees {
            let comp = bee.extract_compound();
            let entity_data = comp
                .and_then(|c| c.get_compound("entity_data"))
                .cloned()
                .unwrap_or_default();
            let ticks = comp.and_then(|c| c.get_int("ticks_in_hive")).unwrap_or(0);
            let min_ticks = comp
                .and_then(|c| c.get_int("min_ticks_in_hive"))
                .unwrap_or(0);
            seq.write_var_int(&VarInt(i32::from(EntityType::BEE.id)))?;
            seq.write_nbt(NbtTag::Compound(entity_data))?;
            seq.write_var_int(&VarInt(ticks))?;
            seq.write_var_int(&VarInt(min_ticks))?;
        }
        Ok(())
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let len = seq.get_var_int()?.0 as usize;
        let mut bees = Vec::with_capacity(len.min(64));
        for _ in 0..len {
            let _entity_type = seq.get_var_int()?;
            let nbt = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            let ticks = seq.get_var_int()?.0;
            let min_ticks = seq.get_var_int()?.0;
            let mut bee_comp = sculith_nbt::compound::NbtCompound::new();
            if let Some(NbtTag::Compound(c)) = nbt {
                bee_comp.put_compound("entity_data", c);
            }
            bee_comp.put_int("ticks_in_hive", ticks);
            bee_comp.put_int("min_ticks_in_hive", min_ticks);
            bees.push(NbtTag::Compound(bee_comp));
        }
        Ok(Self { bees })
    }
}

impl VersionedComponentCodec for SulfurCubeContentImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        serialize_item_stack_template(&self.item, seq, context)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let item = deserialize_item_stack_template(seq, context)?;
        Ok(Self { item })
    }
}

impl DataComponentCodec<Self> for LockImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            predicate: sculith_nbt::compound::NbtCompound::new(),
        })
    }
}

impl DataComponentCodec<Self> for ContainerLootImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self {
            loot_table: String::new(),
            seed: 0,
        })
    }
}

impl VersionedComponentCodec for BreakSoundImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        data_to_proto_sound(&self.sound).write_sound(seq, context.registry())
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        Ok(Self {
            sound: read_sound_holder(seq, context.registry())?,
        })
    }
}

impl DataComponentCodec<Self> for InteractAnimationImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.animation_type.to_id()))?;
        seq.write_var_int(&VarInt::from(self.duration))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let anim_id = seq.get_var_int()?.0;
        let animation_type = sculith_data::data_component_impl::SwingAnimationType::from_id(
            anim_id,
        )
        .ok_or_else(|| ReadingError::Message(format!("Invalid SwingAnimationType id {anim_id}")))?;
        let duration = seq.get_var_int()?.0;
        Ok(Self {
            animation_type,
            duration,
        })
    }
}

impl DataComponentCodec<Self> for BlockTransformerImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = match self.transformer.as_ref() {
            "minecraft:hoe" | "hoe" => 1,
            "minecraft:shovel" | "shovel" => 2,
            _ => 0,
        };
        seq.write_var_int(&VarInt(id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let transformer = match id {
            0 => Cow::Borrowed("minecraft:axe"),
            1 => Cow::Borrowed("minecraft:hoe"),
            2 => Cow::Borrowed("minecraft:shovel"),
            _ => {
                return Err(ReadingError::Message(format!(
                    "Invalid BlockTransformer id {id}"
                )));
            }
        };
        Ok(Self { transformer })
    }
}

impl DataComponentCodec<Self> for VillagerFoodImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.nutrition))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let nutrition = seq.get_var_int()?.0;
        Ok(Self { nutrition })
    }
}

impl VersionedComponentCodec for MobVisibilityImpl {
    fn write_versioned(
        &self,
        seq: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        serialize_idset(&self.targeting_entity_types, seq, context.version)?;
        seq.write_f32(self.visibility)
    }

    fn read_versioned(
        seq: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<Self, ReadingError> {
        let targeting_entity_types = deserialize_idset(seq, context.version)?;
        let visibility = seq.get_f32()?;
        // Like vanilla's validated item stacks, the persistent range applies here too.
        if !Self::is_valid_visibility(visibility) {
            return Err(ReadingError::Message(format!(
                "Mob visibility {visibility} outside 0..={}",
                Self::MAX_VISIBILITY
            )));
        }
        Ok(Self {
            targeting_entity_types,
            visibility,
        })
    }
}

impl DataComponentCodec<Self> for ProvidesPotteryPatternImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let id = sculith_data::decorated_pot_pattern::DecoratedPotPattern::from_name(&self.pattern)
            .map_or(0, |p| p.id() as i32);
        seq.write_var_int(&VarInt(id))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let pattern = usize::try_from(id)
            .ok()
            .and_then(|idx| {
                sculith_data::decorated_pot_pattern::DecoratedPotPattern::all().get(idx)
            })
            .map_or(Cow::Borrowed("minecraft:angler"), |p| {
                Cow::Owned(format!("minecraft:{}", p.to_name()))
            });
        Ok(Self { pattern })
    }
}

fn serialize_sign_messages(
    messages: &[Cow<'static, str>; 4],
    filtered_messages: Option<&[Cow<'static, str>; 4]>,
    color: sculith_data::dye_color::DyeColor,
    has_glowing_text: bool,
    seq: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    for msg in messages {
        seq.write_nbt(NbtTag::String(msg.to_string().into()))?;
    }
    if let Some(filtered) = filtered_messages {
        seq.write_bool(true)?;
        for msg in filtered {
            seq.write_nbt(NbtTag::String(msg.to_string().into()))?;
        }
    } else {
        seq.write_bool(false)?;
    }
    seq.write_var_int(&VarInt::from(color.id() as i32))?;
    seq.write_bool(has_glowing_text)
}

type DeserializedSignData = (
    [Cow<'static, str>; 4],
    Option<[Cow<'static, str>; 4]>,
    sculith_data::dye_color::DyeColor,
    bool,
);

fn deserialize_sign_messages(
    seq: &mut impl NetworkReadExt,
) -> Result<DeserializedSignData, ReadingError> {
    let mut messages = [
        Cow::Borrowed(""),
        Cow::Borrowed(""),
        Cow::Borrowed(""),
        Cow::Borrowed(""),
    ];
    for slot in &mut messages {
        let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
        if let Some(t) = tag {
            *slot = Cow::Owned(sculith_util::text::TextComponent::from_nbt(&t).get_text());
        }
    }
    let filtered_messages = if seq.get_bool()? {
        let mut filtered = [
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
            Cow::Borrowed(""),
        ];
        for slot in &mut filtered {
            let tag = seq.get_nbt_with_version(&JavaMinecraftVersion::V_26_2)?;
            if let Some(t) = tag {
                *slot = Cow::Owned(sculith_util::text::TextComponent::from_nbt(&t).get_text());
            }
        }
        Some(filtered)
    } else {
        None
    };
    let color_id = seq.get_var_int()?.0;
    let color = u8::try_from(color_id)
        .ok()
        .and_then(sculith_data::dye_color::DyeColor::by_id)
        .ok_or_else(|| ReadingError::Message(format!("Invalid SignText DyeColor {color_id}")))?;
    let has_glowing_text = seq.get_bool()?;
    Ok((messages, filtered_messages, color, has_glowing_text))
}

impl DataComponentCodec<Self> for SignTextFrontImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        serialize_sign_messages(
            &self.messages,
            self.filtered_messages.as_ref(),
            self.color,
            self.has_glowing_text,
            seq,
        )
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let (messages, filtered_messages, color, has_glowing_text) =
            deserialize_sign_messages(seq)?;
        Ok(Self {
            messages,
            filtered_messages,
            color,
            has_glowing_text,
        })
    }
}

impl DataComponentCodec<Self> for SignTextBackImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        serialize_sign_messages(
            &self.messages,
            self.filtered_messages.as_ref(),
            self.color,
            self.has_glowing_text,
            seq,
        )
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let (messages, filtered_messages, color, has_glowing_text) =
            deserialize_sign_messages(seq)?;
        Ok(Self {
            messages,
            filtered_messages,
            color,
            has_glowing_text,
        })
    }
}

impl DataComponentCodec<Self> for CushionColorImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        seq.write_var_int(&VarInt::from(self.color.id() as i32))
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let id = seq.get_var_int()?.0;
        let color = u8::try_from(id)
            .ok()
            .and_then(sculith_data::dye_color::DyeColor::by_id)
            .ok_or_else(|| ReadingError::Message(format!("Invalid CushionColor id {id}")))?;
        Ok(Self { color })
    }
}

impl DataComponentCodec<Self> for CompostableImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        let layers = match self.chance {
            0.3 => "minecraft:compostable/low",
            0.5 => "minecraft:compostable/low_medium",
            0.65 => "minecraft:compostable/medium",
            0.85 => "minecraft:compostable/medium_high",
            _ => "minecraft:compostable/always_add_one",
        };
        seq.write_bool(false)?;
        seq.write_string(layers)
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let is_direct = seq.get_bool()?;
        let chance = if is_direct {
            let val = seq.get_i32()?;
            if val > 0 { 1.0 } else { 0.3 }
        } else {
            let key = seq.get_str()?;
            match key.strip_prefix("minecraft:").unwrap_or(&key) {
                "compostable/low" => 0.3,
                "compostable/low_medium" => 0.5,
                "compostable/medium" => 0.65,
                "compostable/medium_high" => 0.85,
                _ => 1.0,
            }
        };
        Ok(Self { chance })
    }
}

impl DataComponentCodec<Self> for CookingFuelImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        match &self.burn_time {
            sculith_data::data_component_impl::IntProvider::Inline(val) => {
                seq.write_bool(true)?;
                seq.write_i32(*val)?;
            }
            sculith_data::data_component_impl::IntProvider::Id(id) => {
                seq.write_bool(false)?;
                seq.write_string(id)?;
            }
        }
        match &self.speed_multiplier {
            sculith_data::data_component_impl::FloatProvider::Inline(val) => {
                seq.write_bool(true)?;
                seq.write_f32(*val)
            }
            sculith_data::data_component_impl::FloatProvider::Id(id) => {
                seq.write_bool(false)?;
                seq.write_string(id)
            }
        }
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let burn_time = if seq.get_bool()? {
            sculith_data::data_component_impl::IntProvider::Inline(seq.get_i32()?)
        } else {
            sculith_data::data_component_impl::IntProvider::Id(Cow::Owned(
                seq.get_str()?.to_string(),
            ))
        };
        let speed_multiplier = if seq.get_bool()? {
            sculith_data::data_component_impl::FloatProvider::Inline(seq.get_f32()?)
        } else {
            sculith_data::data_component_impl::FloatProvider::Id(Cow::Owned(
                seq.get_str()?.to_string(),
            ))
        };
        Ok(Self {
            burn_time,
            speed_multiplier,
        })
    }
}

impl DataComponentCodec<Self> for BrewingFuelImpl {
    fn serialize(&self, seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        match &self.uses {
            sculith_data::data_component_impl::IntProvider::Inline(val) => {
                seq.write_bool(true)?;
                seq.write_i32(*val)?;
            }
            sculith_data::data_component_impl::IntProvider::Id(id) => {
                seq.write_bool(false)?;
                seq.write_string(id)?;
            }
        }
        match &self.speed_multiplier {
            sculith_data::data_component_impl::FloatProvider::Inline(val) => {
                seq.write_bool(true)?;
                seq.write_f32(*val)
            }
            sculith_data::data_component_impl::FloatProvider::Id(id) => {
                seq.write_bool(false)?;
                seq.write_string(id)
            }
        }
    }

    fn deserialize(seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        let uses = if seq.get_bool()? {
            sculith_data::data_component_impl::IntProvider::Inline(seq.get_i32()?)
        } else {
            sculith_data::data_component_impl::IntProvider::Id(Cow::Owned(
                seq.get_str()?.to_string(),
            ))
        };
        let speed_multiplier = if seq.get_bool()? {
            sculith_data::data_component_impl::FloatProvider::Inline(seq.get_f32()?)
        } else {
            sculith_data::data_component_impl::FloatProvider::Id(Cow::Owned(
                seq.get_str()?.to_string(),
            ))
        };
        Ok(Self {
            uses,
            speed_multiplier,
        })
    }
}

impl DataComponentCodec<Self> for WaxedImpl {
    fn serialize(&self, _seq: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        Ok(())
    }

    fn deserialize(_seq: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::item_stack::ItemStack;

    fn assert_component_wire<T: DataComponentImpl + PartialEq + 'static>(
        version: JavaMinecraftVersion,
        value: &T,
        expected: &[u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let id = T::get_enum();
        // Start with independent wire bytes so matching reader and writer
        // mistakes cannot hide a wrong registry index.
        let mut input = expected;
        let decoded = deserialize_for_version(id, &mut input, version)?;
        assert!(input.is_empty());
        assert!(get::<T>(decoded.as_ref()) == value, "{id:?} {version:?}");

        let mut encoded = Vec::new();
        serialize_for_version(id, value, &mut encoded, version)?;
        assert_eq!(encoded, expected, "{id:?} {version:?}");
        Ok(())
    }

    #[test]
    fn holder_sets_follow_java_registries_but_keep_server_ids_and_tags()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

        // Java 26.3 / 26.4 server registries: apple 1007 / 1030, cactus 328 / 332,
        // wolf 152 / 154, player 159 / 161 and break_sound 83 / 84.
        let repair = RepairableImpl {
            items: IDSet::IDs(Cow::Owned(vec![&Item::APPLE, &Item::OAK_PLANKS])),
        };
        let tool = ToolImpl {
            rules: Cow::Owned(vec![ToolRule {
                blocks: IDSet::IDs(Cow::Owned(vec![&sculith_data::Block::CACTUS])),
                speed: None,
                correct_for_drops: Some(true),
            }]),
            default_mining_speed: 1.0,
            damage_per_block: 1,
            can_destroy_blocks_in_creative: false,
        };
        let visibility = MobVisibilityImpl {
            targeting_entity_types: IDSet::IDs(Cow::Owned(vec![
                &EntityType::WOLF,
                &EntityType::PLAYER,
            ])),
            visibility: 0.5,
        };
        let tooltip = TooltipDisplayImpl {
            hide_tooltip: false,
            hidden_components: Cow::Owned(vec![
                DataComponent::CustomName,
                DataComponent::BreakSound,
            ]),
        };
        assert_component_wire(V_26_3, &repair, &[3, 0xef, 7, 63])?;
        assert_component_wire(
            V_26_3,
            &tool,
            &[1, 2, 0xc8, 2, 0, 1, 1, 0x3f, 0x80, 0, 0, 1, 0],
        )?;
        assert_component_wire(V_26_3, &visibility, &[3, 0x98, 1, 0x9f, 1, 63, 0, 0, 0])?;
        assert_component_wire(V_26_3, &tooltip, &[0, 2, 6, 83])?;
        for version in [V_26_4, V_26_4_1] {
            assert_component_wire(version, &repair, &[3, 0x86, 8, 75])?;
            assert_component_wire(
                version,
                &tool,
                &[1, 2, 0xcc, 2, 0, 1, 1, 0x3f, 0x80, 0, 0, 1, 0],
            )?;
            assert_component_wire(version, &visibility, &[3, 0x9a, 1, 0xa1, 1, 63, 0, 0, 0])?;
            assert_component_wire(version, &tooltip, &[0, 2, 6, 84])?;
        }

        let ice = RepairableImpl {
            items: IDSet::IDs(Cow::Owned(vec![&Item::ICE_BALL])),
        };
        let mut bytes = Vec::new();
        serialize(DataComponent::Repairable, &ice, &mut bytes)?;
        assert_eq!(bytes, [2, 0x82, 13]);
        let value = deserialize(DataComponent::Repairable, &mut bytes.as_slice())?;
        assert_eq!(get::<RepairableImpl>(value.as_ref()), &ice);
        assert_component_wire(V_26_4_1, &ice, &[2, 0x84, 9])?;

        let tag = RepairableImpl {
            items: IDSet::Tag(Cow::Borrowed("minecraft:logs")),
        };
        for version in [V_26_3, V_26_4, V_26_4_1] {
            assert_component_wire(version, &tag, b"\x00\x0eminecraft:logs")?;
        }
        Ok(())
    }

    #[test]
    fn adventure_predicates_keep_blocks_and_nested_component_registries()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

        let mut exact = NbtCompound::new();
        exact.put_string(
            "minecraft:break_sound",
            "minecraft:entity.experience_orb.pickup".into(),
        );
        let mut part = NbtCompound::new();
        part.put_list("blocks", vec![NbtTag::String("cactus".into())]);
        part.put_compound("components", exact);
        let predicate = NbtTag::List(vec![NbtTag::Compound(part)]);
        let place = CanPlaceOnImpl {
            predicate: predicate.clone(),
        };
        let destroy = CanBreakImpl { predicate };
        let legacy = [1, 1, 2, 0xc8, 2, 0, 0, 1, 83, 0xef, 4, 0];
        let latest = [1, 1, 2, 0xcc, 2, 0, 0, 1, 84, 0xc3, 3, 0];
        for (version, bytes) in [(V_26_3, &legacy), (V_26_4, &latest), (V_26_4_1, &latest)] {
            assert_component_wire(version, &place, bytes)?;
            assert_component_wire(version, &destroy, bytes)?;
        }

        let mut state = NbtCompound::new();
        state.put_string("age", "1".into());
        let mut with_state = NbtCompound::new();
        with_state.put_string("blocks", "#minecraft:logs".into());
        with_state.put_compound("state", state);
        with_state.put_compound("nbt", NbtCompound::new());
        let tagged = CanPlaceOnImpl {
            predicate: NbtTag::List(vec![NbtTag::Compound(with_state)]),
        };
        assert_component_wire(
            V_26_4_1,
            &tagged,
            b"\x01\x01\x00\x0eminecraft:logs\x01\x01\x03age\x01\x011\x01\x0a\x00\x00\x00",
        )?;

        let limit = ComponentContext {
            version: Some(V_26_4_1),
            depth: MAX_TEMPLATE_DEPTH,
        };
        assert!(matches!(
            read_component(DataComponent::CanPlaceOn, &mut latest.as_slice(), limit),
            Err(ReadingError::TooLarge(_))
        ));
        assert!(
            write_component(DataComponent::CanBreak, &destroy, &mut Vec::new(), limit).is_err()
        );
        Ok(())
    }

    #[test]
    fn holder_sets_and_predicates_reject_invalid_or_unsupported_entries() {
        use JavaMinecraftVersion::V_26_4_1;
        for prefix in [
            &[0x81, 0x80, 4][..],
            &[0xff, 0xff, 0xff, 0xff, 15],
            &[0xff, 0xff, 3],
        ] {
            let mut input = vec![2];
            input.extend_from_slice(prefix);
            assert!(
                deserialize_for_version(DataComponent::Repairable, &mut input.as_slice(), V_26_4_1)
                    .is_err()
            );
            assert!(deserialize(DataComponent::Repairable, &mut input.as_slice()).is_err());
        }
        for mut input in [
            &[1, 0, 0, 0, 0, 1, 0][..], // partial value with a type-specific payload
            &[1, 0, 0, 0, 1, 45, 0, 0], // Truncated dispense_behavior with an invalid root tag
            &[1, 0, 0, 0, 1, 0xd4, 2, 1, 0], // 340 must not narrow to 84 (break_sound)
        ] {
            assert!(
                deserialize_for_version(DataComponent::CanBreak, &mut input, V_26_4_1).is_err()
            );
        }
        let mut part = NbtCompound::new();
        part.put_list("blocks", vec![NbtTag::String("minecraft:missing".into())]);
        let invalid = CanPlaceOnImpl {
            predicate: NbtTag::Compound(part),
        };
        assert!(
            serialize_for_version(
                DataComponent::CanPlaceOn,
                &invalid,
                &mut Vec::new(),
                V_26_4_1
            )
            .is_err()
        );
    }

    #[test]
    fn freezing_consumption_projects_only_for_legacy_java() -> Result<(), Box<dyn std::error::Error>>
    {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let status = StatusEffectInstance {
            effect_id: Cow::Borrowed(StatusEffect::FREEZING.minecraft_name),
            amplifier: 0,
            duration: 20,
            ambient: false,
            show_particles: true,
            show_icon: true,
        };
        let death = DeathProtectionImpl {
            death_effects: Cow::Owned(vec![
                ConsumeEffect::ApplyEffects((Cow::Owned(vec![status]), 1.0)),
                ConsumeEffect::RemoveEffects(IDSet::IDs(Cow::Owned(vec![&StatusEffect::FREEZING]))),
            ]),
        };
        let current = [2, 0, 1, 40, 0, 20, 0, 1, 1, 0, 63, 128, 0, 0, 1, 2, 40];
        let legacy = [2, 0, 1, 1, 0, 20, 0, 1, 1, 0, 63, 128, 0, 0, 1, 2, 1];
        let id = DataComponent::DeathProtection;
        for version in [V_26_4, V_26_4_1] {
            assert_component_wire(version, &death, &current)?;
        }
        let mut encoded = Vec::new();
        serialize_for_version(id, &death, &mut encoded, V_26_3)?;
        assert_eq!(encoded, legacy);
        assert!(deserialize_for_version(id, &mut current.as_slice(), V_26_3).is_err());
        assert!(deserialize_for_version(id, &mut &[1, 1, 2, 40][..], V_26_3).is_err());
        encoded.clear();
        serialize(id, &death, &mut encoded)?;
        assert_eq!(encoded, current);
        Ok(())
    }

    #[test]
    fn consumable_sounds_follow_the_player_registry() -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let value = ConsumableImpl::new(
            1.0,
            ConsumeAnimation::Eat,
            IdOr::Id(Sound::EntityExperienceOrbPickup),
            true,
            Cow::Owned(vec![
                ConsumeEffect::PlaySound(IdOr::Id(Sound::BlockAmethystBlockBreak)),
                ConsumeEffect::PlaySound(IdOr::Id(Sound::BlockBambooWoodDoorClose)),
                ConsumeEffect::ClearAllEffects,
            ]),
        );
        // Holder IDs (wire + 1) are 623, 30, 131 on 777 and 451, 1628,
        // 88 on 778/779. Both nested VarInts change width.
        let legacy = [0x3f, 0x80, 0, 0, 1, 0xef, 4, 1, 3, 4, 30, 4, 0x83, 1, 2];
        let current = [0x3f, 0x80, 0, 0, 1, 0xc3, 3, 1, 3, 4, 0xdc, 12, 4, 88, 2];
        assert_component_wire(V_26_3, &value, &legacy)?;
        for version in [V_26_4, V_26_4_1] {
            assert_component_wire(version, &value, &current)?;
        }
        Ok(())
    }

    #[test]
    fn sound_holders_preserve_names_ranges_and_empty_events()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let custom = BreakSoundImpl {
            sound: IdOr::Value(SoundEvent::new("guild:food.crunch".into(), Some(4.0))),
        };
        let named = b"\x00\x11guild:food.crunch\x01\x40\x80\x00\x00";
        for version in [V_26_3, V_26_4, V_26_4_1] {
            assert_component_wire(version, &custom, named)?;
        }
        let empty = BreakSoundImpl {
            sound: IdOr::Id(Sound::IntentionallyEmpty),
        };
        assert_component_wire(V_26_3, &empty, &[0xe0, 8])?;
        for version in [V_26_4, V_26_4_1] {
            let id = DataComponent::BreakSound;
            let mut encoded = Vec::new();
            serialize_for_version(id, &empty, &mut encoded, version)?;
            let direct = b"\x00\x1dminecraft:intentionally_empty\x00";
            assert_eq!(encoded.as_slice(), direct);
            let inline = BreakSoundImpl {
                sound: IdOr::Value(SoundEvent::new(
                    "minecraft:intentionally_empty".into(),
                    None,
                )),
            };
            assert_component_wire(version, &inline, direct)?;
        }
        Ok(())
    }

    #[test]
    fn newer_sound_ids_survive_as_inline_names() -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let id = DataComponent::BreakSound;
        // Wire ID 1404 is a sand step on 777 and a Frostbite sound on 778/779.
        let holder = [0xfd, 10];
        let old = BreakSoundImpl {
            sound: IdOr::Id(Sound::BlockSandStep),
        };
        assert_component_wire(V_26_3, &old, &holder)?;
        let expected = BreakSoundImpl {
            sound: IdOr::Value(SoundEvent::new(
                "minecraft:entity.frostbite.ambient".into(),
                None,
            )),
        };
        for version in [V_26_4, V_26_4_1] {
            let decoded = deserialize_for_version(id, &mut holder.as_slice(), version)?;
            assert_eq!(get::<BreakSoundImpl>(decoded.as_ref()), &expected);
            assert_component_wire(
                version,
                &expected,
                b"\x00\x22minecraft:entity.frostbite.ambient\x00",
            )?;
        }
        Ok(())
    }

    #[test]
    fn equipment_and_combat_components_map_both_sound_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::V_26_4_1;
        let equip = EquippableImpl {
            slot: &EquipmentSlot::HEAD,
            equip_sound: IdOr::Id(Sound::BlockAmethystBlockBreak),
            asset_id: None,
            camera_overlay: None,
            allowed_entities: None,
            dispensable: true,
            swappable: true,
            damage_on_hurt: true,
            equip_on_interact: false,
            can_be_sheared: false,
            shearing_sound: IdOr::Id(Sound::BlockBambooWoodDoorClose),
        };
        assert_component_wire(V_26_4_1, &equip, &[4, 0xdc, 12, 0, 0, 0, 1, 1, 1, 0, 0, 88])?;
        let restricted = EquippableImpl {
            allowed_entities: Some(IDSet::IDs(Cow::Owned(vec![
                &EntityType::HORSE,
                &EntityType::PIG,
            ]))),
            ..equip
        };
        assert_component_wire(
            JavaMinecraftVersion::V_26_3,
            &restricted,
            &[4, 30, 0, 0, 1, 3, 67, 101, 1, 1, 1, 0, 0, 0x83, 1],
        )?;
        assert_component_wire(
            V_26_4_1,
            &restricted,
            &[4, 0xdc, 12, 0, 0, 1, 3, 68, 103, 1, 1, 1, 0, 0, 88],
        )?;
        let death = DeathProtectionImpl {
            death_effects: Cow::Owned(vec![ConsumeEffect::PlaySound(IdOr::Id(
                Sound::EntityExperienceOrbPickup,
            ))]),
        };
        assert_component_wire(V_26_4_1, &death, &[1, 4, 0xc3, 3])?;
        let shield = BlocksAttacksImpl {
            block_delay_seconds: 0.0,
            disable_cooldown_scale: 0.0,
            damage_reductions: Cow::Borrowed(&[]),
            item_damage: ItemDamageFunction {
                threshold: 0.0,
                base: 0.0,
                factor: 0.0,
            },
            bypassed_by: None,
            block_sound: None,
            disabled_sound: Some(IdOr::Id(Sound::EntityExperienceOrbPickup)),
        };
        let mut shield_bytes = vec![0; 22];
        shield_bytes.extend([0, 1, 0xc3, 3]);
        assert_component_wire(V_26_4_1, &shield, &shield_bytes)?;
        let piercing = PiercingWeaponImpl {
            deals_knockback: true,
            dismounts: false,
            sound: Some(IdOr::Id(Sound::BlockBambooWoodDoorClose)),
            hit_sound: Some(IdOr::Id(Sound::BlockAmethystBlockBreak)),
        };
        assert_component_wire(V_26_4_1, &piercing, &[1, 0, 1, 88, 1, 0xdc, 12])?;
        let kinetic = KineticWeaponImpl {
            contact_cooldown_ticks: 0,
            delay_ticks: 0,
            dismount_conditions: None,
            knockback_conditions: None,
            damage_conditions: None,
            forward_movement: 0.0,
            damage_multiplier: 0.0,
            sound: Some(IdOr::Id(Sound::BlockBambooWoodDoorClose)),
            hit_sound: None,
        };
        let mut kinetic_bytes = vec![0; 13];
        kinetic_bytes.extend([1, 88, 0]);
        assert_component_wire(V_26_4_1, &kinetic, &kinetic_bytes)?;
        Ok(())
    }

    #[test]
    fn bad_sound_holders_never_wrap_or_disappear() {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let id = DataComponent::BreakSound;
        for version in [V_26_3, V_26_4, V_26_4_1] {
            for mut input in [
                &[0x81, 0x80, 4][..],          // 65537 would wrap to the first sound
                &[0xff, 0xff, 0xff, 0xff, 15], // -1
                &[0x80, 0x80, 0x80, 0x80, 8],  // i32::MIN
                &[0x80],                       // truncated VarInt
                &[0, 1, b'a', 1],              // missing inline range
            ] {
                assert!(deserialize_for_version(id, &mut input, version).is_err());
            }
            let invalid = if version == V_26_3 {
                [0xc8, 15]
            } else {
                [0x82, 16]
            };
            assert!(deserialize_for_version(id, &mut invalid.as_slice(), version).is_err());
            let optional = [1, 0, 1, invalid[0], invalid[1], 0];
            assert!(
                deserialize_for_version(
                    DataComponent::PiercingWeapon,
                    &mut optional.as_slice(),
                    version
                )
                .is_err()
            );
        }
    }

    fn apple_with_sound() -> ItemStack {
        let sound = BreakSoundImpl {
            sound: IdOr::Id(Sound::EntityExperienceOrbPickup),
        };
        ItemStack::new_with_component(
            2,
            &sculith_data::item::Item::APPLE,
            vec![
                (DataComponent::BreakSound, Some(sound.to_dyn())),
                (DataComponent::PotionContents, None),
            ],
        )
    }

    #[test]
    fn nested_templates_use_the_same_item_component_and_sound_registry()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let contents = BundleContentsImpl::new(vec![apple_with_sound()]);
        // Apple, count two, one added break sound and one removed component.
        // The IDs are 1007/83/623/53 on 777 and 1030/84/451/54 on 778/779.
        let legacy = [1, 0xef, 7, 2, 1, 1, 83, 0xef, 4, 53];
        let current = [1, 0x86, 8, 2, 1, 1, 84, 0xc3, 3, 54];
        assert_component_wire(V_26_3, &contents, &legacy)?;
        for version in [V_26_4, V_26_4_1] {
            assert_component_wire(version, &contents, &current)?;
            let remainder = UseRemainderImpl {
                remainder: Some(apple_with_sound()),
            };
            assert_component_wire(version, &remainder, &current[1..])?;
        }
        Ok(())
    }

    #[test]
    fn unversioned_component_io_keeps_stable_server_items() -> Result<(), Box<dyn std::error::Error>>
    {
        use JavaMinecraftVersion::{V_26_3, V_26_4_1};
        let id = DataComponent::BundleContents;
        let bundle =
            BundleContentsImpl::new(vec![ItemStack::new(1, &sculith_data::item::Item::ICE_BALL)]);
        let mut bytes = Vec::new();
        serialize(id, &bundle, &mut bytes)?;
        // The plugin ID is neither the older Java fallback nor the new wire ID.
        assert_eq!(bytes, [1, 0x82, 13, 1, 0, 0]);
        let decoded = deserialize(id, &mut bytes.as_slice())?;
        assert_eq!(get::<BundleContentsImpl>(decoded.as_ref()), &bundle);
        assert_component_wire(V_26_4_1, &bundle, &[1, 0x84, 9, 1, 0, 0])?;
        bytes.clear();
        serialize_for_version(id, &bundle, &mut bytes, V_26_3)?;
        assert_eq!(bytes, [1, 0xec, 8, 1, 0, 0]);
        Ok(())
    }

    #[test]
    fn nested_containers_preserve_sparse_slot_positions() -> Result<(), Box<dyn std::error::Error>>
    {
        use JavaMinecraftVersion::V_26_4_1;
        let id = DataComponent::Container;
        let mut value = ContainerImpl {
            items: vec![(3, apple_with_sound())],
        };
        let expected = [4, 0, 0, 0, 1, 0x86, 8, 2, 1, 1, 84, 0xc3, 3, 54];
        let mut bytes = Vec::new();
        serialize_for_version(id, &value, &mut bytes, V_26_4_1)?;
        assert_eq!(bytes, expected);
        let decoded = deserialize_for_version(id, &mut expected.as_slice(), V_26_4_1)?;
        let items = &get::<ContainerImpl>(decoded.as_ref()).items;
        assert!(matches!(items.as_slice(), [(3, stack)] if stack.are_equal(&apple_with_sound())));
        value.items.push((3, apple_with_sound()));
        assert!(serialize_for_version(id, &value, &mut Vec::new(), V_26_4_1).is_err());
        Ok(())
    }

    #[test]
    fn nested_template_depth_is_bounded_in_both_directions()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::V_26_4_1;
        let id = DataComponent::BundleContents;
        let mut bundle = BundleContentsImpl::EMPTY;
        let mut wire = Vec::new();
        for _ in 0..MAX_TEMPLATE_DEPTH {
            // One bundle (1177) whose only patch is bundle_contents (53).
            wire.extend([1, 0x99, 9, 1, 1, 0, 53]);
            bundle = BundleContentsImpl::new(vec![ItemStack::new_with_component(
                1,
                &sculith_data::item::Item::BUNDLE,
                vec![(id, Some(bundle.to_dyn()))],
            )]);
        }
        wire.push(0);
        assert_component_wire(V_26_4_1, &bundle, &wire)?;
        let mut too_deep = vec![1, 0x99, 9, 1, 1, 0, 53];
        too_deep.extend(wire);
        assert!(matches!(
            deserialize_for_version(id, &mut too_deep.as_slice(), V_26_4_1),
            Err(ReadingError::TooLarge(_))
        ));
        let outer = BundleContentsImpl::new(vec![ItemStack::new_with_component(
            1,
            &sculith_data::item::Item::BUNDLE,
            vec![(id, Some(bundle.to_dyn()))],
        )]);
        assert!(serialize_for_version(id, &outer, &mut Vec::new(), V_26_4_1).is_err());
        Ok(())
    }

    #[test]
    fn jukebox_holders_follow_the_negotiated_disc_ids() -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        let id = DataComponent::JukeboxPlayable;
        for (version, source, holder, target) in [
            (
                V_26_3,
                JukeboxSong::LavaChicken,
                11,
                JukeboxSong::LavaChicken,
            ),
            (V_26_4_1, JukeboxSong::Ward, 22, JukeboxSong::Ward),
            (V_26_3, JukeboxSong::Flurry, 6, JukeboxSong::Cat),
            (V_26_4, JukeboxSong::Flurry, 23, JukeboxSong::Flurry),
            (V_26_4_1, JukeboxSong::Flurry, 23, JukeboxSong::Flurry),
        ] {
            let value = JukeboxPlayableImpl {
                song: source.registry_key(),
            };
            let mut bytes = Vec::new();
            serialize_for_version(id, &value, &mut bytes, version)?;
            assert_eq!(bytes, [holder]);
            let decoded = deserialize_for_version(id, &mut bytes.as_slice(), version)?;
            assert_eq!(
                get::<JukeboxPlayableImpl>(decoded.as_ref()).song,
                target.registry_key()
            );
        }
        assert!(deserialize_for_version(id, &mut [23u8].as_slice(), V_26_3).is_err());
        assert!(deserialize_for_version(id, &mut [24u8].as_slice(), V_26_4_1).is_err());
        Ok(())
    }

    fn textured_profile() -> ProfileImpl {
        ProfileImpl {
            name: Some("Notch".to_string()),
            properties: vec![ProfileProperty {
                name: "textures".to_string(),
                value: "eyJ0ZXh0dXJlcyI6e319".to_string(),
                signature: None,
            }],
            ..Default::default()
        }
    }

    /// The wire form vanilla expects for `textured_profile`.
    fn textured_profile_bytes() -> Vec<u8> {
        let mut bytes = vec![
            0, // partial profile tag
            1, 5, // name present, 5 bytes
        ];
        bytes.extend_from_slice(b"Notch");
        bytes.push(0); // no id
        bytes.push(1); // one property
        bytes.push(8); // property name, 8 bytes
        bytes.extend_from_slice(b"textures");
        bytes.push(20); // property value, 20 bytes
        bytes.extend_from_slice(b"eyJ0ZXh0dXJlcyI6e319");
        bytes.push(0); // no signature
        bytes.extend_from_slice(&[0, 0, 0, 0]); // no texture, cape, elytra, model
        bytes
    }

    #[test]
    fn partial_profile_is_written_with_a_false_tag() {
        let mut encoded = Vec::new();
        textured_profile().serialize(&mut encoded).unwrap();
        assert_eq!(encoded, textured_profile_bytes());
    }

    #[test]
    fn partial_profile_is_read_as_name_then_id() {
        let decoded = ProfileImpl::deserialize(&mut textured_profile_bytes().as_slice()).unwrap();
        assert_eq!(decoded, textured_profile());
    }

    #[test]
    fn full_profile_is_read_as_id_then_name() {
        let id = uuid::Uuid::from_u128(0x0000_0001_0000_0002_0000_0003_0000_0004);
        let mut encoded = vec![1];
        encoded.extend_from_slice(id.as_bytes());
        encoded.push(5);
        encoded.extend_from_slice(b"Notch");
        encoded.extend_from_slice(&[0, 0, 0, 0, 0]);

        let decoded = ProfileImpl::deserialize(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded.name.as_deref(), Some("Notch"));
        assert_eq!(decoded.id, Some([1, 2, 3, 4]));
    }

    #[test]
    fn variant_components_use_vanilla_network_ids() {
        let mut encoded = Vec::new();
        SalmonSizeImpl {
            value: Cow::Borrowed("large"),
        }
        .serialize(&mut encoded)
        .unwrap();
        TropicalFishPatternImpl {
            value: Cow::Borrowed("stripey"),
        }
        .serialize(&mut encoded)
        .unwrap();
        SheepColorImpl {
            value: Cow::Borrowed("red"),
        }
        .serialize(&mut encoded)
        .unwrap();
        // Holders send the registry id plus one.
        PaintingVariantImpl {
            value: Cow::Borrowed("minecraft:alban"),
        }
        .serialize(&mut encoded)
        .unwrap();
        assert_eq!(encoded, [2, 0x81, 0x02, 14, 1]);

        let clamped = SalmonSizeImpl::deserialize(&mut [9u8].as_slice()).unwrap();
        assert_eq!(clamped.value, "large");

        let min_holder = [0x80, 0x80, 0x80, 0x80, 0x08];
        assert!(PaintingVariantImpl::deserialize(&mut min_holder.as_slice()).is_err());
    }

    #[test]
    fn all_default_item_components_serialize_and_deserialize() {
        for id in 0..=2000 {
            let Some(item) = sculith_data::item::Item::from_id(id) else {
                continue;
            };
            for (comp, val) in item.components {
                if *comp == DataComponent::EntityData {
                    // Static Item constants use nbt: None because NbtCompound is not const-constructible.
                    continue;
                }
                let mut buf = Vec::new();
                serialize(*comp, *val, &mut buf).unwrap_or_else(|e| {
                    panic!("Failed to serialize {comp:?} on {}: {e}", item.registry_key)
                });
                let mut slice = buf.as_slice();
                let _decoded = deserialize(*comp, &mut slice).unwrap_or_else(|e| {
                    panic!(
                        "Failed to deserialize {comp:?} on {}: {e}",
                        item.registry_key
                    )
                });
                assert!(
                    slice.is_empty(),
                    "Trailing bytes after deserializing {comp:?} on {}: {} bytes left",
                    item.registry_key,
                    slice.len()
                );
            }
        }
    }

    #[test]
    fn oversized_registry_lists_stop_at_the_count() {
        for (component, header) in [
            (DataComponent::Repairable, 0x82), // holder count plus one
            (DataComponent::CanBreak, 0x81),
            (DataComponent::Tool, 0x81),
        ] {
            let bytes = [header, 0x80, 0x04, 0x01];
            let mut input = bytes.as_slice();
            assert!(matches!(
                deserialize_for_version(component, &mut input, JavaMinecraftVersion::V_26_4_1),
                Err(ReadingError::TooLarge(_))
            ));
            assert_eq!(input, &[1]);
        }
    }

    #[test]
    fn oversized_tool_rule_count_is_rejected_without_preallocating() {
        for count in [
            [0xFF, 0xFF, 0xFF, 0xFF, 0x07],
            [0xFF, 0xFF, 0xFF, 0xFF, 0x0F],
        ] {
            assert!(ToolImpl::deserialize(&mut count.as_slice()).is_err());
        }
    }

    #[test]
    fn trim_rejects_out_of_range_material_references() {
        let past_end = TrimMaterial::all().len() as i32 + 1;
        for material in [0, past_end, 65537, -65535, i32::MIN] {
            let mut encoded = Vec::new();
            encoded.write_var_int(&VarInt(material)).unwrap();
            encoded.write_var_int(&VarInt(1)).unwrap();
            assert!(
                TrimImpl::deserialize(&mut encoded.as_slice()).is_err(),
                "material reference {material} was accepted"
            );
        }
    }

    fn enchantment_wire_bytes(id: u8, level: i32) -> Vec<u8> {
        let mut encoded = Vec::new();
        encoded.write_var_int(&VarInt(1)).unwrap();
        encoded.write_var_int(&VarInt(i32::from(id))).unwrap();
        encoded.write_var_int(&VarInt(level)).unwrap();
        encoded
    }

    #[test]
    fn enchantment_levels_outside_the_vanilla_range_are_rejected() {
        for level in [1, 255] {
            assert!(
                EnchantmentsImpl::deserialize(
                    &mut enchantment_wire_bytes(Enchantment::RIPTIDE.id, level).as_slice()
                )
                .is_ok(),
                "level {level} was rejected"
            );
        }
        for level in [-1, 0, 256, 2000] {
            assert!(
                EnchantmentsImpl::deserialize(
                    &mut enchantment_wire_bytes(Enchantment::RIPTIDE.id, level).as_slice()
                )
                .is_err(),
                "level {level} was accepted"
            );
        }
        assert!(
            StoredEnchantmentsImpl::deserialize(
                &mut enchantment_wire_bytes(Enchantment::MENDING.id, 2000).as_slice()
            )
            .is_err()
        );
    }

    #[test]
    fn map_decorations_use_unnamed_network_nbt() -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::map_decoration::MapDecorationType;

        // Anonymous root, then the Paper treasure marker in a non-sorted field order.
        let mut wire = b"\x0a\x0a\x00\x01+\x08\x00\x04type\x00\x0fminecraft:red_x".to_vec();
        wire.extend_from_slice(b"\x05\x00\x08rotation");
        wire.extend_from_slice(&180.0f32.to_be_bytes());
        wire.extend_from_slice(b"\x06\x00\x01z");
        wire.extend_from_slice(&(-343.0f64).to_be_bytes());
        wire.extend_from_slice(b"\x06\x00\x01x");
        wire.extend_from_slice(&9.0f64.to_be_bytes());
        wire.extend_from_slice(&[0, 0, 37]);
        let target = MapDecorationsImpl::target(&MapDecorationType::RED_X, 9, -343);
        let mut input = wire.as_slice();
        let decoded = deserialize(DataComponent::MapDecorations, &mut input)?;
        assert!(decoded.equal(&target));
        assert_eq!(input, &[37]);

        for version in [JavaMinecraftVersion::V_26_3, JavaMinecraftVersion::V_26_4] {
            let mut bytes = Vec::new();
            serialize_for_version(DataComponent::MapDecorations, &target, &mut bytes, version)?;
            let mut input = bytes.as_slice();
            assert_eq!(
                input.get_nbt_with_version(&version)?,
                Some(target.write_data())
            );
            assert!(input.is_empty());
        }
        Ok(())
    }

    #[test]
    fn map_decorations_reject_bad_network_tags_and_lengths() {
        for mut input in [
            b"\x00".as_slice(),
            b"\x0a\x0a\xff\xff",
            b"\x0a\x0a\x00\x01+\x09\x00\x01x\x03\x7f\xff\xff\xff",
            b"\x0a\x0a\x00\x01+\x08\x00\x04type\xff\xff",
        ] {
            assert!(MapDecorationsImpl::deserialize(&mut input).is_err());
        }
    }

    #[test]
    fn pot_decorations_wire_codec_matches_26_3_composite() {
        let mut named_sherd = sculith_data::item_stack::ItemStack::new(
            1,
            &sculith_data::item::Item::FLOW_POTTERY_SHERD,
        );
        named_sherd.set_data_component(UnbreakableImpl);

        let decorations = PotDecorationsImpl {
            back: Some(named_sherd),
            left: None,
            right: Some(sculith_data::item_stack::ItemStack::new(
                1,
                &sculith_data::item::Item::BRICK,
            )),
            front: None,
        };

        let mut encoded = Vec::new();
        decorations.serialize(&mut encoded).unwrap();
        // Leading byte must be `true` (`1`) for `back`, not a legacy VarInt list length.
        assert_eq!(encoded[0], 1);

        let decoded = PotDecorationsImpl::deserialize(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded, decorations);
        assert!(decoded.left.is_none());
        assert!(decoded.front.is_none());
        assert_eq!(
            decoded.back.as_ref().map(|s| s.item),
            Some(&sculith_data::item::Item::FLOW_POTTERY_SHERD)
        );
        assert!(
            decoded
                .back
                .as_ref()
                .and_then(|s| s.get_data_component::<UnbreakableImpl>())
                .is_some()
        );

        let mut empty_bytes = Vec::new();
        PotDecorationsImpl::EMPTY
            .serialize(&mut empty_bytes)
            .unwrap();
        assert_eq!(empty_bytes, [0, 0, 0, 0]);
        assert_eq!(
            PotDecorationsImpl::deserialize(&mut empty_bytes.as_slice()).unwrap(),
            PotDecorationsImpl::EMPTY
        );
    }

    #[test]
    fn charged_projectiles_use_real_item_templates_and_skip_legacy_placeholders() {
        // Java 26.3: one projectile, arrow registry ID 1009, count one, empty component patch.
        let expected = [1, 0xf1, 0x07, 1, 0, 0];
        let mut body = expected.as_slice();
        let mut charge = ChargedProjectilesImpl::deserialize(&mut body).unwrap();
        assert!(body.is_empty());
        let mut arrow = NbtCompound::new();
        ItemStack::new(1, &sculith_data::item::Item::ARROW).write_item_stack(&mut arrow);
        assert_eq!(charge.projectiles, [arrow]);

        charge.projectiles.insert(0, NbtCompound::new());
        let mut body = Vec::new();
        charge.serialize(&mut body).unwrap();
        assert_eq!(body, expected);
        charge.projectiles.remove(1);
        body.clear();
        charge.serialize(&mut body).unwrap();
        assert_eq!(body, [0]);
    }

    #[test]
    fn charged_projectiles_roundtrip_keeps_metadata_count_and_order() {
        let plain = ItemStack::new(1, &sculith_data::item::Item::ARROW);
        let mut tipped = ItemStack::new(2, &sculith_data::item::Item::TIPPED_ARROW);
        tipped.set_data_component(PotionContentsImpl {
            potion_id: Some(i32::from(sculith_data::potion::Potion::HEALING.id)),
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: None,
        });
        let charge = ChargedProjectilesImpl {
            projectiles: [plain, tipped]
                .iter()
                .map(|stack| {
                    let mut data = NbtCompound::new();
                    stack.write_item_stack(&mut data);
                    data
                })
                .collect(),
        };

        let mut encoded = Vec::new();
        charge.serialize(&mut encoded).unwrap();
        let mut body = encoded.as_slice();
        let decoded = ChargedProjectilesImpl::deserialize(&mut body).unwrap();
        assert!(body.is_empty());
        assert_eq!(decoded, charge);
    }

    #[test]
    fn charged_projectiles_reject_out_of_range_counts() {
        let mut oversized_list = [0x81, 0x08].as_slice(); // 1025 projectiles.
        assert!(ChargedProjectilesImpl::deserialize(&mut oversized_list).is_err());
        let mut oversized_stack = [1, 0xf1, 0x07, 100, 0, 0].as_slice();
        assert!(ChargedProjectilesImpl::deserialize(&mut oversized_stack).is_err());
        let too_many = ChargedProjectilesImpl {
            projectiles: vec![NbtCompound::new(); MAX_CHARGED_PROJECTILES + 1],
        };
        assert!(too_many.serialize(&mut Vec::new()).is_err());
    }

    #[test]
    fn item_components_26_3_wire_roundtrips() {
        fn roundtrip<T: DataComponentImpl + DataComponentCodec<T> + PartialEq + std::fmt::Debug>(
            val: &T,
        ) {
            let mut bytes = Vec::new();
            val.serialize(&mut bytes).unwrap();
            let mut slice = bytes.as_slice();
            let decoded = T::deserialize(&mut slice).unwrap();
            assert!(slice.is_empty(), "leftover bytes for {val:?}");
            assert_eq!(&decoded, val);
        }

        let shield = sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::SHIELD);
        roundtrip(shield.get_data_component::<BlocksAttacksImpl>().unwrap());

        let totem = sculith_data::item_stack::ItemStack::new(
            1,
            &sculith_data::item::Item::TOTEM_OF_UNDYING,
        );
        roundtrip(totem.get_data_component::<DeathProtectionImpl>().unwrap());

        let blaze =
            sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::BLAZE_POWDER);
        roundtrip(blaze.get_data_component::<BrewingFuelImpl>().unwrap());

        let egg = sculith_data::item_stack::ItemStack::new(
            1,
            &sculith_data::item::Item::CHICKEN_SPAWN_EGG,
        );
        roundtrip(egg.get_data_component::<EntityDataImpl>().unwrap());

        let sword =
            sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::NETHERITE_SWORD);
        roundtrip(sword.get_data_component::<DamageResistantImpl>().unwrap());

        let pumpkin =
            sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::CARVED_PUMPKIN);
        roundtrip(
            pumpkin
                .get_data_component::<AttributeModifiersImpl>()
                .unwrap(),
        );

        let stew =
            sculith_data::item_stack::ItemStack::new(1, &sculith_data::item::Item::MUSHROOM_STEW);
        roundtrip(stew.get_data_component::<UseRemainderImpl>().unwrap());

        roundtrip(&TooltipDisplayImpl {
            hide_tooltip: false,
            hidden_components: Cow::Owned(vec![DataComponent::Trim, DataComponent::Enchantments]),
        });

        let mut be_nbt = sculith_nbt::compound::NbtCompound::new();
        be_nbt.put_string("id", "minecraft:chest".to_string());
        be_nbt.put_string("Lock", "key".to_string());
        roundtrip(&BlockEntityDataImpl { nbt: be_nbt });

        let disc = sculith_data::item_stack::ItemStack::new(
            1,
            &sculith_data::item::Item::MUSIC_DISC_PRECIPICE,
        );
        roundtrip(disc.get_data_component::<JukeboxPlayableImpl>().unwrap());

        roundtrip(&WrittenBookContentImpl {
            title: "Chronicle".to_string(),
            author: "Alex".to_string(),
            generation: 2,
            pages: vec![sculith_util::text::TextComponent::text("Page 1")],
            resolved: true,
        });
    }
}

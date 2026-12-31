use crate::VarInt;
use crate::codec::data_component::{
    ComponentContext, DataComponentCodec, deserialize_for_version, read_component,
    read_jukebox_holder, serialize_for_version, write_component,
};
use crate::ser::{NetworkReadExt, NetworkWriteExt, ReadingError, WritingError};
use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::{
    CustomDataImpl, CustomNameImpl, DataComponentImpl, ItemNameImpl,
};
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_nbt::tag::NbtTag;
use sculith_util::text::TextComponent;
use sculith_util::version::JavaMinecraftVersion;
use std::borrow::Cow;
use std::io::Cursor;

#[derive(Clone)]
pub struct ItemStackSerializer<'a>(pub Cow<'a, ItemStack>);

// Count and write from the same view, including removals. The stable Wasm
// template format is independent of the client currently holding the item.
fn visible_patch(
    stack: &ItemStack,
    context: ComponentContext,
) -> impl Iterator<Item = (DataComponent, Option<&dyn DataComponentImpl>)> + Clone {
    stack
        .patch
        .iter()
        .filter(move |(id, _)| context.supports(*id))
        .map(|(id, value)| (*id, value.as_deref()))
}

fn write_patch(
    stack: &ItemStack,
    context: ComponentContext,
    length_prefixed: bool,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if stack.patch.len() > 256 {
        return Err(WritingError::Message("Too many item components".into()));
    }
    let entries = visible_patch(stack, context);
    let (added, removed) = entries
        .clone()
        .fold((0, 0), |(added, removed), (_, value)| {
            if value.is_some() {
                (added + 1, removed)
            } else {
                (added, removed + 1)
            }
        });
    write.put_var_int(&VarInt(added))?;
    write.put_var_int(&VarInt(removed))?;
    for (id, value) in entries.clone() {
        if let Some(data) = value {
            if data.get_self_enum() != id {
                return Err(WritingError::Message("Item component type mismatch".into()));
            }
            write.put_var_int(&VarInt(i32::from(id.java_id(context.registry()))))?;
            if length_prefixed {
                let mut buf = Vec::new();
                write_component(id, data, &mut buf, context)?;
                let len = i32::try_from(buf.len())
                    .map_err(|_| WritingError::Message("Item component too large".into()))?;
                write.put_var_int(&VarInt(len))?;
                write.write_slice(&buf)?;
            } else {
                write_component(id, data, write, context)?;
            }
        }
    }
    for (id, value) in entries {
        if value.is_none() {
            write.put_var_int(&VarInt(i32::from(id.java_id(context.registry()))))?;
        }
    }
    Ok(())
}

fn serialize_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write_patch(stack, ComponentContext::java(version), false, write)
        }
    } else if version >= JavaMinecraftVersion::V_1_13_2 {
        if stack.is_empty() {
            write.write_bool(false)
        } else {
            write.write_bool(true)?;
            write.put_var_int(&VarInt::from(item_id))?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else if version >= JavaMinecraftVersion::V_1_13 {
        // 1.13 and 1.13.1: short id (-1 if empty), byte count, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    } else {
        // <= 1.12.2: short id (-1 if empty), byte count, short damage, TAG_End
        if stack.is_empty() {
            write.write_i16_be(-1)
        } else {
            write.write_i16_be(item_id as i16)?;
            write.write_i8(stack.item_count as i8)?;
            write.write_i16_be(0)?; // damage / metadata
            write.write_u8(0)?; // TAG_End (no NBT)
            Ok(())
        }
    }
}

fn serialize_length_prefixed_item_stack_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    if version >= JavaMinecraftVersion::V_1_20_5 {
        if stack.is_empty() {
            write.put_var_int(&VarInt(0))
        } else {
            write.put_var_int(&VarInt::from(stack.item_count))?;
            write.put_var_int(&VarInt::from(item_id))?;
            write_patch(stack, ComponentContext::java(version), true, write)
        }
    } else {
        serialize_item_stack_with_id(stack, item_id, version, write)
    }
}

fn serialize_item_cost_with_id(
    stack: &ItemStack,
    item_id: u16,
    version: JavaMinecraftVersion,
    write: &mut impl NetworkWriteExt,
) -> Result<(), WritingError> {
    let patch = visible_patch(stack, ComponentContext::java(version));
    let component_count = patch.clone().filter(|(_, data)| data.is_some()).count();
    let component_count = i32::try_from(component_count)
        .map_err(|_| WritingError::Message("Too many item cost components".into()))?;

    write.put_var_int(&VarInt::from(item_id))?;
    write.put_var_int(&VarInt::from(stack.item_count))?;
    write.put_var_int(&VarInt(component_count))?;
    for (id, data) in patch {
        if let Some(data) = data {
            write.put_var_int(&VarInt(i32::from(id.java_id(version))))?;
            serialize_for_version(id, data, write, version)?;
        }
    }
    Ok(())
}

fn read_component_id(
    read: &mut impl NetworkReadExt,
    context: ComponentContext,
) -> Result<DataComponent, ReadingError> {
    let id_val = read.get_var_int()?.0;
    let id_u8 = id_val
        .try_into()
        .map_err(|_| ReadingError::Message(format!("Invalid component ID: {id_val}")))?;
    context
        .decode_id(id_u8)
        .ok_or_else(|| ReadingError::Message(format!("Unknown component ID: {id_val}")))
}

fn decode_custom_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomName NBT: {err}")))?;
    let name = TextComponent::from_nbt(&tag);
    Ok(CustomNameImpl { name }.to_dyn())
}

fn decode_item_name(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode ItemName NBT: {err}")))?;
    let name = match tag {
        NbtTag::String(name) => name.to_string(),
        NbtTag::Compound(compound) => compound
            .get_string("translate")
            .or_else(|| compound.get_string("text"))
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    Ok(ItemNameImpl {
        name: Cow::Owned(name),
    }
    .to_dyn())
}

fn decode_custom_data(component_data: &[u8]) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    let mut cursor = Cursor::new(component_data);
    let mut nbt_reader = sculith_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let tag = NbtTag::deserialize(&mut nbt_reader)
        .map_err(|err| ReadingError::Message(format!("Failed to decode CustomData NBT: {err}")))?;
    let data = match tag {
        NbtTag::Compound(compound) => compound,
        _ => sculith_nbt::compound::NbtCompound::new(),
    };
    Ok(CustomDataImpl::new(data).to_dyn())
}

fn decode_component(
    id: DataComponent,
    component_data: &[u8],
    version: JavaMinecraftVersion,
) -> Result<Box<dyn DataComponentImpl>, ReadingError> {
    match id {
        DataComponent::CustomName => decode_custom_name(component_data),
        DataComponent::ItemName => decode_item_name(component_data),
        DataComponent::CustomData => decode_custom_data(component_data),
        _ => {
            let mut cursor = Cursor::new(component_data);
            deserialize_for_version(id, &mut cursor, version)
        }
    }
}

type ParsedComponent = (DataComponent, Box<dyn DataComponentImpl>);

fn read_length_prefixed_component(
    read: &mut impl NetworkReadExt,
    version: JavaMinecraftVersion,
    song_count: u32,
) -> Result<Option<ParsedComponent>, ReadingError> {
    let id = read_component_id(read, ComponentContext::java(version))?;
    let byte_len = read.get_var_int()?.0;
    let byte_len: usize = byte_len
        .try_into()
        .map_err(|_| ReadingError::Message("Negative component data length".into()))?;
    if byte_len > crate::MAX_PACKET_DATA_SIZE {
        return Err(ReadingError::TooLarge("Component data too large".into()));
    }

    let decode = |mut data: &[u8]| {
        if id != DataComponent::JukeboxPlayable {
            return decode_component(id, data, version).map(Some);
        }
        let song = read_jukebox_holder(&mut data, version, song_count)?;
        if !data.is_empty() {
            return Err(ReadingError::Message("Trailing jukebox song data".into()));
        }
        Ok(song.map(DataComponentImpl::to_dyn))
    };
    let component_impl = if byte_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let slice = &mut stack_buf[..byte_len];
        read.read_bytes_to_buf(slice)?;
        decode(slice)?
    } else {
        let mut component_data = vec![0u8; byte_len];
        read.read_bytes_to_buf(&mut component_data)?;
        decode(&component_data)?
    };

    Ok(component_impl.map(|value| (id, value)))
}

impl ItemStackSerializer<'_> {
    pub fn read(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_stack(read, JavaMinecraftVersion::V_26_3)
    }

    fn read_stack(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
        }

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity((num_to_add + num_to_remove) as usize);

        for _ in 0..num_to_add {
            let id = read_component_id(read, ComponentContext::java(version))?;

            let component_impl = if id == DataComponent::CustomData {
                CustomDataImpl::deserialize(read)?.to_dyn()
            } else {
                deserialize_for_version(id, read, version)?
            };
            patch.push((id, Some(component_impl)));
        }

        for _ in 0..num_to_remove {
            let id = read_component_id(read, ComponentContext::java(version))?;
            patch.push((id, None));
        }

        let item_id_u16: u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        Ok(ItemStackSerializer(Cow::Owned(
            ItemStack::new_with_component(
                item_count.0 as u8,
                Item::from_java_id(item_id_u16, version).unwrap_or(&Item::AIR),
                patch,
            ),
        )))
    }

    pub fn read_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_20_5 {
            let serializer = Self::read_stack(read, *version)?;
            if *version < JavaMinecraftVersion::V_26_3 {
                Ok(ItemStackSerializer(Cow::Owned(
                    serializer.to_stack_for_version(version),
                )))
            } else {
                Ok(serializer)
            }
        } else if *version >= JavaMinecraftVersion::V_1_13_2 {
            let present = read.get_bool()?;
            if !present {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let raw_item_id = read.get_var_int()?.0 as u16;
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(raw_item_id).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else if *version >= JavaMinecraftVersion::V_1_13 {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(raw_item_id as u16).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        } else {
            let raw_item_id = read.get_i16_be()?;
            if raw_item_id == -1 || raw_item_id < 0 {
                return Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)));
            }
            let count = read.get_i8()? as u8;
            let _damage = read.get_i16_be()?;
            let nbt_type = read.get_u8()?;
            if nbt_type != 0 {
                // TAG_End is 0 when no NBT is present
            }
            let item = Item::from_id(raw_item_id as u16).unwrap_or(&Item::AIR);
            Ok(ItemStackSerializer(Cow::Owned(ItemStack::new(count, item))))
        }
    }

    pub fn read_untrusted_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            Self::read_prefixed(read, *version)
        } else {
            Self::read_with_version(read, version)
        }
    }

    pub fn read_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else {
            Self::read_template0(read, version)
        }
    }

    pub fn read_optional_template_with_version(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            Self::read_with_version(read, version)
        } else if read.get_bool()? {
            Self::read_template0(read, version)
        } else {
            Ok(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)))
        }
    }

    pub fn read_template0(
        read: &mut impl NetworkReadExt,
        version: &JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_template_in(read, ComponentContext::java(*version))
    }

    pub(super) fn read_template_in(
        read: &mut impl NetworkReadExt,
        context: ComponentContext,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let raw_item_id = read.get_var_int()?;
        let item_count = read.get_var_int()?;

        let item_id_u16: u16 = raw_item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;
        let item = context
            .version
            .map_or_else(
                || Item::from_id(item_id_u16),
                |client| Item::from_java_id(item_id_u16, client),
            )
            .ok_or_else(|| ReadingError::Message("Unknown template item ID".into()))?;

        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity(total_components as usize);

        for _ in 0..num_to_add {
            let id = read_component_id(read, context)?;

            let component_impl = read_component(id, read, context)?;
            patch.push((id, Some(component_impl)));
        }

        for _ in 0..num_to_remove {
            let id = read_component_id(read, context)?;
            patch.push((id, None));
        }

        let item_count_u8: u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let stack = ItemStack::new_with_component(item_count_u8, item, patch);
        if stack.is_empty() {
            return Err(ReadingError::Message(
                "Can't read empty item stack template".into(),
            ));
        }

        Ok(ItemStackSerializer(Cow::Owned(stack)))
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_3)
    }

    pub fn read_length_prefixed_optional(
        read: &mut impl NetworkReadExt,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_prefixed(read, JavaMinecraftVersion::V_26_3)
    }

    fn read_prefixed(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
    ) -> Result<ItemStackSerializer<'static>, ReadingError> {
        Self::read_prefixed_with_songs(read, version, 0)?
            .ok_or_else(|| ReadingError::Message("Unsupported inline jukebox song".into()))
    }

    pub(crate) fn read_prefixed_with_songs(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
        song_count: u32,
    ) -> Result<Option<ItemStackSerializer<'static>>, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let item_count = read.get_var_int()?;
        if item_count.0 == 0 {
            return Ok(Some(ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY))));
        }
        let item_count_u8 = item_count
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item count!".into()))?;

        let item_id = read.get_var_int()?;
        let num_to_add = read.get_var_int()?.0;
        let num_to_remove = read.get_var_int()?.0;

        if num_to_add < 0 || num_to_remove < 0 {
            return Err(ReadingError::Message("Negative component count".into()));
        }

        let total_components = num_to_add
            .checked_add(num_to_remove)
            .ok_or_else(|| ReadingError::Message("Component count overflow".into()))?;

        if total_components > MAX_COMPONENTS {
            return Err(ReadingError::Message(
                "Too many components in ItemStack patch".into(),
            ));
        }

        let mut patch = Vec::with_capacity(total_components as usize);

        // Validate the whole patch even when an unsupported song prevents
        // applying this stack. A truncated later component is still an error.
        let mut unsupported_song = false;
        for _ in 0..num_to_add {
            if let Some((id, component_impl)) =
                read_length_prefixed_component(read, version, song_count)?
            {
                patch.push((id, Some(component_impl)));
            } else {
                unsupported_song = true;
            }
        }

        for _ in 0..num_to_remove {
            patch.push((
                read_component_id(read, ComponentContext::java(version))?,
                None,
            ));
        }

        let item_id_u16 = item_id
            .0
            .try_into()
            .map_err(|_| ReadingError::Message("Invalid item id!".into()))?;

        if unsupported_song {
            return Ok(None);
        }
        Ok(Some(ItemStackSerializer(Cow::Owned(
            ItemStack::new_with_component(
                item_count_u8,
                Item::from_java_id(item_id_u16, version).unwrap_or(&Item::AIR),
                patch,
            ),
        ))))
    }

    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_item_stack_with_id(
            self.0.as_ref(),
            self.0.item.java_id(*version),
            *version,
            write,
        )
    }

    pub fn write_length_prefixed_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_length_prefixed_item_stack_with_id(
            self.0.as_ref(),
            self.0.item.java_id(*version),
            *version,
            write,
        )
    }

    pub fn write_item_cost_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        serialize_item_cost_with_id(
            self.0.as_ref(),
            self.0.item.java_id(*version),
            *version,
            write,
        )
    }

    pub fn write_untrusted_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            self.write_length_prefixed_with_version(write, version)
        } else {
            self.write_with_version(write, version)
        }
    }

    pub fn write_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else {
            self.write_template0(write, version)
        }
    }

    pub fn write_optional_template_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version < JavaMinecraftVersion::V_26_1 {
            self.write_with_version(write, version)
        } else if !self.0.is_empty() {
            write.write_bool(true)?;
            self.write_template0(write, version)
        } else {
            write.write_bool(false)
        }
    }

    pub fn write_template0(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.write_template_in(write, ComponentContext::java(*version))
    }

    pub(super) fn write_template_in(
        &self,
        write: &mut impl NetworkWriteExt,
        context: ComponentContext,
    ) -> Result<(), WritingError> {
        if self.0.is_empty() {
            return Err(WritingError::Message(
                "Can't write empty item stack template".into(),
            ));
        }
        let item_id = context
            .version
            .map_or(self.0.item.id, |client| self.0.item.java_id(client));
        write.put_var_int(&VarInt::from(item_id))?;
        write.put_var_int(&VarInt::from(self.0.item_count))?;
        write_patch(&self.0, context, false, write)
    }

    #[must_use]
    pub fn to_stack(self) -> ItemStack {
        self.0.into_owned()
    }

    #[must_use]
    pub fn to_stack_for_version(self, _version: &JavaMinecraftVersion) -> ItemStack {
        self.0.into_owned()
    }
}

impl From<ItemStack> for ItemStackSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackSerializer::from,
        )
    }
}

#[derive(Debug, Clone)]
pub struct ItemComponentHash {
    pub added: Vec<(VarInt, i32)>,
    pub removed: Vec<VarInt>,
}

impl ItemComponentHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        const MAX_COMPONENTS: i32 = 256;

        let added_length = read.get_var_int()?;
        if added_length.0 < 0 || added_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("added_length out of bounds".into()));
        }
        let mut added = Vec::with_capacity(added_length.0 as usize);
        for _ in 0..added_length.0 {
            let component_id = read.get_var_int()?;
            let component_value = read.get_i32()?;
            added.push((component_id, component_value));
        }

        let removed_length = read.get_var_int()?;
        if removed_length.0 < 0 || removed_length.0 > MAX_COMPONENTS {
            return Err(ReadingError::Message("removed_length out of bounds".into()));
        }
        let mut removed = Vec::with_capacity(removed_length.0 as usize);
        for _ in 0..removed_length.0 {
            let component_id = read.get_var_int()?;
            removed.push(component_id);
        }

        Ok(Self { added, removed })
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        write.put_var_int(&VarInt::from(self.added.len() as i32))?;
        for (id, val) in &self.added {
            write.put_var_int(id)?;
            write.put_i32(*val)?;
        }
        write.put_var_int(&VarInt::from(self.removed.len() as i32))?;
        for id in &self.removed {
            write.put_var_int(id)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ItemStackHash {
    pub version: JavaMinecraftVersion,
    item_id: VarInt,
    count: VarInt,
    components: ItemComponentHash,
}

#[derive(Debug, Clone)]
pub struct OptionalItemStackHash(pub Option<ItemStackHash>);

impl OptionalItemStackHash {
    pub fn read(read: &mut impl NetworkReadExt) -> Result<Self, ReadingError> {
        Self::read_with_version(read, JavaMinecraftVersion::V_26_3)
    }

    pub fn read_with_version(
        read: &mut impl NetworkReadExt,
        version: JavaMinecraftVersion,
    ) -> Result<Self, ReadingError> {
        let is_some = read.get_bool()?;
        if is_some {
            let item_id = read.get_var_int()?;
            let count = read.get_var_int()?;
            let components = ItemComponentHash::read(read)?;

            Ok(Self(Some(ItemStackHash {
                version,
                item_id,
                count,
                components,
            })))
        } else {
            Ok(Self(None))
        }
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        if let Some(hash) = &self.0 {
            write.put_bool(true)?;
            write.put_var_int(&hash.item_id)?;
            write.put_var_int(&hash.count)?;
            hash.components.write(write)?;
        } else {
            write.put_bool(false)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn hash_equals(&self, other: &ItemStack) -> bool {
        if let Some(hash) = &self.0 {
            if hash.item_id != other.item.java_id(hash.version).into()
                || hash.count != other.item_count.into()
            {
                return false;
            }
            let patch = visible_patch(other, ComponentContext::java(hash.version));
            let (added, removed) = patch.clone().fold((0, 0), |(added, removed), (_, value)| {
                if value.is_some() {
                    (added + 1, removed)
                } else {
                    (added, removed + 1)
                }
            });
            if added != hash.components.added.len() || removed != hash.components.removed.len() {
                return false;
            }
            for (id, data) in patch {
                let wire = VarInt::from(id.java_id(hash.version));
                if let Some(data) = data {
                    let checksum = data.get_hash();
                    if !hash
                        .components
                        .added
                        .iter()
                        .any(|(id, value)| *id == wire && *value == checksum)
                    {
                        return false;
                    }
                } else if !hash.components.removed.contains(&wire) {
                    return false;
                }
            }
            true
        } else {
            other.is_empty()
        }
    }
}

pub struct ItemStackTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_3)
    }
}

impl From<ItemStack> for ItemStackTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackTemplateSerializer(Cow::Owned(item))
    }
}

pub struct ItemStackOptionalTemplateSerializer<'a>(pub Cow<'a, ItemStack>);

impl ItemStackOptionalTemplateSerializer<'_> {
    pub fn write_with_version(
        &self,
        write: &mut impl NetworkWriteExt,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let serializer = ItemStackSerializer(Cow::Borrowed(self.0.as_ref()));
        serializer.write_optional_template_with_version(write, version)
    }

    pub fn write(&self, write: &mut impl NetworkWriteExt) -> Result<(), WritingError> {
        self.write_with_version(write, &JavaMinecraftVersion::V_26_3)
    }
}

impl From<ItemStack> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: ItemStack) -> Self {
        ItemStackOptionalTemplateSerializer(Cow::Owned(item))
    }
}

impl From<Option<ItemStack>> for ItemStackOptionalTemplateSerializer<'_> {
    fn from(item: Option<ItemStack>) -> Self {
        item.map_or_else(
            || ItemStackOptionalTemplateSerializer(Cow::Borrowed(ItemStack::EMPTY)),
            ItemStackOptionalTemplateSerializer::from,
        )
    }
}

#[cfg(test)]
mod freezing_tests {
    use super::*;
    use crate::bedrock::network_item::{NetworkItemDescriptor, potion_contents_from_bedrock};
    use sculith_data::data_component_impl::PotionContentsImpl;
    use sculith_data::item::{BedrockItem, Item};
    use sculith_data::potion::Potion;

    #[test]
    fn bottles_and_arrows_project_freezing_per_client_without_mutating_the_stack()
    -> Result<(), Box<dyn std::error::Error>> {
        use JavaMinecraftVersion::{V_26_3, V_26_4};
        for (potion, legacy, aux) in [
            (&Potion::FREEZING, &Potion::SLOWNESS, 47),
            (&Potion::LONG_FREEZING, &Potion::LONG_SLOWNESS, 48),
        ] {
            for (item, bedrock, offset) in [
                (&Item::POTION, &BedrockItem::POTION, 0),
                (&Item::SPLASH_POTION, &BedrockItem::SPLASH_POTION, 0),
                (&Item::LINGERING_POTION, &BedrockItem::LINGERING_POTION, 0),
                (&Item::TIPPED_ARROW, &BedrockItem::ARROW, 1),
            ] {
                let contents = potion_contents_from_bedrock(bedrock.id, aux + offset)
                    .ok_or_else(|| std::io::Error::other("missing freezing variant"))?;
                let mut stack = ItemStack::new(1, item);
                stack.set_data_component(contents);
                let old = NetworkItemDescriptor::for_protocol(&stack, true);
                assert_eq!(
                    potion_contents_from_bedrock(bedrock.id, old.aux_value.0)
                        .and_then(|c| c.potion_id),
                    Some(i32::from(legacy.id))
                );
                for (version, expected) in [(V_26_3, legacy), (V_26_4, potion)] {
                    let mut bytes = Vec::new();
                    ItemStackSerializer(Cow::Borrowed(&stack))
                        .write_with_version(&mut bytes, &version)?;
                    let mut cursor = std::io::Cursor::new(bytes.as_slice());
                    let decoded = ItemStackSerializer::read_with_version(&mut cursor, &version)?;
                    assert_eq!(cursor.position() as usize, bytes.len());
                    assert_eq!(decoded.0.item, item);
                    assert_eq!(
                        decoded
                            .0
                            .get_data_component::<PotionContentsImpl>()
                            .and_then(|c| c.potion_id),
                        Some(i32::from(expected.id))
                    );
                }
                assert_eq!(
                    NetworkItemDescriptor::for_protocol(&stack, false)
                        .aux_value
                        .0,
                    aux + offset
                );
                assert_eq!(
                    stack
                        .get_data_component::<PotionContentsImpl>()
                        .and_then(|c| c.potion_id),
                    Some(i32::from(potion.id))
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod dispenser_component_tests {
    use super::*;
    use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
    use sculith_data::data_component_impl::{DispenseAction, DispenseBehaviorImpl, DispensePreset};

    #[test]
    fn dispenser_ids_round_trip_in_their_own_registries() -> Result<(), &'static str> {
        for version in [V_26_3, V_26_4, V_26_4_1] {
            let count = if version == V_26_3 { 122 } else { 123 };
            for wire in 0..count {
                let kind = DataComponent::from_java_id(wire, version).ok_or("missing component")?;
                assert_eq!(kind.java_id(version), wire);
            }
            assert!(DataComponent::from_java_id(count, version).is_none());
        }
        assert_eq!(
            DataComponent::from_java_id(45, V_26_4_1),
            Some(DataComponent::DispenseBehavior)
        );
        assert_eq!(DataComponent::DispenseBehavior.to_id(), 122);
        Ok(())
    }

    #[test]
    fn dispenser_clicks_validate_only_the_patch_shown_to_that_client() -> Result<(), ReadingError> {
        let mut stone = ItemStack::new(1, &Item::STONE);
        let mut wire = vec![1, 1, 1, 1, 45];
        wire.extend_from_slice(&(-282_485_766i32).to_be_bytes());
        wire.push(0);
        let named = OptionalItemStackHash::read_with_version(&mut wire.as_slice(), V_26_4_1)?;
        let disabled =
            OptionalItemStackHash::read_with_version(&mut &[1, 1, 1, 0, 1, 45][..], V_26_4_1)?;
        let old = OptionalItemStackHash::read_with_version(&mut &[1, 1, 1, 0, 0][..], V_26_3)?;
        assert!(!named.hash_equals(&stone));
        assert!(!disabled.hash_equals(&stone));
        assert!(old.hash_equals(&stone));
        stone.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Tnt));
        assert!(named.hash_equals(&stone));
        assert!(!disabled.hash_equals(&stone));
        assert!(old.hash_equals(&stone));
        stone.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Dropper));
        assert!(!named.hash_equals(&stone));
        stone.remove_data_component(DataComponent::DispenseBehavior);
        assert!(disabled.hash_equals(&stone));
        assert!(!named.hash_equals(&stone));
        assert!(old.hash_equals(&stone));
        Ok(())
    }

    #[test]
    fn dispenser_additions_and_removals_follow_each_viewer()
    -> Result<(), Box<dyn std::error::Error>> {
        // Observed with Paper 26.4.1-94, one stone with an explicit tnt preset.
        let current = b"\x01\x01\x01\x00\x2d\x08\x00\x0dminecraft:tnt";
        let old = b"\x01\x01\x00\x00";
        for version in [V_26_3, V_26_4, V_26_4_1] {
            let mut stack = ItemStack::new(1, &Item::STONE);
            stack.set_data_component(DispenseBehaviorImpl::Named(DispensePreset::Tnt));
            let item = ItemStackSerializer::from(stack.clone());
            let mut wire = Vec::new();
            item.write_with_version(&mut wire, &version)?;
            let modern = version.uses_26_4_layout();
            assert_eq!(&wire[..], if modern { &current[..] } else { &old[..] });
            let mut input = wire.as_slice();
            let decoded = ItemStackSerializer::read_with_version(&mut input, &version)?.to_stack();
            assert!(input.is_empty());
            assert_eq!(decoded.patch.len(), usize::from(modern));
            let mut prefixed = Vec::new();
            item.write_length_prefixed_with_version(&mut prefixed, &version)?;
            let mut input = prefixed.as_slice();
            let decoded =
                ItemStackSerializer::read_untrusted_with_version(&mut input, &version)?.to_stack();
            assert!(input.is_empty());
            assert_eq!(decoded.patch.len(), usize::from(modern));
            let mut cost = Vec::new();
            item.write_item_cost_with_version(&mut cost, &version)?;
            assert_eq!(cost[2], u8::from(modern));
            stack.remove_data_component(DataComponent::DispenseBehavior);
            wire.clear();
            ItemStackSerializer::from(stack).write_with_version(&mut wire, &version)?;
            assert_eq!(
                &wire[..],
                if modern {
                    &[1, 1, 0, 1, 45][..]
                } else {
                    &old[..]
                }
            );
        }
        Ok(())
    }

    #[test]
    fn dispenser_inline_steps_preserve_wasm_templates_and_validate_lengths()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut stack = ItemStack::new(1, &Item::ARROW);
        let behavior = DispenseBehaviorImpl::Inline(vec![DispenseAction::DropItem]);
        stack.set_data_component(behavior.clone());
        let item = ItemStackSerializer::from(stack);
        for context in [
            ComponentContext::default(),
            ComponentContext::java(V_26_4_1),
        ] {
            let mut data = Vec::new();
            item.write_template_in(&mut data, context)?;
            let mut input = data.as_slice();
            let decoded = ItemStackSerializer::read_template_in(&mut input, context)?.to_stack();
            assert!(input.is_empty());
            assert_eq!(
                decoded.get_data_component::<DispenseBehaviorImpl>(),
                Some(&behavior)
            );
        }
        for mut bytes in [
            &[8, 255, 255][..],
            &[9, 10, 255, 255, 255, 255],
            &[9, 10, 0, 0, 0, 65],
            &[9, 0, 0, 0, 0, 1],
            &[9, 10, 0, 0, 0, 1, 10],
            b"\x08\x00\x09other:tnt",
        ] {
            assert!(
                deserialize_for_version(DataComponent::DispenseBehavior, &mut bytes, V_26_4_1)
                    .is_err()
            );
        }
        Ok(())
    }
}

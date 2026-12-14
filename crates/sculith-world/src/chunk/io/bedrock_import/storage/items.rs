use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use sculith_data::{
    Block, Enchantment,
    data_component::DataComponent,
    data_component_impl::{
        CustomNameImpl, DataComponentImpl, DyedColorImpl, EnchantmentsImpl, LoreImpl,
        MAX_ENCHANTMENT_LEVEL, PotionContentsImpl, StoredEnchantmentsImpl, TrimImpl,
    },
    item::{BedrockItem, Item, JavaToBedrockItemMapping},
    item_stack::{ItemStack, bedrock},
    potion::Potion,
    tag::{self, Taggable},
    trim_material::TrimMaterial,
    trim_pattern::TrimPattern,
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::text::TextComponent;

use super::super::{Error, invalid, terrain::TerrainRegistry};

const VERSION_FILE: &str = ".sculith-bedrock-storage-version";
const CURRENT_VERSION: &[u8] = b"15\n";
const RGB_MASK: i32 = 0x00ff_ffff;
const OPAQUE_ALPHA: i32 = -0x0100_0000;

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum StorageVersion {
    Plain,
    PotionAndEnchantment,
    DrinkableDecay,
    TippedArrows,
    ThrownDecay,
    NamedContainers,
    ItemText,
    ItemDurability,
    ArmorAppearance,
    PairedChests,
    CrossChunkChests,
    PairsWithoutLead,
    CookingInventories,
    SpawnerState,
    FreezingPotions,
}

pub(in crate::chunk::io::bedrock_import) struct StorageItemRegistry {
    by_name: HashMap<&'static str, i16>,
    version: StorageVersion,
}

impl StorageItemRegistry {
    pub(super) fn supports_paired_chests(&self) -> bool {
        self.version >= StorageVersion::PairedChests
    }

    pub(super) fn supports_cross_chunk_chests(&self) -> bool {
        self.version >= StorageVersion::CrossChunkChests
    }

    pub(super) fn supports_pairs_without_lead(&self) -> bool {
        self.version >= StorageVersion::PairsWithoutLead
    }

    pub(super) fn supports_cooking_inventories(&self) -> bool {
        self.version >= StorageVersion::CookingInventories
    }

    pub(in crate::chunk::io::bedrock_import) fn supports_spawner_state(&self) -> bool {
        self.version >= StorageVersion::SpawnerState
    }

    pub(in crate::chunk::io::bedrock_import) fn supports_named_containers(&self) -> bool {
        self.version >= StorageVersion::NamedContainers
    }

    fn supports_components(&self) -> bool {
        self.version >= StorageVersion::PotionAndEnchantment
    }

    fn potion_aux(&self, id: i16, contents: &PotionContentsImpl) -> Option<u32> {
        let decay_version =
            if id == BedrockItem::SPLASH_POTION.id || id == BedrockItem::LINGERING_POTION.id {
                StorageVersion::ThrownDecay
            } else {
                StorageVersion::DrinkableDecay
            };
        if (id == BedrockItem::ARROW.id && self.version < StorageVersion::TippedArrows)
            || (contents.potion_id.is_none() && self.version < decay_version)
        {
            return None;
        }
        // A template converted by an older reader may have skipped the entire
        // container. Reusing today's item table must not make that old copy writable.
        if self.version < StorageVersion::FreezingPotions
            && contents.potion_id.is_some_and(|potion| {
                potion == i32::from(Potion::FREEZING.id)
                    || potion == i32::from(Potion::LONG_FREEZING.id)
            })
        {
            return None;
        }
        bedrock::potion_aux_for_contents(id, contents)
    }
}

pub(in crate::chunk::io::bedrock_import) fn item_registry() -> StorageItemRegistry {
    StorageItemRegistry {
        by_name: BedrockItem::ALL_BEDROCK_ITEMS
            .iter()
            .map(|item| (item.registry_key, item.id))
            .collect(),
        version: StorageVersion::FreezingPotions,
    }
}

pub(in crate::chunk::io::bedrock_import) fn write_item_version(world: &Path) -> io::Result<()> {
    fs::write(world.join(VERSION_FILE), CURRENT_VERSION)
}

pub(in crate::chunk::io::bedrock_import) fn read_import_registry(
    world: &Path,
) -> Result<StorageItemRegistry, Error> {
    let mut registry = item_registry();
    registry.version = match File::open(world.join(VERSION_FILE)) {
        Ok(file) => {
            let mut version = Vec::new();
            file.take(16).read_to_end(&mut version)?;
            match version.as_slice() {
                CURRENT_VERSION => StorageVersion::FreezingPotions,
                b"14\n" => StorageVersion::SpawnerState,
                b"13\n" => StorageVersion::CookingInventories,
                b"12\n" => StorageVersion::PairsWithoutLead,
                b"11\n" => StorageVersion::CrossChunkChests,
                b"10\n" => StorageVersion::PairedChests,
                b"9\n" => StorageVersion::ArmorAppearance,
                b"8\n" => StorageVersion::ItemDurability,
                b"7\n" => StorageVersion::ItemText,
                b"6\n" => StorageVersion::NamedContainers,
                b"5\n" => StorageVersion::ThrownDecay,
                b"4\n" => StorageVersion::TippedArrows,
                b"3\n" => StorageVersion::DrinkableDecay,
                b"2\n" => StorageVersion::PotionAndEnchantment,
                _ => return Err(invalid("unknown Bedrock storage import version")),
            }
        }
        // A legacy import may have replaced a previously skipped chest with an empty one.
        Err(error) if error.kind() == io::ErrorKind::NotFound => StorageVersion::Plain,
        Err(error) => return Err(error.into()),
    };
    Ok(registry)
}

pub(in crate::chunk::io::bedrock_import) fn convert_stack(
    source: &NbtCompound,
    terrain: &TerrainRegistry,
    items: &StorageItemRegistry,
) -> Result<ItemStack, String> {
    if let Some(field) = source
        .child_tags
        .iter()
        .filter(|(field, tag)| match field.as_ref() {
            "Slot" | "Name" | "Count" | "WasPickedUp" | "Block" => false,
            "Damage" => !matches!(tag, NbtTag::Short(value) if *value >= 0 && (*value == 0 || items.supports_components())),
            "tag" => !matches!(tag, NbtTag::Compound(data) if data.is_empty() || items.supports_components()),
            _ => true,
        })
        .map(|(field, _)| field)
        .min()
    {
        return Err(format!("unsupported item field {field:?}"));
    }
    let name = source.get_string("Name").ok_or("missing item name")?;
    let id = *items
        .by_name
        .get(name)
        .ok_or_else(|| format!("item {name:?} has no plain mapping"))?;
    let damage = u32::try_from(source.get_short("Damage").unwrap_or(0))
        .map_err(|_| "invalid item Damage value")?;
    let item =
        if items.version >= StorageVersion::TippedArrows && bedrock::is_tipped_arrow(id, damage) {
            &Item::TIPPED_ARROW
        } else {
            JavaToBedrockItemMapping::from_bedrock(id, 0)
                .map(|mapping| mapping.java_item)
                .filter(|item| *item != &Item::AIR)
                .ok_or_else(|| format!("item {name:?} has no plain mapping"))?
        };
    if let Some(block) = source.get("Block") {
        let block = block.extract_compound().ok_or("invalid block item data")?;
        let state = terrain
            .block(block)
            .map_err(|error| format!("unsupported block item state: {error}"))?;
        let block = Block::from_state_id(state);
        if block.name != item.registry_key || state != block.default_state.id {
            return Err("only default states for block items are supported".into());
        }
    }
    let count = source
        .get_byte("Count")
        .and_then(|count| u8::try_from(count).ok())
        .filter(|&count| count > 0)
        .ok_or("invalid item count")?;
    let mut stack = ItemStack::new(count, item);
    if count > stack.get_max_stack_size() {
        return Err(format!("item count {count} exceeds the stack limit"));
    }
    let potion = item
        .components
        .iter()
        .any(|(component, _)| *component == DataComponent::PotionContents);
    if potion {
        if !items.supports_components() {
            return Err(format!("item {name:?} requires potion data conversion"));
        }
        let contents = bedrock::potion_contents_from_bedrock(id, damage)
            .filter(|contents| items.potion_aux(id, contents) == Some(damage))
            .ok_or_else(|| format!("potion variant {damage} has no reversible mapping"))?;
        stack.set_data_component(contents);
    } else if damage != 0 {
        return Err("unsupported item Damage value".into());
    }
    if let Some(tag) = source.get_compound("tag") {
        read_bedrock_item_tag(&mut stack, tag, items.version)?;
    }
    Ok(stack)
}

fn read_bedrock_item_tag(
    stack: &mut ItemStack,
    tag: &NbtCompound,
    version: StorageVersion,
) -> Result<(), String> {
    for (key, value) in &tag.child_tags {
        match (key.as_ref(), value) {
            ("ench", NbtTag::List(entries)) => {
                set_enchantments(stack, read_bedrock_enchantments(entries)?)?;
            }
            ("display", NbtTag::Compound(display)) if version >= StorageVersion::ItemText => {
                for (field, value) in &display.child_tags {
                    match field.as_ref() {
                        "Name" => stack.set_custom_name(read_item_text(value)?.to_owned()),
                        "Lore" => stack.set_data_component(read_item_lore(value)?),
                        _ => return Err(format!("unsupported item display field {field:?}")),
                    }
                }
            }
            ("Damage", NbtTag::Int(damage)) if version >= StorageVersion::ItemDurability => {
                set_item_damage(stack, *damage)?;
            }
            ("customColor", NbtTag::Int(argb)) if version >= StorageVersion::ArmorAppearance => {
                if *argb & !RGB_MASK != OPAQUE_ALPHA {
                    return Err("Bedrock item dye must be opaque".into());
                }
                set_item_color(stack, *argb & RGB_MASK)?;
            }
            ("Trim", NbtTag::Compound(trim)) if version >= StorageVersion::ArmorAppearance => {
                set_item_trim(stack, trim, "Material", "Pattern")?;
            }
            _ => return Err(format!("unsupported Bedrock item tag {key:?}")),
        }
    }
    Ok(())
}

fn read_item_text(value: &NbtTag) -> Result<&str, &'static str> {
    let text = value.extract_string().ok_or("invalid item text")?;
    if u16::try_from(sculith_nbt::cesu8::to_java_cesu8(text).len()).is_err() {
        return Err("item text is too long for Java NBT");
    }
    Ok(text)
}

fn read_item_lore(value: &NbtTag) -> Result<LoreImpl, &'static str> {
    let NbtTag::List(lines) = value else {
        return Err("invalid item lore");
    };
    if lines.len() > 256 {
        return Err("item lore has too many lines");
    }
    let lines = lines
        .iter()
        .map(|line| read_item_text(line).map(|text| TextComponent::text(text.to_owned())))
        .collect::<Result<_, _>>()?;
    Ok(LoreImpl { lines })
}

fn set_item_damage(stack: &mut ItemStack, damage: i32) -> Result<(), &'static str> {
    let max_damage = stack
        .get_max_damage()
        .filter(|&max| max > 0)
        .ok_or("item has no shared durability")?;
    if !(0..=max_damage).contains(&damage) {
        return Err("item damage is outside the shared durability range");
    }
    stack.set_damage(damage);
    Ok(())
}

fn set_item_color(stack: &mut ItemStack, rgb: i32) -> Result<(), &'static str> {
    if !(0..=RGB_MASK).contains(&rgb)
        || !stack
            .item
            .has_tag(&tag::Item::MINECRAFT_CAULDRON_CAN_REMOVE_DYE)
    {
        return Err("unsupported item dye");
    }
    stack.set_data_component(DyedColorImpl { rgb });
    Ok(())
}

fn set_item_trim(
    stack: &mut ItemStack,
    data: &NbtCompound,
    material_key: &str,
    pattern_key: &str,
) -> Result<(), &'static str> {
    if data.child_tags.len() != 2 || !stack.item.has_tag(&tag::Item::MINECRAFT_TRIMMABLE_ARMOR) {
        return Err("unsupported armor trim");
    }
    let material = data
        .get_string(material_key)
        .and_then(TrimMaterial::from_name)
        .ok_or("unmapped armor trim material")?;
    let pattern = data
        .get_string(pattern_key)
        .and_then(TrimPattern::from_name)
        .ok_or("unmapped armor trim pattern")?;
    stack.set_data_component(TrimImpl::new(material, pattern));
    Ok(())
}

type EnchantmentLevel = (&'static Enchantment, i32);

fn read_bedrock_enchantments(
    entries: &[NbtTag],
) -> Result<Cow<'static, [EnchantmentLevel]>, String> {
    let mut enchantments: Vec<EnchantmentLevel> = Vec::new();
    for entry in entries {
        let data = entry
            .extract_compound()
            .filter(|data| data.child_tags.len() == 2)
            .ok_or("invalid Bedrock enchantment entry")?;
        let enchantment = data
            .get_short("id")
            .and_then(bedrock::enchantment_by_id)
            .ok_or("unmapped Bedrock enchantment")?;
        let level = data
            .get_short("lvl")
            .map(i32::from)
            .filter(|level| (1..=MAX_ENCHANTMENT_LEVEL).contains(level))
            .ok_or("invalid Bedrock enchantment level")?;
        if enchantments
            .iter()
            .any(|(other, _)| other.id == enchantment.id)
        {
            return Err("duplicate Bedrock enchantment".into());
        }
        enchantments.push((enchantment, level));
    }
    Ok(Cow::Owned(enchantments))
}

fn set_enchantments(
    stack: &mut ItemStack,
    mut enchantment: Cow<'static, [EnchantmentLevel]>,
) -> Result<(), String> {
    if enchantment.is_empty() {
        return Ok(());
    }
    // Java NBT stores a map and Bedrock stores a list. Compare their meanings.
    enchantment
        .to_mut()
        .sort_unstable_by_key(|(enchantment, _)| enchantment.id);
    if enchantment
        .windows(2)
        .any(|pair| pair[0].0.id == pair[1].0.id)
    {
        return Err("duplicate item enchantment".into());
    }
    if stack.item == &Item::ENCHANTED_BOOK {
        stack.set_data_component(StoredEnchantmentsImpl { enchantment });
    } else {
        stack.set_data_component(EnchantmentsImpl { enchantment });
    }
    Ok(())
}

pub(in crate::chunk::io::bedrock_import) fn read_sculith_stack(
    entry: &NbtCompound,
    items: &StorageItemRegistry,
) -> Result<ItemStack, String> {
    if let Some(field) = entry
        .child_tags
        .iter()
        .filter_map(|(field, value)| match field.as_ref() {
            "id" | "count" | "Slot" => None,
            "components" if matches!(value, NbtTag::Compound(tag) if items.supports_components() || tag.is_empty()) => None,
            _ => Some(field),
        })
        .min()
    {
        return Err(format!("unsupported item field {field:?}"));
    }
    let item = entry
        .get_string("id")
        .and_then(|id| id.strip_prefix("minecraft:"))
        .and_then(Item::from_registry_key)
        .filter(|item| *item != &Item::AIR)
        .ok_or("invalid Sculith item identifier")?;
    let count = entry
        .get_int("count")
        .and_then(|count| i8::try_from(count).ok())
        .filter(|&count| count > 0)
        .ok_or("invalid Sculith item count")? as u8;
    let mut stack = ItemStack::new(count, item);
    if let Some(components) = entry.get_compound("components") {
        read_sculith_components(&mut stack, components, items)?;
    }
    Ok(stack)
}

fn read_sculith_components(
    stack: &mut ItemStack,
    components: &NbtCompound,
    items: &StorageItemRegistry,
) -> Result<(), String> {
    for (component, value) in &components.child_tags {
        match component.as_ref() {
            "minecraft:potion_contents" => {
                let data = value.extract_compound().ok_or("invalid potion contents")?;
                let id = JavaToBedrockItemMapping::from_java_item_id(stack.item.id)
                    .map(|mapping| mapping.bedrock_item.id)
                    .ok_or("unmapped potion item")?;
                let potion = PotionContentsImpl::read_data(value)
                    .filter(|potion| {
                        (bedrock::uses_potion_aux(id) || stack.item == &Item::TIPPED_ARROW)
                            && items.potion_aux(id, potion).is_some()
                    })
                    .ok_or("unmapped potion contents")?;
                let reversible = if potion.potion_id.is_some() {
                    data.child_tags.len() == 1 && data.get("potion").is_some()
                } else {
                    // The permissive shared decoder can normalize away unknown fields.
                    potion.write_data() == *value
                };
                if !reversible {
                    return Err("unsupported potion contents".into());
                }
                stack.set_data_component(potion);
            }
            "minecraft:enchantments" | "minecraft:stored_enchantments" => {
                let stored = component.as_ref() == "minecraft:stored_enchantments";
                if stored != (stack.item == &Item::ENCHANTED_BOOK) {
                    return Err(format!("unsupported item component {component:?}"));
                }
                let enchantment = read_sculith_enchantments(value)?;
                set_enchantments(stack, enchantment)?;
            }
            "minecraft:custom_name" if items.version >= StorageVersion::ItemText => {
                stack.set_custom_name(read_item_text(value)?.to_owned());
            }
            "minecraft:lore" if items.version >= StorageVersion::ItemText => {
                stack.set_data_component(read_item_lore(value)?);
            }
            "minecraft:damage" if items.version >= StorageVersion::ItemDurability => {
                set_item_damage(stack, value.extract_int().ok_or("invalid item damage")?)?;
            }
            "minecraft:dyed_color" if items.version >= StorageVersion::ArmorAppearance => {
                set_item_color(stack, value.extract_int().ok_or("invalid item dye")?)?;
            }
            "minecraft:trim" if items.version >= StorageVersion::ArmorAppearance => {
                let data = value.extract_compound().ok_or("invalid armor trim")?;
                set_item_trim(stack, data, "material", "pattern")?;
            }
            _ => return Err(format!("unsupported item component {component:?}")),
        }
    }
    Ok(())
}

fn read_sculith_enchantments(value: &NbtTag) -> Result<Cow<'static, [EnchantmentLevel]>, String> {
    let data = value
        .extract_compound()
        .ok_or("invalid item enchantments")?;
    if data.get("levels").is_some() && data.child_tags.len() != 1 {
        return Err("unsupported item enchantment fields".into());
    }
    EnchantmentsImpl::read_data(value)
        .map(|data| data.enchantment)
        .ok_or_else(|| "invalid item enchantments".into())
}

pub(in crate::chunk::io::bedrock_import) fn new_bedrock_stack(
    stack: &ItemStack,
    items: &StorageItemRegistry,
) -> Result<NbtCompound, String> {
    let mapping = JavaToBedrockItemMapping::from_java_item_id(stack.item.id)
        .filter(|mapping| mapping.bedrock_data == 0)
        .ok_or_else(|| {
            format!(
                "item {:?} has no plain Bedrock mapping",
                stack.item.registry_key
            )
        })?;
    let mut entry = NbtCompound::new();
    entry.put_string("Name", mapping.bedrock_item.registry_key.to_owned());
    let damage =
        if bedrock::uses_potion_aux(mapping.bedrock_item.id) || stack.item == &Item::TIPPED_ARROW {
            stack
                .get_data_component::<PotionContentsImpl>()
                .and_then(|potion| items.potion_aux(mapping.bedrock_item.id, potion))
                .and_then(|aux| i16::try_from(aux).ok())
                .ok_or("missing mapped potion contents")?
        } else {
            0
        };
    entry.put_short("Damage", damage);
    let mut tag = NbtCompound::new();
    let enchantments = if stack.item == &Item::ENCHANTED_BOOK {
        stack
            .get_data_component::<StoredEnchantmentsImpl>()
            .map(|data| data.enchantment.as_ref())
    } else {
        stack
            .get_data_component::<EnchantmentsImpl>()
            .map(|data| data.enchantment.as_ref())
    };
    if let Some(enchantments) = enchantments.filter(|entries| !entries.is_empty()) {
        let encoded = enchantments
            .iter()
            .map(|(enchantment, level)| bedrock::enchantment_tag(enchantment, *level))
            .collect::<Option<Vec<_>>>()
            .ok_or("unmapped Bedrock enchantment")?;
        tag.put_list("ench", encoded);
    }
    let wear = stack.get_damage();
    if wear > 0 {
        if items.version < StorageVersion::ItemDurability {
            return Err("item durability requires storage version 8".into());
        }
        tag.put_int("Damage", wear);
    }
    let mut display = NbtCompound::new();
    if let Some(name) = stack.get_data_component::<CustomNameImpl>() {
        display.put("Name", name.write_data());
    }
    if let Some(lore) = stack.get_data_component::<LoreImpl>()
        && !lore.lines.is_empty()
    {
        display.put("Lore", lore.write_data());
    }
    if !display.is_empty() {
        if items.version < StorageVersion::ItemText {
            return Err("item text requires storage version 7".into());
        }
        tag.put_compound("display", display);
    }
    if let Some(color) = stack.get_data_component::<DyedColorImpl>() {
        if items.version < StorageVersion::ArmorAppearance {
            return Err("item dye requires storage version 9".into());
        }
        tag.put_int("customColor", color.rgb | OPAQUE_ALPHA);
    }
    if let Some(trim) = stack.get_data_component::<TrimImpl>() {
        if items.version < StorageVersion::ArmorAppearance {
            return Err("armor trim requires storage version 9".into());
        }
        let material = trim.material_enum().ok_or("unmapped armor trim material")?;
        let pattern = trim.pattern_enum().ok_or("unmapped armor trim pattern")?;
        let mut bedrock_trim = NbtCompound::new();
        bedrock_trim.put_string("Material", material.to_name().into());
        bedrock_trim.put_string("Pattern", pattern.to_name().into());
        tag.put_compound("Trim", bedrock_trim);
    }
    if !tag.is_empty() {
        entry.put_compound("tag", tag);
    }
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::{VERSION_FILE, read_import_registry, write_item_version};

    #[test]
    fn spawner_state_requires_spawner_import_provenance() -> Result<(), Box<dyn std::error::Error>>
    {
        let world = tempfile::tempdir()?;
        assert!(!read_import_registry(world.path())?.supports_spawner_state());

        std::fs::write(world.path().join(VERSION_FILE), b"13\n")?;
        let legacy = read_import_registry(world.path())?;
        assert!(legacy.supports_cooking_inventories());
        assert!(!legacy.supports_spawner_state());

        write_item_version(world.path())?;
        let current = read_import_registry(world.path())?;
        assert!(current.supports_cooking_inventories());
        assert!(current.supports_spawner_state());
        Ok(())
    }
}

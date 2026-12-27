use sculith_data::{
    data_component_impl::{
        ChargedProjectilesImpl, DyedColorImpl, EnchantmentGlintOverrideImpl, EnchantmentsImpl,
        InstrumentImpl, LoreImpl, MapIdImpl, PotionContentsImpl, StoredEnchantmentsImpl, TrimImpl,
    },
    instrument::Instrument,
    item::{Item, JavaToBedrockItemMapping},
    item_stack::{ItemStack, bedrock},
};
use sculith_nbt::{Nbt, NbtCompound, tag::NbtTag};
use sculith_util::{text::TextComponent, translation::Locale};

pub use bedrock::potion_contents_from_bedrock;

// Bedrock orders horn variants by sound (0 through 7). The Java registry is
// alphabetical, so its numeric IDs cannot be used as auxiliary data.
const HORNS: [Instrument; 8] = [
    Instrument::PonderGoatHorn,
    Instrument::SingGoatHorn,
    Instrument::SeekGoatHorn,
    Instrument::FeelGoatHorn,
    Instrument::AdmireGoatHorn,
    Instrument::CallGoatHorn,
    Instrument::YearnGoatHorn,
    Instrument::DreamGoatHorn,
];

/// Resolve the variant from a server-side creative catalog entry.
#[must_use]
pub fn goat_horn_from_aux(aux: u32) -> Option<InstrumentImpl> {
    let instrument = HORNS.get(usize::try_from(aux).ok()?)?;
    Some(InstrumentImpl {
        instrument: std::borrow::Cow::Borrowed(instrument.asset_id()),
    })
}

pub(super) fn item_aux(stack: &ItemStack, bedrock_id: i16, legacy: bool) -> Option<u32> {
    if stack.item.id == Item::MAP.id {
        return Some(if stack.map_tracks_players() { 2 } else { 0 });
    }
    if stack.item.id == Item::GOAT_HORN.id {
        let component = stack.get_data_component::<InstrumentImpl>()?;
        let instrument = Instrument::from_name(&component.instrument)?;
        return HORNS
            .iter()
            .position(|i| *i == instrument)
            .map(|i| i as u32);
    }
    potion_aux(stack, bedrock_id, legacy)
}

fn potion_aux(stack: &ItemStack, bedrock_id: i16, legacy: bool) -> Option<u32> {
    if !bedrock::uses_potion_aux(bedrock_id) && stack.item != &Item::TIPPED_ARROW {
        return None;
    }
    let contents = stack.get_data_component::<PotionContentsImpl>()?;
    if legacy {
        bedrock::potion_aux_for_contents(bedrock_id, &contents.legacy_view())
    } else {
        bedrock::potion_aux_for_contents(bedrock_id, contents)
    }
}

pub(super) fn item_nbt(stack: &ItemStack, legacy: bool) -> Nbt {
    let mut data = NbtCompound::new();
    super::bucket::write_bucket(stack, &mut data);
    if stack.item.registry_key.ends_with("_map")
        && let Some(map) = stack.get_data_component::<MapIdImpl>()
        && map.id >= 0
    {
        data.put_long("map_uuid", crate::bedrock::client::bedrock_map_uuid(map.id));
        data.put_int("map_name_index", map.id.saturating_add(1));
    }
    if let Some(projectile) = charged_item(stack, legacy) {
        data.put_compound("chargedItem", projectile);
    }
    let damage = stack.get_damage();
    if damage > 0 && stack.is_damageable() {
        // Bedrock uses a network NBT int for tool wear. Aux selects item variants.
        data.put_int("Damage", damage);
    }
    let enchantments = if stack.item.id == Item::ENCHANTED_BOOK.id {
        stack
            .get_data_component::<StoredEnchantmentsImpl>()
            .map(|data| data.enchantment.as_ref())
    } else {
        stack
            .get_data_component::<EnchantmentsImpl>()
            .map(|data| data.enchantment.as_ref())
    };
    let mut wrote_ench = false;
    if let Some(enchantments) = enchantments {
        let entries: Vec<_> = enchantments
            .iter()
            .filter_map(|(enchantment, level)| bedrock::enchantment_tag(enchantment, *level))
            .collect();
        if !entries.is_empty() {
            data.put_list("ench", entries);
            wrote_ench = true;
        }
    }
    if !wrote_ench
        && stack
            .get_data_component::<EnchantmentGlintOverrideImpl>()
            .is_some_and(|override_glint| override_glint.glint)
    {
        // Bedrock은 빈 `ench` 목록으로 커스텀 아이템/갑옷의 인챈트 광택을 렌더링한다.
        data.put_list("ench", Vec::new());
    }
    if let Some(color) = stack.get_data_component::<DyedColorImpl>() {
        // Inventory and equipment use opaque ARGB; the shared stack holds RGB.
        data.put_int("customColor", (color.rgb & 0x00ff_ffff) | -0x0100_0000);
    }
    if let Some(trim) = stack.get_data_component::<TrimImpl>()
        && let (Some(material), Some(pattern)) = (trim.material_enum(), trim.pattern_enum())
    {
        let mut bedrock_trim = NbtCompound::new();
        bedrock_trim.put_string("Material", material.to_name().into());
        bedrock_trim.put_string("Pattern", pattern.to_name().into());
        data.put_compound("Trim", bedrock_trim);
    }
    let mut display = NbtCompound::new();
    if let Some(name) = stack.get_custom_name() {
        display.put_string("Name", display_text(name));
    }
    if let Some(lore) = stack.get_data_component::<LoreImpl>()
        && !lore.lines.is_empty()
    {
        let lines = lore
            .lines
            .iter()
            .map(|line| NbtTag::String(display_text(line).into()))
            .collect();
        display.put_list("Lore", lines);
    }
    if !display.is_empty() {
        data.put_compound("display", display);
    }
    data.into()
}

fn charged_item(stack: &ItemStack, legacy: bool) -> Option<NbtCompound> {
    if stack.item != &Item::CROSSBOW {
        return None;
    }

    // Bedrock renders one loaded item. Keep the full authoritative list in the shared stack.
    stack
        .get_data_component::<ChargedProjectilesImpl>()?
        .projectile_stacks()
        .find_map(|projectile| {
            if !matches!(
                projectile.item.registry_key,
                "arrow" | "tipped_arrow" | "spectral_arrow" | "firework_rocket"
            ) {
                return None;
            }

            let mapping = JavaToBedrockItemMapping::from_java_item_id(projectile.item.id)?;
            let damage = potion_aux(&projectile, mapping.bedrock_item.id, legacy)
                .unwrap_or(mapping.bedrock_data);
            let damage = u16::try_from(damage).ok()?.cast_signed();
            let mut entry = NbtCompound::new();
            entry.put_string("Name", mapping.bedrock_item.registry_key.into());
            entry.put_byte("Count", projectile.item_count.cast_signed());
            entry.put_short("Damage", damage);
            let tag = item_nbt(&projectile, legacy).root_tag;
            if !tag.is_empty() {
                entry.put_compound("tag", tag);
            }
            Some(entry)
        })
}

/// The response uses a protocol string, not the longer little-endian NBT string.
/// Consumed stacks can still carry components after their count reaches zero.
#[must_use]
pub fn stack_response_name(stack: &ItemStack) -> String {
    if stack.is_empty() {
        return String::new();
    }
    let mut name = stack
        .get_custom_name()
        .map_or_else(String::new, display_text);
    name.truncate(name.floor_char_boundary(i16::MAX as usize));
    name
}

fn display_text(component: &TextComponent) -> String {
    let mut text = component.0.to_bedrock_legacy(Locale::EnUs);
    // Little-endian inventory NBT uses u16 byte lengths for strings.
    text.truncate(text.floor_char_boundary(usize::from(u16::MAX)));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bedrock::network_item::NetworkItemDescriptor,
        serial::{PacketRead, PacketWrite},
    };
    use sculith_data::item::BedrockItem;
    use std::io;

    #[test]
    fn stack_names_stop_at_a_valid_protocol_string_boundary() {
        let mut stack = ItemStack::new(1, &Item::DIAMOND);
        let name = "가".repeat(11_000);
        stack.set_custom_name(name.clone());
        let response = stack_response_name(&stack);
        assert_eq!(response.len(), name.floor_char_boundary(i16::MAX as usize));
        assert!(name.starts_with(&response));
        assert_eq!(
            item_nbt(&stack, false)
                .root_tag
                .get_compound("display")
                .and_then(|display| display.get_string("Name")),
            Some(name.as_str())
        );
    }

    fn saved_stack(stack: &ItemStack) -> NbtCompound {
        let mut saved = NbtCompound::new();
        stack.write_item_stack(&mut saved);
        saved
    }

    fn wire_nbt(stack: &ItemStack) -> io::Result<NbtCompound> {
        let mut bytes = Vec::new();
        NetworkItemDescriptor::from(stack).write(&mut bytes)?;
        let mut payload = bytes.as_slice();
        let descriptor = NetworkItemDescriptor::read(&mut payload)?;
        assert!(payload.is_empty());
        Ok(descriptor.nbt_data.root_tag)
    }

    #[test]
    fn projects_a_persisted_charge_without_changing_shared_projectiles() -> io::Result<()> {
        let mut crossbow = ItemStack::new(1, &Item::CROSSBOW);
        let discharged = wire_nbt(&crossbow)?;
        assert!(discharged.get_compound("chargedItem").is_none());
        crossbow.set_data_component(ChargedProjectilesImpl {
            projectiles: vec![
                saved_stack(&ItemStack::new(1, &Item::CROSSBOW)),
                saved_stack(&ItemStack::new(1, &Item::ARROW)),
                saved_stack(&ItemStack::new(1, &Item::FIREWORK_ROCKET)),
            ],
        });
        let saved = saved_stack(&crossbow);
        let reloaded = ItemStack::read_item_stack(&saved)
            .ok_or_else(|| io::Error::other("invalid saved crossbow"))?;
        let decoded = wire_nbt(&reloaded)?;
        let projectile = decoded
            .get_compound("chargedItem")
            .ok_or_else(|| io::Error::other("missing charged item"))?;
        assert_eq!(projectile.get_string("Name"), Some("minecraft:arrow"));
        assert_eq!(projectile.get_byte("Count"), Some(1));
        assert_eq!(projectile.get_short("Damage"), Some(0));
        assert_eq!(projectile.child_tags.len(), 3);
        assert_eq!(saved_stack(&reloaded), saved);
        Ok(())
    }

    #[test]
    fn projects_nested_freezing_ammunition_for_the_viewer() -> io::Result<()> {
        use sculith_data::{item_stack::bedrock::potion_aux_for_contents, potion::Potion};
        let mut arrow = ItemStack::new(1, &Item::TIPPED_ARROW);
        let contents = potion_contents_from_bedrock(BedrockItem::ARROW.id, 48)
            .ok_or_else(|| io::Error::other("missing freezing variant"))?;
        assert_eq!(contents.potion_id, Some(i32::from(Potion::FREEZING.id)));
        let old = potion_aux_for_contents(BedrockItem::ARROW.id, &contents.legacy_view())
            .ok_or_else(|| io::Error::other("missing old arrow projection"))?;
        arrow.set_data_component(contents);
        let mut stack = ItemStack::new(1, &Item::CROSSBOW);
        stack.set_data_component(ChargedProjectilesImpl {
            projectiles: vec![saved_stack(&arrow)],
        });
        for (legacy, aux) in [(false, 48), (true, old), (false, 48)] {
            let nbt = NetworkItemDescriptor::for_protocol(&stack, legacy).nbt_data;
            assert_eq!(
                nbt.root_tag
                    .get_compound("chargedItem")
                    .and_then(|item| item.get_short("Damage"))
                    .map(|n| u32::from(n.cast_unsigned())),
                Some(aux)
            );
        }
        Ok(())
    }

    #[test]
    fn projects_tipped_arrow_metadata_and_child_tag() -> io::Result<()> {
        let mut arrow = ItemStack::new(1, &Item::TIPPED_ARROW);
        let potion = potion_contents_from_bedrock(BedrockItem::ARROW.id, 37)
            .ok_or_else(|| io::Error::other("missing tipped arrow variant"))?;
        arrow.set_data_component(potion);
        arrow.set_custom_name("Tipped projectile".into());
        let mut crossbow = ItemStack::new(1, &Item::CROSSBOW);
        crossbow.set_data_component(ChargedProjectilesImpl {
            projectiles: vec![saved_stack(&arrow)],
        });
        let decoded = wire_nbt(&crossbow)?;
        let projectile = decoded
            .get_compound("chargedItem")
            .ok_or_else(|| io::Error::other("missing tipped projectile"))?;
        assert_eq!(projectile.get_string("Name"), Some("minecraft:arrow"));
        assert_eq!(projectile.get_byte("Count"), Some(1));
        assert_eq!(projectile.get_short("Damage"), Some(37));
        assert_eq!(
            projectile
                .get_compound("tag")
                .and_then(|tag| tag.get_compound("display"))
                .and_then(|display| display.get_string("Name")),
            Some("Tipped projectile"),
        );
        Ok(())
    }
}

#[cfg(test)]
mod map_wire_tests {
    use super::*;
    use crate::bedrock::network_item::{NetworkItemDescriptor, NetworkItemStackDescriptor};

    #[test]
    fn carried_maps_keep_the_same_nonzero_identifier_in_both_layouts() -> std::io::Result<()> {
        let mut stack = ItemStack::new(1, &Item::FILLED_MAP);
        for (id, uuid) in [(0, 1), (72, 73), (i32::MAX, i64::from(i32::MAX) + 1)] {
            stack.set_data_component(MapIdImpl { id });
            for legacy in [false, true] {
                let equipment = NetworkItemDescriptor::for_protocol(&stack, legacy);
                let inventory = NetworkItemStackDescriptor::for_protocol(&stack, legacy);
                let (inventory_nbt, ..) =
                    crate::bedrock::network_item::read_user_data(&inventory.extra_data, false)?;
                for data in [&equipment.nbt_data, &inventory_nbt] {
                    assert_eq!(data.get_long("map_uuid"), Some(uuid));
                    assert_eq!(data.get_int("map_name_index"), Some(id.saturating_add(1)));
                }
            }
        }
        for (item, id) in [(&Item::FILLED_MAP, -1), (&Item::MAP, 9), (&Item::STONE, 7)] {
            let mut other = ItemStack::new(1, item);
            other.set_data_component(MapIdImpl { id });
            assert!(
                NetworkItemDescriptor::from(&other)
                    .nbt_data
                    .get_long("map_uuid")
                    .is_none()
            );
        }
        Ok(())
    }
}

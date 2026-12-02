use sculith_data::{
    data_component_impl::{
        ChargedProjectilesImpl, DyedColorImpl, EnchantmentGlintOverrideImpl, EnchantmentsImpl,
        LoreImpl, PotionContentsImpl, StoredEnchantmentsImpl, TrimImpl,
    },
    item::{Item, JavaToBedrockItemMapping},
    item_stack::{ItemStack, bedrock},
};
use sculith_nbt::{Nbt, NbtCompound, tag::NbtTag};
use sculith_util::{text::TextComponent, translation::Locale};

pub use bedrock::potion_contents_from_bedrock;

pub(super) fn potion_aux(stack: &ItemStack, bedrock_id: i16) -> Option<u32> {
    if !bedrock::uses_potion_aux(bedrock_id) && stack.item != &Item::TIPPED_ARROW {
        return None;
    }
    bedrock::potion_aux_for_contents(
        bedrock_id,
        stack.get_data_component::<PotionContentsImpl>()?,
    )
}

pub(super) fn item_nbt(stack: &ItemStack) -> Nbt {
    let mut data = NbtCompound::new();
    if let Some(projectile) = charged_item(stack) {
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

fn charged_item(stack: &ItemStack) -> Option<NbtCompound> {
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
            let damage =
                potion_aux(&projectile, mapping.bedrock_item.id).unwrap_or(mapping.bedrock_data);
            let damage = u16::try_from(damage).ok()?.cast_signed();
            let mut entry = NbtCompound::new();
            entry.put_string("Name", mapping.bedrock_item.registry_key.into());
            entry.put_byte("Count", projectile.item_count.cast_signed());
            entry.put_short("Damage", damage);
            let tag = item_nbt(&projectile).root_tag;
            if !tag.is_empty() {
                entry.put_compound("tag", tag);
            }
            Some(entry)
        })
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

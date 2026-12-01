use pumpkin_data::{
    data_component_impl::{
        DyedColorImpl, EnchantmentGlintOverrideImpl, EnchantmentsImpl, LoreImpl,
        PotionContentsImpl, StoredEnchantmentsImpl, TrimImpl,
    },
    item::Item,
    item_stack::{ItemStack, bedrock},
};
use pumpkin_nbt::{Nbt, NbtCompound, tag::NbtTag};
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

fn display_text(component: &TextComponent) -> String {
    let mut text = component.0.to_bedrock_legacy(Locale::EnUs);
    // Little-endian inventory NBT uses u16 byte lengths for strings.
    text.truncate(text.floor_char_boundary(usize::from(u16::MAX)));
    text
}

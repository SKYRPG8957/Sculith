use sculith_data::{
    data_component_impl::{AxolotlVariantImpl, BucketEntityDataImpl},
    item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::NbtCompound;

// Keep the actor metadata and the bucket's translation key in the same order.
// Bedrock 1.26.63 sends no Variant tag for Lucy but does send ColorID.
const AXOLOTL_COLOURS: [(&str, i32, &str); 5] = [
    ("lucy", 0, "item.axolotlColorLucy.name"),
    ("wild", 3, "item.axolotlColorWild.name"),
    ("gold", 2, "item.axolotlColorGold.name"),
    ("cyan", 1, "item.axolotlColorCyan.name"),
    ("blue", 4, "item.axolotlColorBlue.name"),
];

/// Map an axolotl variant from the shared world to Bedrock actor metadata.
#[must_use]
pub const fn bedrock_axolotl_variant(java_id: i32) -> i32 {
    if java_id >= 0 && (java_id as usize) < AXOLOTL_COLOURS.len() {
        AXOLOTL_COLOURS[java_id as usize].1
    } else {
        0
    }
}

pub(super) fn write_bucket(stack: &ItemStack, data: &mut NbtCompound) {
    if stack.item.id != Item::AXOLOTL_BUCKET.id {
        return;
    }
    let Some(colour) = stack.get_data_component::<AxolotlVariantImpl>() else {
        return;
    };
    let key = colour
        .value
        .strip_prefix("minecraft:")
        .unwrap_or(&colour.value);
    let Some(&(_, variant, translation)) = AXOLOTL_COLOURS.iter().find(|entry| entry.0 == key)
    else {
        return;
    };
    data.put_string("identifier", "minecraft:axolotl".into());
    data.put_bool("AppendCustomName", true);
    data.put_string("ColorID", translation.into());
    if variant != 0 {
        data.put_int("Variant", variant);
    }
    // Only project client-visible fields. The original Java bucket compound
    // stays on the server and is authoritative when releasing the animal.
    if let Some(age) = stack
        .get_data_component::<BucketEntityDataImpl>()
        .and_then(|value| value.nbt.as_ref())
        .and_then(|tag| tag.get_int("Age"))
        .filter(|age| *age < 0)
    {
        data.put_bool("IsBaby", true);
        data.put_int("Age", age);
    }
}

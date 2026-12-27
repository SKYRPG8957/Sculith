use super::{NetworkItemDescriptor, NetworkItemStackDescriptor, PacketRead, PacketWrite};
use sculith_data::{
    data_component_impl::{AxolotlVariantImpl, BucketEntityDataImpl},
    item::Item,
    item_stack::ItemStack,
};
use sculith_nbt::NbtCompound;

fn capture(variant: &str, age: i32) -> ItemStack {
    let mut stack = ItemStack::new(1, &Item::AXOLOTL_BUCKET);
    stack.set_data_component(AxolotlVariantImpl {
        value: variant.to_owned().into(),
    });
    let mut tag = NbtCompound::new();
    tag.put_int("Age", age);
    tag.put_int("Variant", 900);
    tag.put_int("operator_only", 1);
    stack.set_data_component(BucketEntityDataImpl { nbt: Some(tag) });
    stack
}

#[test]
fn bucket_colours_match_bedrock_without_rewriting_the_shared_stack() -> std::io::Result<()> {
    for (key, be, colour) in [
        ("lucy", 0, "Lucy"),
        ("minecraft:wild", 3, "Wild"),
        ("gold", 2, "Gold"),
        ("cyan", 1, "Cyan"),
        ("blue", 4, "Blue"),
    ] {
        let stack = capture(key, -23995);
        let before = stack.clone();
        for legacy in [false, true] {
            let mut slot = Vec::new();
            NetworkItemStackDescriptor::for_protocol(&stack, legacy).write(&mut slot)?;
            let mut hand = Vec::new();
            NetworkItemDescriptor::for_protocol(&stack, legacy).write(&mut hand)?;
            for bytes in [slot, hand] {
                let mut cursor = bytes.as_slice();
                let nbt = NetworkItemDescriptor::read(&mut cursor)?.nbt_data;
                assert!(cursor.is_empty());
                assert_eq!(nbt.get_string("identifier"), Some("minecraft:axolotl"));
                assert_eq!(nbt.get_int("Variant"), (be != 0).then_some(be));
                assert_eq!(
                    nbt.get_string("ColorID"),
                    Some(format!("item.axolotlColor{colour}.name").as_str())
                );
                assert_eq!(nbt.get_bool("AppendCustomName"), Some(true));
                assert_eq!(nbt.get_bool("IsBaby"), Some(true));
                assert_eq!(nbt.get_int("Age"), Some(-23995));
                assert!(nbt.get("operator_only").is_none());
            }
        }
        assert!(stack.are_equal(&before));
    }
    Ok(())
}

#[test]
fn adult_axolotl_and_regular_water_do_not_gain_baby_or_private_data() {
    let stack = capture("wild", 6000);
    let nbt = NetworkItemDescriptor::from(&stack).nbt_data;
    assert_eq!(nbt.get_int("Variant"), Some(3));
    assert!(nbt.get("IsBaby").is_none());
    assert!(nbt.get("Age").is_none());
    let mut water = ItemStack::new(1, &Item::WATER_BUCKET);
    water.patch = stack.patch;
    let plain = NetworkItemDescriptor::from(&water).nbt_data;
    for key in [
        "Variant",
        "identifier",
        "ColorID",
        "Age",
        "IsBaby",
        "operator_only",
    ] {
        assert!(plain.get(key).is_none());
    }
}

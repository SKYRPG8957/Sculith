use sculith_nbt::{Nbt, NbtCompound, tag::NbtTag};

#[test]
fn sorted_compounds_preserve_the_order_of_list_entries() -> Result<(), sculith_nbt::Error> {
    let make = |forward| {
        let keys = if forward {
            ["a", "b", "c"]
        } else {
            ["c", "b", "a"]
        };
        let mut root = NbtCompound::new();
        let mut nested = NbtCompound::new();
        for name in keys {
            root.put_string(name, name.to_owned());
            nested.put_string(name, name.to_owned());
        }
        root.put_list("data", vec![nested.into(), NbtCompound::new().into()]);
        root.put_list(
            "order",
            vec![NbtTag::Int(3), NbtTag::Int(1), NbtTag::Int(2)],
        );
        Nbt::new("components".to_owned(), root)
    };
    let original = make(true);
    let bytes = original.clone().write_bedrock_ordered()?;
    assert_eq!(bytes, make(false).write_bedrock_ordered()?);
    assert_eq!(Nbt::read_bedrock(&mut bytes.as_ref())?, original);
    Ok(())
}

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::BTreeMap;

pub(super) type Ranges = BTreeMap<String, Vec<[u16; 3]>>;

pub(super) fn ranges() -> serde_json::Result<Ranges> {
    serde_json::from_str(include_str!("../../../assets/java/26_4_registries.json"))
}

/// The server's stable IDs are independent of the order of a client's registries.
pub fn build() -> TokenStream {
    let Ok(tables) = ranges() else {
        return quote! { compile_error!("Invalid Java 26.4 registry ranges"); };
    };
    let mut output = TokenStream::new();
    for (registry, ranges) in tables {
        let name = format_ident!("{}", registry.to_uppercase());
        let mut ids = Vec::new();
        for [start, end, wire] in &ranges {
            assert_eq!(usize::from(*start), ids.len(), "Non-contiguous {registry}");
            assert!(start <= end, "Invalid {registry} range");
            ids.extend((0..=end - start).map(|offset| wire + offset));
        }
        let len = ids.len();
        if registry == "item" {
            let mut reverse = vec![u16::MAX; len];
            for (index, &id) in ids.iter().enumerate() {
                let slot = &mut reverse[usize::from(id)];
                assert_eq!(*slot, u16::MAX, "Duplicate Java item ID {id}");
                *slot = index as u16;
            }
            output.extend(quote! {
                pub static ITEM_FROM_WIRE: [u16; #len] = [#(#reverse),*];
            });
        }
        if ranges.len() > len / 4 {
            output.extend(quote! {
                pub static #name: [u16; #len] = [#(#ids),*];
            });
        } else {
            let runs = ranges
                .iter()
                .map(|[start, end, wire]| quote! {(#start, #end, #wire)});
            output.extend(quote! {
                pub static #name: [u16; #len] = expand(&[#(#runs),*]);
            });
        }
    }
    quote! {
        const fn expand<const N: usize>(ranges: &[(u16, u16, u16)]) -> [u16; N] {
            let mut table = [0; N];
            let mut i = 0;
            while i < ranges.len() {
                let (start, end, wire) = ranges[i];
                let mut index = start;
                while index <= end {
                    table[index as usize] = wire + (index - start);
                    index += 1;
                }
                i += 1;
            }
            table
        }

        #output
    }
}

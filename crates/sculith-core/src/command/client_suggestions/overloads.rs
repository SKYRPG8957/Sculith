use std::collections::BTreeSet;

use indexmap::IndexMap;
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{
    BuilderContext, EnumData, OverloadData, ParamData, arg_flags, bedrock_literal_enum_index,
    raw_bedrock_overload,
};

const FIXED_ENUM_FLAGS: u32 = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
const MERGED_OPTIONS_PREFIX: &str = "SculithCommandOptions_";

type ParameterShape<'a> = (&'a str, u32, bool, u8);
type OverloadShape<'a> = (bool, Vec<ParameterShape<'a>>);

struct LiteralChoices {
    overload_indices: Vec<usize>,
    values: Vec<u32>,
}

pub(super) fn merge_literal_overloads(
    overloads: &mut Vec<OverloadData>,
    ctx: &mut BuilderContext<'_>,
) {
    let width = overloads
        .iter()
        .map(|overload| overload.parameter_data.len())
        .max()
        .unwrap_or_default();
    let mut merged_enums = FxHashMap::default();

    // Chained subcommands link the first literal's singleton enum to each keyword.
    for slot in usize::from(ctx.has_chain)..width {
        let groups = literal_groups(overloads, ctx, slot);
        if groups.is_empty() {
            continue;
        }

        let mut removed = vec![false; overloads.len()];
        for LiteralChoices {
            overload_indices,
            mut values,
        } in groups
        {
            let Some((&retained, duplicates)) = overload_indices.split_first() else {
                continue;
            };

            values.sort_unstable_by(|&left, &right| {
                ctx.enum_values[left as usize].cmp(&ctx.enum_values[right as usize])
            });
            values.dedup();
            if values.len() > 1 {
                let symbol = *merged_enums
                    .entry(values.clone())
                    .or_insert_with(|| choices_symbol(ctx, values));
                let parameter = &mut overloads[retained].parameter_data[slot];
                parameter.name = format!("option_{}", slot + 1);
                parameter.parse_symbol = symbol;
            }

            for &duplicate in duplicates {
                removed[duplicate] = true;
            }
        }

        let mut indices = removed.into_iter();
        overloads.retain(|_| indices.next() == Some(false));
    }
}

fn literal_groups(
    overloads: &[OverloadData],
    ctx: &BuilderContext<'_>,
    slot: usize,
) -> Vec<LiteralChoices> {
    let mut groups: IndexMap<OverloadShape<'_>, LiteralChoices, FxBuildHasher> =
        IndexMap::default();
    for (index, overload) in overloads.iter().enumerate() {
        let Some(parameter) = overload.parameter_data.get(slot) else {
            continue;
        };
        if parameter.is_optional || parameter.options != 0 {
            continue;
        }
        let Some(enum_index) = bedrock_literal_enum_index(parameter, ctx) else {
            continue;
        };
        let value = ctx.enums[enum_index as usize].values[0];
        if parameter.name != ctx.enum_values[value as usize] {
            continue;
        }

        // Every other parameter, including earlier merges, must have the same
        // grammar. Each merge therefore represents a union along only one axis.
        let shape = overload
            .parameter_data
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != slot)
            .map(|(_, param)| {
                (
                    param.name.as_str(),
                    param.parse_symbol,
                    param.is_optional,
                    param.options,
                )
            })
            .collect();

        let choices = groups
            .entry((overload.is_chaining, shape))
            .or_insert_with(|| LiteralChoices {
                overload_indices: Vec::new(),
                values: Vec::new(),
            });
        choices.overload_indices.push(index);
        choices.values.push(value);
    }

    groups
        .into_values()
        .filter(|choices| choices.overload_indices.len() > 1)
        .collect()
}

/// Projects the leading literals when a command cannot fit the Bedrock overload limit.
/// The server remains responsible for parsing the rest of each command.
pub(super) fn project_overflow_overloads(
    overloads: &[OverloadData],
    ctx: &mut BuilderContext<'_>,
) -> Option<Vec<OverloadData>> {
    let mut head_only = BTreeSet::new();
    let mut required_tail = BTreeSet::new();
    let mut optional_tail = BTreeSet::new();
    let mut accepts_empty = false;
    let mut has_nonliteral_head = false;

    for overload in overloads {
        let Some((head, tail)) = overload.parameter_data.split_first() else {
            accepts_empty = true;
            continue;
        };
        let Some(choices) = leading_literals(ctx, head) else {
            has_nonliteral_head = true;
            accepts_empty |= head.is_optional && tail.iter().all(|p| p.is_optional);
            continue;
        };

        let values = if tail.is_empty() {
            &mut head_only
        } else if tail.iter().all(|p| p.is_optional) {
            &mut optional_tail
        } else {
            &mut required_tail
        };
        values.extend(choices.iter().copied());
    }
    if head_only.is_empty() && required_tail.is_empty() && optional_tail.is_empty() {
        return None;
    }

    // An exact head-only overload makes the rest optional for the same literal.
    optional_tail.extend(head_only.intersection(&required_tail).copied());
    head_only.retain(|value| !optional_tail.contains(value));
    required_tail.retain(|value| !optional_tail.contains(value));

    let mut projected = Vec::with_capacity(5);
    if accepts_empty {
        projected.push(OverloadData {
            is_chaining: false,
            parameter_data: Vec::new(),
        });
    }
    for (choices, tail) in [
        (head_only, None),
        (optional_tail, Some(true)),
        (required_tail, Some(false)),
    ] {
        if choices.is_empty() {
            continue;
        }
        let mut choices: Vec<_> = choices.into_iter().collect();
        choices.sort_unstable_by(|&left, &right| {
            ctx.enum_values[left as usize].cmp(&ctx.enum_values[right as usize])
        });
        let mut overload = tail.map_or(
            OverloadData {
                is_chaining: false,
                parameter_data: Vec::new(),
            },
            raw_bedrock_overload,
        );
        overload.parameter_data.insert(
            0,
            ParamData {
                name: "option".into(),
                parse_symbol: choices_symbol(ctx, choices),
                is_optional: false,
                options: 0,
            },
        );
        projected.push(overload);
    }
    if has_nonliteral_head {
        projected.push(raw_bedrock_overload(false));
    }
    Some(projected)
}

fn leading_literals<'a>(ctx: &'a BuilderContext<'_>, parameter: &ParamData) -> Option<&'a [u32]> {
    if parameter.is_optional
        || parameter.options != 0
        || parameter.parse_symbol & FIXED_ENUM_FLAGS != FIXED_ENUM_FLAGS
    {
        return None;
    }
    let enum_index = (parameter.parse_symbol & !FIXED_ENUM_FLAGS) as usize;
    let data = ctx.enums.get(enum_index)?;
    (data.name.starts_with(MERGED_OPTIONS_PREFIX)
        || bedrock_literal_enum_index(parameter, ctx).is_some())
    .then_some(&data.values)
}

fn choices_symbol(ctx: &mut BuilderContext<'_>, values: Vec<u32>) -> u32 {
    let index = ctx.enums.len() as u32;
    ctx.enums.push(EnumData {
        name: format!("{MERGED_OPTIONS_PREFIX}{index}"),
        values,
    });
    FIXED_ENUM_FLAGS | index
}

#[cfg(test)]
mod tests {
    use indexmap::IndexSet;
    use rustc_hash::FxHashSet;

    use super::super::{
        CommandSource, ROOT_NODE_ID, SoftEnumData, arg_types, bedrock_literal_parameter,
    };
    use super::*;

    fn literals(ctx: &mut BuilderContext<'_>, values: &[&str], is_chaining: bool) -> OverloadData {
        OverloadData {
            is_chaining,
            parameter_data: values
                .iter()
                .map(|value| bedrock_literal_parameter(value, ctx))
                .collect(),
        }
    }

    fn candidates<'a>(ctx: &'a BuilderContext<'_>, parameter: &ParamData) -> Vec<&'a str> {
        let flags = arg_flags::ARG_FLAG_VALID | arg_flags::ARG_FLAG_ENUM;
        assert_eq!(parameter.parse_symbol & flags, flags);
        ctx.enums[(parameter.parse_symbol & !flags) as usize]
            .values
            .iter()
            .map(|&value| ctx.enum_values[value as usize].as_str())
            .collect()
    }

    fn context<'a>(
        enums: &'a mut Vec<EnumData>,
        enum_values: &'a mut IndexSet<String, FxBuildHasher>,
        soft_enums: &'a mut Vec<SoftEnumData>,
        source: &'a CommandSource,
        has_chain: bool,
    ) -> BuilderContext<'a> {
        BuilderContext {
            enum_values,
            enums,
            soft_enums,
            text_registry_symbols: FxHashSet::default(),
            source,
            signature_id: ROOT_NODE_ID,
            chain_index: 0,
            has_chain,
        }
    }

    #[test]
    fn merges_more_than_250_overloads_with_all_literal_candidates() {
        let source = CommandSource::dummy();
        let mut enums = Vec::new();
        let mut values = IndexSet::default();
        let mut soft_enums = Vec::new();
        let mut ctx = context(&mut enums, &mut values, &mut soft_enums, &source, false);
        let names: Vec<_> = (0..300).map(|i| format!("choice_{i:03}")).collect();
        let mut overloads: Vec<_> = names
            .iter()
            .rev()
            .map(|name| literals(&mut ctx, &[name, "tail"], false))
            .collect();

        merge_literal_overloads(&mut overloads, &mut ctx);

        assert_eq!(overloads.len(), 1);
        let parameters = &overloads[0].parameter_data;
        assert_eq!(
            candidates(&ctx, &parameters[0]),
            names.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(candidates(&ctx, &parameters[1]), ["tail"]);
    }

    #[test]
    fn merged_overloads_do_not_add_correlated_pairs() {
        let source = CommandSource::dummy();
        let mut enums = Vec::new();
        let mut values = IndexSet::default();
        let mut soft_enums = Vec::new();
        let mut ctx = context(&mut enums, &mut values, &mut soft_enums, &source, false);
        let pairs = [["a", "x"], ["b", "x"], ["a", "y"], ["c", "z"]];
        let mut overloads = pairs
            .iter()
            .map(|pair| literals(&mut ctx, pair, false))
            .collect();

        merge_literal_overloads(&mut overloads, &mut ctx);

        assert_eq!(overloads.len(), 3);
        let mut actual = BTreeSet::new();
        for overload in &overloads {
            let left = candidates(&ctx, &overload.parameter_data[0]);
            let right = candidates(&ctx, &overload.parameter_data[1]);
            for left in left {
                for &right in &right {
                    actual.insert([left, right]);
                }
            }
        }
        assert_eq!(actual, BTreeSet::from(pairs));
    }

    #[test]
    fn chained_overloads_keep_first_literals_for_the_chain_table() {
        let source = CommandSource::dummy();
        let mut enums = Vec::new();
        let mut values = IndexSet::default();
        let mut soft_enums = Vec::new();
        let mut ctx = context(&mut enums, &mut values, &mut soft_enums, &source, true);
        let mut overloads = [["if", "x"], ["if", "y"], ["unless", "x"], ["unless", "y"]]
            .iter()
            .map(|pair| literals(&mut ctx, pair, true))
            .collect();

        merge_literal_overloads(&mut overloads, &mut ctx);

        assert_eq!(overloads.len(), 2);
        for (overload, head) in overloads.iter().zip(["if", "unless"]) {
            assert!(overload.is_chaining);
            let first = &overload.parameter_data[0];
            assert!(bedrock_literal_enum_index(first, &ctx).is_some());
            assert_eq!(candidates(&ctx, first), [head]);
            assert_eq!(candidates(&ctx, &overload.parameter_data[1]), ["x", "y"]);
        }
    }

    #[test]
    fn irreducible_overloads_keep_all_leading_literals_and_root_syntax() -> std::io::Result<()> {
        let source = CommandSource::dummy();
        let mut enums = Vec::new();
        let mut values = IndexSet::default();
        let mut soft_enums = Vec::new();
        let mut ctx = context(&mut enums, &mut values, &mut soft_enums, &source, false);
        let names: Vec<_> = (0..300).map(|i| format!("head_{i:03}")).collect();
        let mut overloads: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| literals(&mut ctx, &[name, &format!("tail_{}", i.max(1))], false))
            .collect();
        overloads.push(literals(&mut ctx, &[&names[0]], false));
        overloads.push(literals(&mut ctx, &["about"], false));
        overloads.push(literals(&mut ctx, &[], false));
        overloads.push(raw_bedrock_overload(false));

        merge_literal_overloads(&mut overloads, &mut ctx);
        assert_eq!(overloads.len(), 302);
        let projected = project_overflow_overloads(&overloads, &mut ctx)
            .ok_or_else(|| std::io::Error::other("missing first-literal projection"))?;
        assert_eq!(projected.len(), 5);
        assert!(projected.iter().all(|overload| !overload.is_chaining));
        assert!(projected[0].parameter_data.is_empty());
        assert_eq!(projected[1].parameter_data.len(), 1);
        assert_eq!(candidates(&ctx, &projected[1].parameter_data[0]), ["about"]);
        let expected_raw = arg_flags::ARG_FLAG_VALID | arg_types::ARG_TYPE_RAW_TEXT;
        for (overload, optional, expected) in [
            (&projected[2], true, &names[..1]),
            (&projected[3], false, &names[1..]),
        ] {
            let [head, tail] = overload.parameter_data.as_slice() else {
                return Err(std::io::Error::other("missing first choice or tail"));
            };
            assert_eq!(
                candidates(&ctx, head),
                expected.iter().map(String::as_str).collect::<Vec<_>>()
            );
            assert!(!head.is_optional);
            assert_eq!(tail.parse_symbol, expected_raw);
            assert_eq!(tail.is_optional, optional);
        }
        assert_eq!(projected[4].parameter_data.len(), 1);
        assert_eq!(projected[4].parameter_data[0].parse_symbol, expected_raw);
        Ok(())
    }
}

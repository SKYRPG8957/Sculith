use std::{fs, path::Path};

use heck::ToShoutySnakeCase;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use sculith_util::loot_table::{
    DynamicLootCondition, DynamicLootEntry, DynamicLootEntryKind, DynamicLootFunction,
    DynamicLootPool, DynamicLootTable, LootBonusFormula, LootEnchantOptions, LootEntityTarget,
    LootFunctionKind, LootItemModifier, LootNumberProvider, LootRegistryOptions,
    parser::parse_loot_table_with_predicates,
};
use serde::Deserialize;
use serde_json::Value;

pub fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::Many(values) => values,
        OneOrMany::One(value) => vec![value],
    })
}

#[derive(Default)]
struct Generator {
    predicates: TokenStream,
    predicate_count: usize,
}

fn json_tokens(value: &Value) -> TokenStream {
    match value {
        Value::Null => quote! { LootPredicateValue::Null },
        Value::Bool(value) => quote! { LootPredicateValue::Bool(#value) },
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                quote! { LootPredicateValue::from(#value) }
            } else if let Some(value) = value.as_u64() {
                quote! { LootPredicateValue::from(#value) }
            } else {
                let value = value.as_f64().unwrap();
                quote! { LootPredicateValue::from(#value) }
            }
        }
        Value::String(value) => quote! { LootPredicateValue::String(#value.to_owned()) },
        Value::Array(values) => {
            let values = values.iter().map(json_tokens);
            quote! { LootPredicateValue::Array(vec![#(#values),*]) }
        }
        Value::Object(values) => {
            let values = values.iter().map(|(key, value)| {
                let value = json_tokens(value);
                quote! { (#key.to_owned(), #value) }
            });
            quote! { LootPredicateValue::Object([#(#values),*].into_iter().collect()) }
        }
    }
}

fn number_tokens(provider: LootNumberProvider) -> TokenStream {
    match provider {
        LootNumberProvider::Constant(value) => quote! { LootNumberProvider::Constant(#value) },
        LootNumberProvider::Uniform { min, max } => {
            quote! {LootNumberProvider::Uniform {min: #min, max: #max}}
        }
        LootNumberProvider::Binomial { n, probability } => {
            quote! {LootNumberProvider::Binomial {n: #n, probability: #probability}}
        }
    }
}

fn enchant_options_tokens(options: &LootEnchantOptions) -> TokenStream {
    registry_options_tokens(options, quote! { LootEnchantOptions })
}

fn registry_options_tokens(options: &LootRegistryOptions, ty: TokenStream) -> TokenStream {
    match options {
        LootRegistryOptions::All => quote! { #ty::All },
        LootRegistryOptions::Tag(tag) => {
            let tag = tag.as_ref();
            quote! { #ty::Tag(std::borrow::Cow::Borrowed(#tag)) }
        }
        LootRegistryOptions::Names(names) => {
            let names = names.iter().map(|name| {
                let name = name.as_ref();
                quote! { std::borrow::Cow::Borrowed(#name) }
            });
            quote! { #ty::Names(std::borrow::Cow::Borrowed(&[#(#names),*])) }
        }
    }
}

fn modifier_tokens(modifier: &LootItemModifier) -> TokenStream {
    match modifier {
        LootItemModifier::Potion(name) => {
            let name = name.as_ref();
            quote! { LootItemModifier::Potion(std::borrow::Cow::Borrowed(#name)) }
        }
        LootItemModifier::Damage { remaining, add } => {
            let remaining = number_tokens(*remaining);
            quote! { LootItemModifier::Damage { remaining: #remaining, add: #add } }
        }
        LootItemModifier::OminousBottleAmplifier(amplifier) => {
            let value = number_tokens(*amplifier);
            quote! { LootItemModifier::OminousBottleAmplifier(#value) }
        }
        LootItemModifier::Instrument(options) => {
            let options = enchant_options_tokens(options);
            quote! { LootItemModifier::Instrument(#options) }
        }
        LootItemModifier::Trim { material, pattern } => {
            let (material, pattern) = (material.as_ref(), pattern.as_ref());
            quote! { LootItemModifier::Trim {
                material: std::borrow::Cow::Borrowed(#material),
                pattern: std::borrow::Cow::Borrowed(#pattern),
            } }
        }
    }
}

fn optional_number_tokens(value: Option<LootNumberProvider>) -> TokenStream {
    value.map_or_else(
        || quote! {None},
        |value| {
            let value = number_tokens(value);
            quote! {Some(#value)}
        },
    )
}

fn bonus_tokens(formula: LootBonusFormula) -> TokenStream {
    match formula {
        LootBonusFormula::OreDrops => quote! { LootBonusFormula::OreDrops },
        LootBonusFormula::UniformBonusCount(multiplier) => {
            quote! { LootBonusFormula::UniformBonusCount(#multiplier) }
        }
        LootBonusFormula::BinomialWithBonusCount { extra, probability } => {
            quote! { LootBonusFormula::BinomialWithBonusCount { extra: #extra, probability: #probability } }
        }
    }
}

impl Generator {
    fn predicate(&mut self, predicate: &Value) -> TokenStream {
        let name = format_ident!("LOOT_PREDICATE_{}", self.predicate_count);
        self.predicate_count += 1;
        let predicate = json_tokens(predicate);
        self.predicates.extend(quote! {static #name: std::sync::LazyLock<LootPredicateValue> = std::sync::LazyLock::new(|| #predicate);});
        quote! { &#name }
    }

    fn condition(&mut self, condition: &DynamicLootCondition) -> TokenStream {
        match condition {
            DynamicLootCondition::None => quote! { LootCondition::None },
            DynamicLootCondition::Never => quote! { LootCondition::Never },
            DynamicLootCondition::SilkTouch => quote! { LootCondition::SilkTouch },
            DynamicLootCondition::NoSilkTouch => quote! { LootCondition::NoSilkTouch },
            DynamicLootCondition::Shears => quote! { LootCondition::Shears },
            DynamicLootCondition::SilkTouchOrShears => quote! { LootCondition::SilkTouchOrShears },
            DynamicLootCondition::NoSilkTouchOrShears => {
                quote! { LootCondition::NoSilkTouchOrShears }
            }
            DynamicLootCondition::SurvivesExplosion => quote! { LootCondition::SurvivesExplosion },
            DynamicLootCondition::KilledByPlayer => quote! { LootCondition::KilledByPlayer },
            DynamicLootCondition::RandomChance { chance } => {
                quote! { LootCondition::RandomChance { chance: #chance } }
            }
            DynamicLootCondition::RandomChanceWithEnchantedBonus {
                enchantment,
                unenchanted_chance,
                enchanted_chance_base,
                enchanted_chance_per_level_above_first,
            } => {
                quote! { LootCondition::RandomChanceWithEnchantedBonus { enchantment: #enchantment, unenchanted_chance: #unenchanted_chance, enchanted_chance_base: #enchanted_chance_base, enchanted_chance_per_level_above_first: #enchanted_chance_per_level_above_first } }
            }
            DynamicLootCondition::RandomChanceWithLooting {
                chance,
                looting_multiplier,
            } => {
                quote! { LootCondition::RandomChanceWithLooting { chance: #chance, looting_multiplier: #looting_multiplier } }
            }
            DynamicLootCondition::TableBonus {
                enchantment,
                chances,
            } => {
                quote! { LootCondition::TableBonus { enchantment: #enchantment, chances: &[#(#chances),*] } }
            }
            DynamicLootCondition::AllOf(conditions) => {
                let conditions: Vec<_> = conditions
                    .iter()
                    .map(|condition| self.condition(condition))
                    .collect();
                quote! { LootCondition::AllOf(&[#(#conditions),*]) }
            }
            DynamicLootCondition::AnyOf(conditions) => {
                let conditions: Vec<_> = conditions
                    .iter()
                    .map(|condition| self.condition(condition))
                    .collect();
                quote! { LootCondition::AnyOf(&[#(#conditions),*]) }
            }
            DynamicLootCondition::Inverted(condition) => {
                let condition = self.condition(condition);
                quote! { LootCondition::Inverted(&#condition) }
            }
            DynamicLootCondition::EntityOnFire => quote! { LootCondition::EntityOnFire },
            DynamicLootCondition::DirectAttackerWeaponEnchantment(tag) => {
                quote! { LootCondition::DirectAttackerWeaponEnchantment(#tag) }
            }
            DynamicLootCondition::EntityProperties { target, predicate } => {
                let target = match target {
                    LootEntityTarget::This => quote! { LootEntityTarget::This },
                    LootEntityTarget::Attacker => quote! { LootEntityTarget::Attacker },
                    LootEntityTarget::DirectAttacker => quote! { LootEntityTarget::DirectAttacker },
                };
                let predicate = self.predicate(predicate);
                quote! { LootCondition::EntityProperties { target: #target, predicate: #predicate } }
            }
            DynamicLootCondition::LocationCheck { offset, predicate } => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::LocationCheck {offset: [#(#offset),*], predicate: #predicate}}
            }
            DynamicLootCondition::MatchBlock(predicate) => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::MatchBlock(#predicate)}
            }
            DynamicLootCondition::MatchTool(predicate) => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::MatchTool(#predicate)}
            }
            DynamicLootCondition::WeatherCheck {
                raining,
                thundering,
            } => {
                let option = |value: &Option<bool>| {
                    value.map_or_else(|| quote! {None}, |value| quote! {Some(#value)})
                };
                let raining = option(raining);
                let thundering = option(thundering);
                quote! {LootCondition::WeatherCheck {raining: #raining, thundering: #thundering}}
            }
            DynamicLootCondition::DamageSourceTag { tag, expected } => {
                quote! { LootCondition::DamageSourceTag { tag: #tag, expected: #expected } }
            }
            DynamicLootCondition::DamageSourceProperties(predicate) => {
                let predicate = self.predicate(predicate);
                quote! { LootCondition::DamageSourceProperties(#predicate) }
            }
            DynamicLootCondition::TimeCheck { value, period } => {
                let v = self.predicate(value);
                let period = period.map_or_else(|| quote! {None}, |p| quote! {Some(#p)});
                quote! { LootCondition::TimeCheck { value: #v, period: #period } }
            }
            DynamicLootCondition::ValueCheck { value, range } => {
                let val = number_tokens(*value);
                let r = self.predicate(range);
                quote! { LootCondition::ValueCheck { value: #val, range: #r } }
            }
            DynamicLootCondition::Reference(name) => {
                quote! { LootCondition::Reference(#name) }
            }
        }
    }

    fn functions(&mut self, functions: &[DynamicLootFunction]) -> TokenStream {
        let functions: Vec<_> = functions
            .iter()
            .map(|function| {
                let kind = match function.kind {
                    LootFunctionKind::SetCount { count, add } => {
                        let count = number_tokens(count);
                        quote! { LootFunctionKind::SetCount { count: #count, add: #add } }
                    }
                    LootFunctionKind::EnchantedCountIncrease {count, limit} => {
                        let count = number_tokens(count);
                        quote! {LootFunctionKind::EnchantedCountIncrease {count: #count, limit: #limit}}
                    }
                    LootFunctionKind::LimitCount {min, max} => {
                        let min = optional_number_tokens(min); let max = optional_number_tokens(max);
                        quote! {LootFunctionKind::LimitCount {min: #min, max: #max}}
                    }
                    LootFunctionKind::ExplosionDecay => quote! {LootFunctionKind::ExplosionDecay},
                    LootFunctionKind::ApplyBonus(formula) => {
                        let formula = bonus_tokens(formula);
                        quote! { LootFunctionKind::ApplyBonus(#formula) }
                    }
                    LootFunctionKind::EnchantWithLevels { levels, ref options } => {
                        let levels = number_tokens(levels);
                        let options = enchant_options_tokens(options);
                        quote! { LootFunctionKind::EnchantWithLevels { levels: #levels, options: #options } }
                    }
                    LootFunctionKind::EnchantRandomly { ref options, only_compatible } => {
                        let options = enchant_options_tokens(options);
                        quote! { LootFunctionKind::EnchantRandomly { options: #options, only_compatible: #only_compatible } }
                    }
                    LootFunctionKind::SetEnchantments { ref levels, add } => {
                        let levels = levels.iter().map(|(name, level)| {
                            let name = name.as_ref();
                            let level = number_tokens(*level);
                            quote! { (std::borrow::Cow::Borrowed(#name), #level) }
                        });
                        quote! { LootFunctionKind::SetEnchantments { levels: std::borrow::Cow::Borrowed(&[#(#levels),*]), add: #add } }
                    }
                    LootFunctionKind::ItemModifier(ref modifier) => {
                        let tokens = modifier_tokens(modifier);
                        quote! { LootFunctionKind::ItemModifier(#tokens) }
                    }
                    LootFunctionKind::SetItemName(ref name) => {
                        let name = name.as_ref();
                        quote! { LootFunctionKind::SetItemName(std::borrow::Cow::Borrowed(#name)) }
                    }
                    LootFunctionKind::ExplorationMap {
                        ref destination, ref decoration, zoom, search_radius, skip_existing_chunks,
                    } => {
                        let destination = registry_options_tokens(destination, quote! { LootRegistryOptions });
                        let decoration = decoration.as_ref();
                        quote! { LootFunctionKind::ExplorationMap {
                            destination: #destination,
                            decoration: std::borrow::Cow::Borrowed(#decoration),
                            zoom: #zoom,
                            search_radius: #search_radius,
                            skip_existing_chunks: #skip_existing_chunks,
                        } }
                    }
                    LootFunctionKind::DiscardIfNoMapId => quote! { LootFunctionKind::DiscardIfNoMapId },
                    LootFunctionKind::FurnaceSmelt => quote! { LootFunctionKind::FurnaceSmelt },
                    LootFunctionKind::SetStewEffect(ref effects) => {
                        let effects = effects.iter().map(|effect| {
                            let name = effect.effect.as_ref();
                            let duration = number_tokens(effect.duration);
                            quote! { LootStewEffect { effect: std::borrow::Cow::Borrowed(#name), duration: #duration } }
                        });
                        quote! { LootFunctionKind::SetStewEffect(std::borrow::Cow::Borrowed(&[#(#effects),*])) }
                    }
                };
                let condition = self.condition(&function.condition);
                let enchantment = function.enchantment.as_ref().map_or_else(|| quote! {None}, |name| quote! {Some(#name)});
                quote! { LootFunction { kind: #kind, enchantment: #enchantment, condition: #condition } }
            })
            .collect();
        quote! { &[#(#functions),*] }
    }

    fn entries(&mut self, entries: &[DynamicLootEntry]) -> TokenStream {
        let entries: Vec<_> = entries.iter().map(|entry| {
            let kind = match &entry.kind {
                DynamicLootEntryKind::Item(item) => quote! { LootEntryKind::Item(#item) },
                DynamicLootEntryKind::Dynamic(name) => quote! { LootEntryKind::Dynamic(#name) },
                DynamicLootEntryKind::Empty => quote! { LootEntryKind::Empty },
                DynamicLootEntryKind::Tag { name, expand } => quote! { LootEntryKind::Tag { name: #name, expand: #expand } },
                DynamicLootEntryKind::Table(key) => quote! { LootEntryKind::Table(#key) },
                DynamicLootEntryKind::InlineTable(table) => { let table = self.table(table); quote! { LootEntryKind::InlineTable(&#table) } }
                DynamicLootEntryKind::Group(children) => {let children = self.entries(children); quote! {LootEntryKind::Group(#children)}}
                DynamicLootEntryKind::Sequence(children) => {let children = self.entries(children); quote! {LootEntryKind::Sequence(#children)}}
                DynamicLootEntryKind::Alternatives(children) => { let children = self.entries(children); quote! { LootEntryKind::Alternatives(#children) } }
            };
            let weight = entry.weight;
            let quality = entry.quality;
            let condition = self.condition(&entry.condition);
            let functions = self.functions(&entry.functions);
            quote! { LootEntry { kind: #kind, weight: #weight, quality: #quality, condition: #condition, functions: #functions } }
        }).collect();
        quote! { &[#(#entries),*] }
    }

    fn pool(&mut self, pool: &DynamicLootPool) -> TokenStream {
        let entries = self.entries(&pool.entries);
        let rolls = number_tokens(pool.rolls);
        let bonus_rolls = number_tokens(pool.bonus_rolls);
        let condition = self.condition(&pool.condition);
        let functions = self.functions(&pool.functions);
        quote! { LootPool { entries: #entries, rolls: #rolls, bonus_rolls: #bonus_rolls, condition: #condition, functions: #functions } }
    }

    fn table(&mut self, table: &DynamicLootTable) -> TokenStream {
        let pools: Vec<_> = table.pools.iter().map(|pool| self.pool(pool)).collect();
        let functions = self.functions(&table.functions);
        quote! { LootTable { pools: &[#(#pools),*], functions: #functions } }
    }
}

fn collect_json_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            files.push(path);
        }
    }
}

fn collect_tables(base: &Path, dir: &Path, tables: &mut Vec<(String, DynamicLootTable)>) {
    for entry in fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", dir.display()))
        .flatten()
    {
        let path = entry.path();
        if path.is_dir() {
            collect_tables(base, &path, tables);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let key = path
                .strip_prefix(base)
                .unwrap()
                .with_extension("")
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let json = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
            let table = parse_loot_table_with_predicates(&json, &|name| {
                let name = name.strip_prefix("minecraft:").unwrap_or(name);
                let file = Path::new("../../assets/datapack/data/minecraft/predicate")
                    .join(format!("{name}.json"));
                serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
            })
            .unwrap_or_else(|| panic!("invalid loot table {}", path.display()));
            tables.push((key, table));
        }
    }
}

fn item_entry(name: &str, weight: i32, functions: Vec<DynamicLootFunction>) -> DynamicLootEntry {
    DynamicLootEntry {
        kind: DynamicLootEntryKind::Item(format!("minecraft:{name}")),
        weight,
        quality: 0,
        condition: DynamicLootCondition::None,
        functions,
    }
}

fn item_pool(
    name: &str,
    condition: DynamicLootCondition,
    functions: Vec<DynamicLootFunction>,
) -> DynamicLootPool {
    DynamicLootPool {
        entries: vec![item_entry(name, 1, functions)],
        condition,
        rolls: LootNumberProvider::Constant(1.0),
        bonus_rolls: LootNumberProvider::Constant(0.0),
        functions: Vec::new(),
    }
}

fn set_count(count: LootNumberProvider, condition: DynamicLootCondition) -> DynamicLootFunction {
    DynamicLootFunction {
        kind: LootFunctionKind::SetCount { count, add: false },
        condition,
        enchantment: None,
    }
}

// Only fill gaps in the original built-ins. A newer base pack supplies its
// own entries, and runtime datapacks still replace the complete table.
fn supplement_winter_chest(key: &str, table: &mut DynamicLootTable) {
    let item = match key {
        "chests/igloo_chest" => "minecraft:music_disc_flurry",
        "chests/ancient_city" => "minecraft:chiseled_soulshale",
        _ => return,
    };
    let is_item = |entry: &DynamicLootEntry, name: &str| matches!(&entry.kind, DynamicLootEntryKind::Item(id) if id == name);
    let [main, bonus] = table.pools.as_mut_slice() else {
        return;
    };
    if main
        .entries
        .iter()
        .chain(&bonus.entries)
        .any(|entry| is_item(entry, item))
    {
        return;
    }
    if key == "chests/igloo_chest" {
        // Java 26.4.1 and BDS 1.26.71.1 both roll the 30% disc pool after
        // the guaranteed golden apple, independently of the food rolls.
        if matches!(bonus.entries.as_slice(), [apple] if is_item(apple, "minecraft:golden_apple")) {
            table.pools.push(item_pool(
                "music_disc_flurry",
                DynamicLootCondition::RandomChance { chance: 0.3 },
                Vec::new(),
            ));
        }
    } else if let Some(index) = main.entries.windows(2).position(|pair| {
        is_item(&pair[0], "minecraft:iron_leggings") && is_item(&pair[1], "minecraft:echo_shard")
    }) {
        // Both editions assign weight 3. Keep Java's order for saved loot seeds.
        main.entries
            .insert(index + 1, item_entry("chiseled_soulshale", 3, Vec::new()));
    }
}

// The base datapack predates these blocks. Generate ordinary built-ins so
// world datapacks can override them through the same lookup as older drops.
fn winter_tables() -> impl Iterator<Item = (String, DynamicLootTable)> {
    use DynamicLootCondition as Condition;
    use LootNumberProvider as Count;

    let blocks = crate::content_update()
        .into_iter()
        .filter_map(|(name, data)| {
            data.legacy_block.as_ref()?;
            let pool = if name.ends_with("_slab") {
                let double = Condition::MatchBlock(serde_json::json!({
                    "blocks": format!("minecraft:{name}"), "state": {"type": "double"}
                }));
                item_pool(
                    &name,
                    Condition::None,
                    vec![
                        set_count(Count::Constant(2.0), double),
                        DynamicLootFunction {
                            kind: LootFunctionKind::ExplosionDecay,
                            condition: Condition::None,
                            enchantment: None,
                        },
                    ],
                )
            } else if name == "brittle_ice" {
                item_pool(&name, Condition::SilkTouch, Vec::new())
            } else {
                item_pool(&name, Condition::SurvivesExplosion, Vec::new())
            };
            Some((
                format!("blocks/{name}"),
                DynamicLootTable {
                    pools: vec![pool],
                    functions: Vec::new(),
                },
            ))
        });
    let pools = [("rotten_flesh", 2.0), ("ice_ball", 3.0)]
        .into_iter()
        .map(|(name, max)| {
            item_pool(
                name,
                Condition::None,
                vec![
                    set_count(Count::Uniform { min: 0.0, max }, Condition::None),
                    DynamicLootFunction {
                        kind: LootFunctionKind::EnchantedCountIncrease {
                            count: Count::Uniform { min: 0.0, max: 1.0 },
                            limit: 0,
                        },
                        enchantment: Some("minecraft:looting".to_owned()),
                        condition: Condition::None,
                    },
                ],
            )
        })
        .collect();
    blocks.chain(std::iter::once((
        "entities/frostbite".to_owned(),
        DynamicLootTable {
            pools,
            functions: Vec::new(),
        },
    )))
}

pub fn build() -> TokenStream {
    let base = Path::new("../../assets/datapack/data/minecraft/loot_table");
    let mut tables = Vec::new();
    collect_tables(base, base, &mut tables);
    for (key, table) in &mut tables {
        supplement_winter_chest(key, table);
    }
    tables.sort_by(|a, b| a.0.cmp(&b.0));
    // Prefer the base file when the datapack advances to a newer version.
    let additions: Vec<_> = winter_tables()
        .filter(|(key, _)| tables.binary_search_by(|(id, _)| id.cmp(key)).is_err())
        .collect();
    tables.extend(additions);
    let mut generator = Generator::default();
    let mut declarations = TokenStream::new();
    let mut lookup = Vec::new();
    for (key, table) in &tables {
        let name = format_ident!("{}", key.replace('/', "_").to_shouty_snake_case());
        let table = generator.table(table);
        declarations.extend(quote! { pub static #name: LootTable = #table; });
        lookup.push((format!("minecraft:{key}"), name.clone()));
        lookup.push((key.clone(), name));
    }
    lookup.sort_by(|a, b| a.0.cmp(&b.0));
    let rows: Vec<_> = lookup
        .iter()
        .map(|(key, name)| quote! { (#key, &#name) })
        .collect();
    let count = rows.len();
    let predicate_base = Path::new("../../assets/datapack/data/minecraft/predicate");
    let mut predicate_rows = Vec::new();
    let mut predicate_files = Vec::new();
    collect_json_files(predicate_base, &mut predicate_files);
    predicate_files.sort();
    for path in &predicate_files {
        let key = path
            .strip_prefix(predicate_base)
            .unwrap()
            .with_extension("")
            .to_string_lossy()
            .replace('\\', "/");
        let key = format!("minecraft:{key}");
        let value: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let value = json_tokens(&value);
        let name = format_ident!("LOOT_NAMED_PREDICATE_{}", predicate_rows.len());
        declarations.extend(quote! { static #name: std::sync::LazyLock<LootPredicateValue> = std::sync::LazyLock::new(|| #value); });
        predicate_rows.push(quote! { #key => Some(&#name), });
    }
    let predicates = generator.predicates;
    quote! {
        pub use sculith_util::loot_table::*;
        #predicates
        #declarations
        static LOOT_TABLES_BY_KEY: [(&str, &LootTable); #count] = [#(#rows),*];
        pub fn loot_table_names() -> impl Iterator<Item = &'static str> {
            LOOT_TABLES_BY_KEY.iter().map(|&(name, _)| name)
        }
        #[must_use]
        pub fn get_loot_table(key: &str) -> Option<&'static LootTable> {
            LOOT_TABLES_BY_KEY.binary_search_by_key(&key, |&(key, _)| key).ok().map(|index| LOOT_TABLES_BY_KEY[index].1)
        }
        #[must_use]
        pub fn get_loot_predicate(key: &str) -> Option<&'static LootPredicateValue> {
            match key { #(#predicate_rows)* _ => None }
        }
        #[must_use]
        pub fn get_chest_loot_table(key: &str) -> Option<&'static LootTable> { get_loot_table(key) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winter_chests_keep_existing_entries_and_seed_order() -> Result<(), &'static str> {
        let mut city = parse_loot_table_with_predicates(
            include_str!(
                "../../../assets/datapack/data/minecraft/loot_table/chests/ancient_city.json"
            ),
            &|_| None,
        )
        .ok_or("ancient city")?;
        supplement_winter_chest("chests/ancient_city", &mut city);
        let main = city.pools.first_mut().ok_or("city pool")?;
        assert_eq!(main.entries.iter().map(|e| e.weight).sum::<i32>(), 87);
        let soulshale = main.entries.get_mut(19).ok_or("soulshale")?;
        assert!(
            matches!(&soulshale.kind, DynamicLootEntryKind::Item(name) if name == "minecraft:chiseled_soulshale")
        );
        assert_eq!(soulshale.weight, 3);
        // If upstream already supplies this entry, preserve its own weight.
        soulshale.weight = 7;
        supplement_winter_chest("chests/ancient_city", &mut city);
        assert_eq!(city.pools[0].entries.len(), 28);
        assert_eq!(city.pools[0].entries[19].weight, 7);

        let mut igloo = parse_loot_table_with_predicates(
            include_str!(
                "../../../assets/datapack/data/minecraft/loot_table/chests/igloo_chest.json"
            ),
            &|_| None,
        )
        .ok_or("igloo")?;
        supplement_winter_chest("chests/igloo_chest", &mut igloo);
        supplement_winter_chest("chests/igloo_chest", &mut igloo);
        assert_eq!(igloo.pools.len(), 3);
        assert_eq!(
            igloo.pools[2].condition,
            DynamicLootCondition::RandomChance { chance: 0.3 }
        );
        Ok(())
    }

    #[test]
    fn item_name_is_emitted_as_a_borrowed_translation_key() {
        let emitted = Generator::default().functions(&[DynamicLootFunction {
            kind: LootFunctionKind::SetItemName("filled_map.bamboo_camp_map".into()),
            condition: DynamicLootCondition::None,
            enchantment: None,
        }]);
        let expected = quote! {
            &[LootFunction {
                kind: LootFunctionKind::SetItemName(std::borrow::Cow::Borrowed("filled_map.bamboo_camp_map")),
                enchantment: None,
                condition: LootCondition::None
            }]
        };
        assert_eq!(emitted.to_string(), expected.to_string());
    }

    #[test]
    fn shipwreck_map_emits_static_modifiers_in_order() -> Result<(), &'static str> {
        let table = parse_loot_table_with_predicates(
            include_str!(
                "../../../assets/datapack/data/minecraft/loot_table/chests/shipwreck_map.json"
            ),
            &|_| None,
        )
        .ok_or("shipwreck map table")?;
        let entry = table
            .pools
            .first()
            .and_then(|pool| pool.entries.first())
            .ok_or("map entry")?;
        let emitted = Generator::default().functions(&entry.functions);
        let expected = quote! {
            &[
                LootFunction {
                    kind: LootFunctionKind::ExplorationMap {
                        destination: LootRegistryOptions::Tag(std::borrow::Cow::Borrowed("minecraft:on_treasure_maps")),
                        decoration: std::borrow::Cow::Borrowed("minecraft:red_x"),
                        zoom: 1i8,
                        search_radius: 50i32,
                        skip_existing_chunks: false,
                    },
                    enchantment: None,
                    condition: LootCondition::None
                },
                LootFunction {
                    kind: LootFunctionKind::DiscardIfNoMapId,
                    enchantment: None,
                    condition: LootCondition::None
                }
            ]
        };
        assert_eq!(emitted.to_string(), expected.to_string());
        Ok(())
    }
}

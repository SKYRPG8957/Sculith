use serde_json::Value;

use super::{
    DynamicLootCondition as Condition, DynamicLootEntry as Entry,
    DynamicLootEntryKind as EntryKind, DynamicLootFunction as Function, DynamicLootPool as Pool,
    DynamicLootTable as Table, LootBonusFormula, LootEntityTarget, LootFunctionKind,
    LootItemModifier, LootNumberProvider, LootRegistryOptions, LootStewEffect,
};

const MAX_PREDICATE_DEPTH: usize = 128;

/// Parses loot tables while preserving composite entries and nested table references.
#[must_use]
pub fn parse_loot_table(json: &str) -> Option<Table> {
    parse_loot_table_with_predicates(json, &|_| None)
}

/// Parses a condition with a resolver for named predicate definitions.
#[must_use]
pub fn parse_condition_with_predicates(
    value: &Value,
    predicates: &impl Fn(&str) -> Option<Value>,
) -> Option<Condition> {
    Parser { predicates }.condition(value, 0)
}

/// Parses a condition without predicate resolution.
#[must_use]
pub fn parse_condition(value: &Value) -> Option<Condition> {
    parse_condition_with_predicates(value, &|_| None)
}

/// Parses a loot table with a resolver for named predicate definitions.
pub fn parse_loot_table_with_predicates(
    json: &str,
    predicates: &impl Fn(&str) -> Option<Value>,
) -> Option<Table> {
    Parser { predicates }.table(&serde_json::from_str::<Value>(json).ok()?)
}

struct Parser<'a, R> {
    predicates: &'a R,
}

fn kind(value: &Value) -> &str {
    let name = value
        .get("type")
        .or_else(|| value.get("condition"))
        .or_else(|| value.get("function"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    name.strip_prefix("minecraft:").unwrap_or(name)
}

fn many(value: &Value) -> &[Value] {
    value
        .as_array()
        .map_or_else(|| std::slice::from_ref(value), Vec::as_slice)
}

const MAX_OPTIONS: usize = 256;
const MAX_NAME_BYTES: usize = 256;

fn registry_options(function: &Value) -> Option<LootRegistryOptions> {
    function
        .get("options")
        .map_or(Some(LootRegistryOptions::All), registry_selector)
}

fn registry_selector(value: &Value) -> Option<LootRegistryOptions> {
    if let Some(tag) = value.as_str().and_then(|name| name.strip_prefix('#')) {
        return (!tag.is_empty() && tag.len() <= MAX_NAME_BYTES)
            .then(|| LootRegistryOptions::Tag(tag.to_owned().into()));
    }
    let options = many(value);
    if options.len() > MAX_OPTIONS {
        return None;
    }
    let names = options
        .iter()
        .map(|value| {
            let name = value.as_str()?;
            (!name.is_empty() && !name.starts_with('#') && name.len() <= MAX_NAME_BYTES)
                .then(|| std::borrow::Cow::Owned(name.to_owned()))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(LootRegistryOptions::Names(names.into()))
}

// Keep untrusted providers within the integer sampler's span and work limits.
fn bounded_provider(value: &Value, minimum: f64) -> Option<LootNumberProvider> {
    let levels = provider(value)?;
    let valid = match levels {
        LootNumberProvider::Constant(level) => (minimum..=65535.0).contains(&level),
        LootNumberProvider::Uniform { min, max } => min >= minimum && min <= max && max <= 65535.0,
        LootNumberProvider::Binomial { n, probability } => {
            (0..=4096).contains(&n) && (0.0..=1.0).contains(&probability)
        }
    };
    valid.then_some(levels)
}

fn set_enchantments(function: &Value) -> Option<LootFunctionKind> {
    let entries = function.get("enchantments")?.as_object()?;
    if entries.len() > MAX_OPTIONS {
        return None;
    }
    let levels = entries
        .iter()
        .map(|(name, value)| {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return None;
            }
            Some((
                std::borrow::Cow::Owned(name.clone()),
                bounded_provider(value, -65535.0)?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(LootFunctionKind::SetEnchantments {
        levels: levels.into(),
        add: function.get("add").map_or(Some(false), Value::as_bool)?,
    })
}

fn apply_bonus(function: &Value) -> Option<LootFunctionKind> {
    let formula = function.get("formula").and_then(Value::as_str)?;
    let parameters = function.get("parameters");
    let formula = match formula.trim_start_matches("minecraft:") {
        "ore_drops" => LootBonusFormula::OreDrops,
        "uniform_bonus_count" => LootBonusFormula::UniformBonusCount(
            parameters
                .and_then(|parameters| parameters.get("bonusMultiplier"))
                .and_then(number)
                .unwrap_or(1),
        ),
        "binomial_with_bonus_count" => LootBonusFormula::BinomialWithBonusCount {
            extra: parameters
                .and_then(|parameters| parameters.get("extra"))
                .and_then(number)
                .unwrap_or(0),
            probability: parameters
                .and_then(|parameters| parameters.get("probability"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32,
        },
        _ => return None,
    };
    Some(LootFunctionKind::ApplyBonus(formula))
}

fn resource(value: &Value) -> Option<std::borrow::Cow<'static, str>> {
    let name = value.as_str()?;
    (!name.is_empty() && name.len() <= MAX_NAME_BYTES).then(|| name.to_owned().into())
}

// ItemNameImpl stores one translation key. Dropping arguments, formatting or
// context from a richer component would change the displayed name.
fn set_item_name(function: &Value) -> Option<LootFunctionKind> {
    let fields = function.as_object()?;
    let name = fields.get("name")?.as_object()?;
    if fields.get("target")?.as_str()? != "item_name"
        || name.len() != 1
        || fields.contains_key("type") == fields.contains_key("function")
        || (fields.contains_key("condition") && fields.contains_key("conditions"))
        || !fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "function" | "target" | "name" | "condition" | "conditions"
            )
        })
    {
        return None;
    }
    let translation = resource(name.get("translate")?)?;
    Some(LootFunctionKind::SetItemName(translation))
}

fn exploration_map(function: &Value) -> Option<LootFunctionKind> {
    Some(LootFunctionKind::ExplorationMap {
        destination: registry_selector(function.get("destination")?)?,
        decoration: function
            .get("decoration")
            .map_or(Some("minecraft:mansion".into()), resource)?,
        zoom: function
            .get("zoom")
            .map_or(Some(2), |v| i8::try_from(v.as_i64()?).ok())?,
        search_radius: function
            .get("search_radius")
            .map_or(Some(50), |v| i32::try_from(v.as_i64()?).ok())?,
        skip_existing_chunks: function
            .get("skip_existing_chunks")
            .map_or(Some(true), Value::as_bool)?,
    })
}

// Specialize only this exact filtered modifier. Additional predicates, a
// success branch or a conditional discard all change its meaning.
fn map_id_guard(function: &Value) -> Option<LootFunctionKind> {
    let filter = function.get("item_filter")?.as_object()?;
    let predicates = filter.get("predicates")?.as_object()?;
    let map_id = predicates
        .get("minecraft:map_id")
        .or_else(|| predicates.get("map_id"))?
        .as_object()?;
    let failure = function.get("on_fail")?.as_object()?;
    let action = failure
        .get("type")
        .or_else(|| failure.get("function"))?
        .as_str()?;
    (filter.len() == 1
        && predicates.len() == 1
        && map_id.is_empty()
        && failure.len() == 1
        && matches!(action, "minecraft:discard" | "discard")
        && function.as_object()?.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "function" | "item_filter" | "on_fail" | "condition" | "conditions"
            )
        }))
    .then_some(LootFunctionKind::DiscardIfNoMapId)
}

fn item_modifier(function: &Value) -> Option<LootItemModifier> {
    Some(match kind(function) {
        "set_potion" => LootItemModifier::Potion(resource(function.get("id")?)?),
        "set_ominous_bottle_amplifier" => LootItemModifier::OminousBottleAmplifier(
            bounded_provider(function.get("amplifier")?, -65535.0)?,
        ),
        "set_damage" => LootItemModifier::Damage {
            remaining: bounded_provider(function.get("damage")?, -65535.0)?,
            add: function.get("add").map_or(Some(false), Value::as_bool)?,
        },
        "set_instrument" => {
            function.get("options")?;
            LootItemModifier::Instrument(registry_options(function)?)
        }
        "set_components" => {
            let components = function.get("components")?;
            let trim = components
                .get("minecraft:trim")
                .or_else(|| components.get("trim"))?;
            LootItemModifier::Trim {
                material: resource(trim.get("material")?)?,
                pattern: resource(trim.get("pattern")?)?,
            }
        }
        _ => return None,
    })
}

fn function_kind(function: &Value) -> Option<LootFunctionKind> {
    Some(match kind(function) {
        "set_name" => set_item_name(function)?,
        "exploration_map" => exploration_map(function)?,
        "filtered" => map_id_guard(function)?,
        "set_count" => {
            let count = provider(function.get("count")?)?;
            LootFunctionKind::SetCount {
                count,
                add: function
                    .get("add")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }
        }
        "enchant_with_levels" => LootFunctionKind::EnchantWithLevels {
            levels: bounded_provider(function.get("levels")?, 0.0)?,
            options: registry_options(function)?,
        },
        "enchant_randomly" => LootFunctionKind::EnchantRandomly {
            options: registry_options(function)?,
            only_compatible: function
                .get("only_compatible")
                .map_or(Some(true), Value::as_bool)?,
        },
        "set_enchantments" => set_enchantments(function)?,
        "furnace_smelt" => LootFunctionKind::FurnaceSmelt,
        "apply_bonus" => apply_bonus(function)?,
        "enchanted_count_increase" | "looting_enchant" => {
            LootFunctionKind::EnchantedCountIncrease {
                count: provider(function.get("count")?)?,
                limit: function.get("limit").and_then(number).unwrap_or(0),
            }
        }
        "limit_count" => {
            let limit = function.get("limit")?;
            let (min, max) = if let Some(value) = scalar(limit) {
                (
                    Some(LootNumberProvider::Constant(value)),
                    Some(LootNumberProvider::Constant(value)),
                )
            } else {
                (
                    match limit.get("min") {
                        Some(value) => Some(provider(value)?),
                        None => None,
                    },
                    match limit.get("max") {
                        Some(value) => Some(provider(value)?),
                        None => None,
                    },
                )
            };
            LootFunctionKind::LimitCount { min, max }
        }
        "explosion_decay" => LootFunctionKind::ExplosionDecay,
        "set_stew_effect" => LootFunctionKind::SetStewEffect(stew_effects(function)?.into()),
        _ => LootFunctionKind::ItemModifier(item_modifier(function)?),
    })
}

fn stew_effects(function: &Value) -> Option<Vec<LootStewEffect>> {
    function
        .get("effects")
        .map_or(&[][..], many)
        .iter()
        .map(|effect| {
            Some(LootStewEffect {
                effect: effect.get("type")?.as_str()?.to_owned().into(),
                duration: provider(effect.get("duration")?)?,
            })
        })
        .collect()
}

fn all(conditions: Vec<Condition>) -> Condition {
    match conditions.len() {
        0 => Condition::None,
        1 => conditions.into_iter().next().unwrap_or_default(),
        _ => Condition::AllOf(conditions),
    }
}

fn number(value: &Value) -> Option<i32> {
    value.as_f64().map(|number| number as i32)
}

fn scalar(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.get("value").and_then(Value::as_f64))
}

fn provider(value: &Value) -> Option<LootNumberProvider> {
    if let Some(value) = scalar(value) {
        return Some(LootNumberProvider::Constant(value));
    }
    match kind(value) {
        "uniform" | "" => Some(LootNumberProvider::Uniform {
            min: scalar(value.get("min")?)?,
            max: scalar(value.get("max")?)?,
        }),
        "binomial" => Some(LootNumberProvider::Binomial {
            n: number(value.get("n")?)?,
            probability: scalar(value.get("p")?)? as f32,
        }),
        _ => None,
    }
}

impl<R: Fn(&str) -> Option<Value>> Parser<'_, R> {
    fn table(&self, value: &Value) -> Option<Table> {
        value.as_object()?;
        let pools = match value.get("pools") {
            Some(pools) => pools
                .as_array()?
                .iter()
                .map(|pool| self.pool(pool))
                .collect::<Option<_>>()?,
            None => Vec::new(),
        };
        Some(Table {
            pools,
            functions: self.functions(value),
        })
    }

    fn pool(&self, value: &Value) -> Option<Pool> {
        let entries = value
            .get("entries")
            .and_then(Value::as_array)?
            .iter()
            .map(|entry| self.entry(entry))
            .collect::<Option<_>>()?;
        let rolls = value
            .get("rolls")
            .map_or(Some(LootNumberProvider::Constant(1.0)), provider)?;
        let bonus_rolls = value
            .get("bonus_rolls")
            .map_or(Some(LootNumberProvider::Constant(0.0)), provider)?;
        Some(Pool {
            entries,
            rolls,
            bonus_rolls,
            condition: self.conditions(value),
            functions: self.functions(value),
        })
    }

    fn entry(&self, value: &Value) -> Option<Entry> {
        let children = || -> Option<Vec<Entry>> {
            match value.get("children") {
                Some(children) => children
                    .as_array()?
                    .iter()
                    .map(|child| self.entry(child))
                    .collect(),
                None => Some(Vec::new()),
            }
        };
        let kind = match kind(value) {
            "item" => EntryKind::Item(value.get("name")?.as_str()?.to_owned()),
            "dynamic" => EntryKind::Dynamic(value.get("name")?.as_str()?.to_owned()),
            "empty" => EntryKind::Empty,
            "alternatives" => EntryKind::Alternatives(children()?),
            "group" => EntryKind::Group(children()?),
            "sequence" => EntryKind::Sequence(children()?),
            "tag" => EntryKind::Tag {
                name: value
                    .get("items")
                    .or_else(|| value.get("name"))?
                    .as_str()?
                    .to_owned(),
                expand: value
                    .get("expand")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            "loot_table" => {
                let table = value.get("value").or_else(|| value.get("name"))?;
                if let Some(name) = table.as_str() {
                    EntryKind::Table(name.to_owned())
                } else {
                    EntryKind::InlineTable(Box::new(self.table(table)?))
                }
            }
            _ => return None,
        };
        Some(Entry {
            kind,
            weight: value
                .get("weight")
                .and_then(Value::as_i64)
                .and_then(|weight| i32::try_from(weight).ok())
                .unwrap_or(1),
            quality: value
                .get("quality")
                .and_then(Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .unwrap_or(0),
            condition: self.conditions(value),
            functions: self.functions(value),
        })
    }

    fn conditions(&self, value: &Value) -> Condition {
        value
            .get("condition")
            .or_else(|| value.get("conditions"))
            .map_or(Condition::None, |value| {
                self.condition(value, 0).unwrap_or(Condition::Never)
            })
    }

    #[allow(clippy::too_many_lines)]
    fn condition(&self, value: &Value, depth: usize) -> Option<Condition> {
        if depth >= MAX_PREDICATE_DEPTH {
            return None;
        }
        if let Some(key) = value.as_str() {
            return (self.predicates)(key).and_then(|value| self.condition(&value, depth + 1));
        }
        if let Some(conditions) = value.as_array() {
            return Some(all(conditions
                .iter()
                .map(|condition| self.condition(condition, depth + 1))
                .collect::<Option<_>>()?));
        }
        Some(match kind(value) {
            "survives_explosion" => Condition::SurvivesExplosion,
            "killed_by_player" => Condition::KilledByPlayer,
            "random_chance" => Condition::RandomChance {
                chance: value.get("chance").and_then(Value::as_f64).unwrap_or(0.0) as f32,
            },
            "random_chance_with_enchanted_bonus" => {
                let unenchanted_chance = value
                    .get("unenchanted_chance")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let chance = value.get("enchanted_chance");
                let enchanted_chance_base = chance
                    .and_then(|chance| {
                        chance
                            .as_f64()
                            .or_else(|| chance.get("base").and_then(Value::as_f64))
                    })
                    .map_or(unenchanted_chance, |number| number as f32);
                let enchanted_chance_per_level_above_first = chance
                    .and_then(|chance| chance.get("per_level_above_first"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    as f32;
                Condition::RandomChanceWithEnchantedBonus {
                    enchantment: value
                        .get("enchantment")
                        .and_then(Value::as_str)
                        .unwrap_or("minecraft:looting")
                        .to_owned(),
                    unenchanted_chance,
                    enchanted_chance_base,
                    enchanted_chance_per_level_above_first,
                }
            }
            "random_chance_with_looting" => {
                let chance = value.get("chance").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                let looting_multiplier = value
                    .get("looting_multiplier")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                Condition::RandomChanceWithLooting {
                    chance,
                    looting_multiplier,
                }
            }
            "table_bonus" => Condition::TableBonus {
                enchantment: value
                    .get("enchantment")
                    .and_then(Value::as_str)
                    .unwrap_or("minecraft:fortune")
                    .to_owned(),
                chances: value
                    .get("chances")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_f64)
                            .map(|value| value as f32)
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            "all_of" => all(value
                .get("terms")?
                .as_array()?
                .iter()
                .map(|term| self.condition(term, depth + 1))
                .collect::<Option<_>>()?),
            "any_of" => Condition::AnyOf(
                value
                    .get("terms")?
                    .as_array()?
                    .iter()
                    .map(|term| self.condition(term, depth + 1))
                    .collect::<Option<_>>()?,
            ),
            "inverted" => {
                Condition::Inverted(Box::new(self.condition(value.get("term")?, depth + 1)?))
            }
            "entity_properties" => Self::entity_properties(value)?,
            "damage_source_properties" => Self::damage_source_properties(value),
            "location_check" => Self::location_check(value)?,
            "match_block" | "block_state_property" => {
                Condition::MatchBlock(value.get("predicate").unwrap_or(value).clone())
            }
            "match_tool" => Condition::MatchTool(
                value
                    .get("predicate")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            ),
            "weather_check" => Condition::WeatherCheck {
                raining: value.get("raining").and_then(Value::as_bool),
                thundering: value.get("thundering").and_then(Value::as_bool),
            },
            "time_check" => {
                let period = value.get("period").and_then(Value::as_u64);
                let value = value.get("value").cloned().unwrap_or(Value::Null);
                Condition::TimeCheck { value, period }
            }
            "value_check" => {
                let val = value.get("value").and_then(provider)?;
                let range = value.get("range").cloned().unwrap_or(Value::Null);
                Condition::ValueCheck { value: val, range }
            }
            "reference" => {
                let name = value.get("name").and_then(Value::as_str)?;
                (self.predicates)(name)
                    .and_then(|value| self.condition(&value, depth + 1))
                    .unwrap_or_else(|| Condition::Reference(name.to_owned()))
            }
            _ => return None,
        })
    }

    fn location_check(value: &Value) -> Option<Condition> {
        let offset = |key| {
            value.get(key).map_or(Some(0), |value| {
                value.as_i64().and_then(|value| i32::try_from(value).ok())
            })
        };
        Some(Condition::LocationCheck {
            offset: [offset("offsetX")?, offset("offsetY")?, offset("offsetZ")?],
            predicate: value
                .get("predicate")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        })
    }

    fn entity_properties(value: &Value) -> Option<Condition> {
        let target = match value.get("entity").and_then(Value::as_str) {
            Some("this") => LootEntityTarget::This,
            Some("attacker" | "killer") => LootEntityTarget::Attacker,
            Some("direct_attacker" | "direct_killer") => LootEntityTarget::DirectAttacker,
            _ => return None,
        };
        let mut predicate = value.get("predicate")?.as_object()?.clone();
        let mut conditions = Vec::new();
        if target == LootEntityTarget::This {
            for key in ["minecraft:flags", "flags"] {
                if let Some(flags) = predicate.get_mut(key).and_then(Value::as_object_mut)
                    && flags.get("is_on_fire").and_then(Value::as_bool) == Some(true)
                {
                    conditions.push(Condition::EntityOnFire);
                    flags.remove("is_on_fire");
                    if flags.is_empty() {
                        predicate.remove(key);
                    }
                }
            }
        }
        if target == LootEntityTarget::DirectAttacker {
            for key in ["minecraft:equipment", "equipment"] {
                if let Some(tag) = predicate
                    .get(key)
                    .and_then(|equipment| {
                        equipment
                            .pointer("/mainhand/predicates/minecraft:enchantments/0/enchantments")
                    })
                    .and_then(Value::as_str)
                    .and_then(|tag| tag.strip_prefix('#'))
                {
                    conditions.push(Condition::DirectAttackerWeaponEnchantment(tag.to_owned()));
                    predicate.remove(key);
                }
            }
        }
        if !predicate.is_empty() || conditions.is_empty() {
            conditions.push(Condition::EntityProperties {
                target,
                predicate: Value::Object(predicate),
            });
        }
        Some(all(conditions))
    }

    fn damage_source_properties(value: &Value) -> Condition {
        let Some(predicate) = value.get("predicate") else {
            return Condition::Never;
        };
        let mut conditions = Vec::new();
        for (field, target) in [
            ("source_entity", LootEntityTarget::Attacker),
            ("direct_entity", LootEntityTarget::DirectAttacker),
        ] {
            if let Some(predicate) = predicate.get(field) {
                conditions.push(Condition::EntityProperties {
                    target,
                    predicate: predicate.clone(),
                });
            }
        }
        if let Some(tags) = predicate.get("tags").and_then(Value::as_array) {
            for tag in tags {
                if let Some(name) = tag.get("id").and_then(Value::as_str) {
                    conditions.push(Condition::DamageSourceTag {
                        tag: name.trim_start_matches('#').to_owned(),
                        expected: tag.get("expected").and_then(Value::as_bool).unwrap_or(true),
                    });
                }
            }
        }
        for (flag, tag_name) in [
            ("is_projectile", "minecraft:is_projectile"),
            ("is_explosion", "minecraft:is_explosion"),
            ("is_fire", "minecraft:is_fire"),
            ("is_lightning", "minecraft:is_lightning"),
            ("is_fall", "minecraft:is_fall"),
        ] {
            if let Some(expected) = predicate.get(flag).and_then(Value::as_bool) {
                conditions.push(Condition::DamageSourceTag {
                    tag: tag_name.to_owned(),
                    expected,
                });
            }
        }
        all(conditions)
    }

    fn functions(&self, value: &Value) -> Vec<Function> {
        let Some(functions) = value.get("modifier").or_else(|| value.get("functions")) else {
            return Vec::new();
        };
        many(functions)
            .iter()
            .filter_map(|function| {
                let kind = function_kind(function)?;
                let enchantment = function
                    .get("enchantment")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| match kind {
                        LootFunctionKind::ApplyBonus(_) => Some("minecraft:fortune".to_owned()),
                        LootFunctionKind::EnchantedCountIncrease { .. } => {
                            Some("minecraft:looting".to_owned())
                        }
                        _ => None,
                    });
                Some(Function {
                    kind,
                    enchantment,
                    condition: self.conditions(function),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_camp_map_keeps_its_destination_name_before_the_map_guard() -> Result<(), &'static str> {
        let source = include_str!(
            "../../../../assets/datapack/data/minecraft/loot_table/chests/abandoned_camp_common_chest.json"
        );
        let table = parse_loot_table(source).ok_or("camp loot table")?;
        let entries = &table.pools.last().ok_or("camp map pool")?.entries;
        let expected = [
            ("bamboo_jungle", "bamboo"),
            ("cherry_grove", "cherry_grove"),
            ("birch_forest", "birch_forest"),
            ("dappled_forest", "dappled_forest"),
            ("flower_forest", "flower_forest"),
            ("pale_garden", "pale_garden"),
            ("swamp", "swamp"),
            ("windswept_forest", "windswept_forest"),
        ];
        assert_eq!(entries.len(), expected.len());
        for (entry, (biome, label)) in entries.iter().zip(expected) {
            let [name, map, guard] = entry.functions.as_slice() else {
                return Err("expected name, explorer map and guard");
            };
            assert_eq!(
                name.kind,
                LootFunctionKind::SetItemName(format!("filled_map.{label}_camp_map").into())
            );
            let LootFunctionKind::ExplorationMap {
                destination,
                decoration,
                ..
            } = &map.kind
            else {
                return Err("expected map after name");
            };
            assert_eq!(
                *destination,
                LootRegistryOptions::Tag(format!("minecraft:on_abandoned_camp_{biome}").into())
            );
            assert_eq!(decoration.as_ref(), "minecraft:abandoned_camp");
            assert_eq!(guard.kind, LootFunctionKind::DiscardIfNoMapId);
        }
        Ok(())
    }

    #[test]
    fn set_name_accepts_only_a_bounded_item_name_translation() {
        let rename = json!({
            "type": "minecraft:set_name",
            "target": "item_name",
            "name": {"translate": "filled_map.bamboo_camp_map"}
        });
        assert_eq!(
            function_kind(&rename),
            Some(LootFunctionKind::SetItemName(
                "filled_map.bamboo_camp_map".into()
            ))
        );
        for (field, value) in [
            ("target", json!("custom_name")),
            ("name", json!("literal")),
            ("name", json!({"text": "literal"})),
            ("name", json!({"translate": ""})),
            ("name", json!({"translate": 42})),
            ("name", json!({"translate": "x".repeat(MAX_NAME_BYTES + 1)})),
            ("name", json!({"translate": "camp", "with": ["extra"]})),
            ("name", json!({"translate": "camp", "color": "green"})),
            ("name", json!({"translate": "camp", "fallback": "other"})),
            ("entity", json!("this")),
            ("function", json!("minecraft:set_name")),
        ] {
            let mut other = rename.clone();
            other[field] = value;
            assert_eq!(function_kind(&other), None, "{other}");
        }
        assert_eq!(
            function_kind(&json!({"type":"minecraft:set_name","name":{"translate":"camp"}})),
            None
        );
    }

    #[test]
    fn shipwreck_map_keeps_the_destination_and_discard_order() -> Result<(), &'static str> {
        let table = parse_loot_table(include_str!(
            "../../../../assets/datapack/data/minecraft/loot_table/chests/shipwreck_map.json"
        ))
        .ok_or("shipwreck map table")?;
        let entry = table
            .pools
            .first()
            .and_then(|pool| pool.entries.first())
            .ok_or("map entry")?;
        let [map, guard] = entry.functions.as_slice() else {
            return Err("expected map creation followed by a map-ID check");
        };
        assert_eq!(
            map.kind,
            LootFunctionKind::ExplorationMap {
                destination: LootRegistryOptions::Tag("minecraft:on_treasure_maps".into()),
                decoration: "minecraft:red_x".into(),
                zoom: 1,
                search_radius: 50,
                skip_existing_chunks: false,
            }
        );
        assert_eq!(guard.kind, LootFunctionKind::DiscardIfNoMapId);
        Ok(())
    }

    #[test]
    fn exploration_map_requires_a_destination_and_preserves_defaults() {
        let mut map = json!({"type": "minecraft:exploration_map"});
        assert_eq!(function_kind(&map), None);
        map["destination"] = json!("#minecraft:on_woodland_mansion_maps");
        assert_eq!(
            function_kind(&map),
            Some(LootFunctionKind::ExplorationMap {
                destination: LootRegistryOptions::Tag("minecraft:on_woodland_mansion_maps".into()),
                decoration: "minecraft:mansion".into(),
                zoom: 2,
                search_radius: 50,
                skip_existing_chunks: true,
            })
        );
        map["destination"] = json!(["minecraft:buried_treasure"]);
        map["search_radius"] = json!(7);
        assert!(matches!(
            function_kind(&map),
            Some(LootFunctionKind::ExplorationMap {
                destination: LootRegistryOptions::Names(names),
                search_radius: 7,
                ..
            }) if names.len() == 1 && names[0] == "minecraft:buried_treasure"
        ));
        map["search_radius"] = json!(4_294_967_296i64);
        assert_eq!(function_kind(&map), None);
    }

    #[test]
    fn unrelated_filters_must_not_discard_items() {
        let guard = json!({
            "type": "minecraft:filtered",
            "item_filter": {"predicates": {"minecraft:map_id": {}}},
            "on_fail": {"type": "minecraft:discard"}
        });
        assert_eq!(
            function_kind(&guard),
            Some(LootFunctionKind::DiscardIfNoMapId)
        );
        for (field, value) in [
            (
                "on_pass",
                json!({"type": "minecraft:set_count", "count": 2}),
            ),
            ("on_fail", json!({"type": "minecraft:furnace_smelt"})),
            (
                "on_fail",
                json!({"type": "minecraft:discard", "condition": {}}),
            ),
            ("item_filter", json!({"predicates": {"other:map_id": {}}})),
            (
                "item_filter",
                json!({"predicates": {"minecraft:map_id": {"id": 3}}}),
            ),
            (
                "item_filter",
                json!({"predicates": {"minecraft:map_id": {}, "other:test": {}}}),
            ),
            (
                "item_filter",
                json!({"predicates": {"minecraft:map_id": {}}, "count": 1}),
            ),
        ] {
            let mut other = guard.clone();
            other[field] = value;
            assert_eq!(function_kind(&other), None, "{other}");
        }
    }
}

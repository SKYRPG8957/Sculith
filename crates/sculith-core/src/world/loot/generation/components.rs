use super::{Generator, ItemStack, RandomImpl};
use sculith_data::{
    data_component_impl::{
        InstrumentImpl, OminousBottleAmplifierImpl, PotionContentsImpl, TrimImpl,
    },
    instrument::Instrument,
    potion::Potion,
    tag::{self, RegistryKey},
    trim_material::TrimMaterial,
    trim_pattern::TrimPattern,
};
use sculith_util::loot_table::{LootItemModifier, LootRegistryOptions};

fn apply_potion(item: &mut ItemStack, name: &str) {
    let Some(potion) = Potion::from_name(name.strip_prefix("minecraft:").unwrap_or(name)) else {
        return;
    };
    let mut contents = item
        .get_data_component::<PotionContentsImpl>()
        .cloned()
        .unwrap_or(PotionContentsImpl {
            potion_id: None,
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: None,
        });
    contents.potion_id = Some(i32::from(potion.id));
    item.set_data_component(contents);
}

impl Generator<'_, '_> {
    fn instrument(&mut self, options: &LootRegistryOptions) -> Option<Instrument> {
        let choices: Vec<Instrument> = match options {
            LootRegistryOptions::All => Instrument::all().to_vec(),
            LootRegistryOptions::Tag(name) => {
                let id = if name.contains(':') {
                    std::borrow::Cow::Borrowed(name.as_ref())
                } else {
                    std::borrow::Cow::Owned(format!("minecraft:{name}"))
                };
                tag::get_tag_values(RegistryKey::Instrument, &id)?
                    .iter()
                    .filter_map(|name| Instrument::from_name(name))
                    .collect()
            }
            LootRegistryOptions::Names(names) => names
                .iter()
                .filter_map(|id| Instrument::from_name(id))
                .collect(),
        };
        if choices.is_empty() {
            return None;
        }
        let index = self.rng.next_bounded_i32(choices.len() as i32) as usize;
        choices.get(index).copied()
    }

    pub(super) fn apply_modifier(&mut self, item: &mut ItemStack, modifier: &LootItemModifier) {
        match modifier {
            LootItemModifier::Potion(name) => apply_potion(item, name),
            LootItemModifier::Damage { remaining, add } => {
                let Some(max) = item.get_max_damage().filter(|max| *max > 0) else {
                    return;
                };
                // The table specifies the fraction of durability left. Only
                // the item's stored damage counts in the opposite direction.
                let current = if *add {
                    1.0 - item.get_damage() as f32 / max as f32
                } else {
                    0.0
                };
                let fraction = (current + self.number_float(*remaining)).clamp(0.0, 1.0);
                item.set_damage(((1.0 - fraction) * max as f32).floor() as i32);
            }
            LootItemModifier::OminousBottleAmplifier(value) => {
                item.set_data_component(OminousBottleAmplifierImpl {
                    amplifier: self.number_int(*value).clamp(0, 4),
                });
            }
            LootItemModifier::Instrument(options) => {
                if let Some(instrument) = self.instrument(options) {
                    item.set_data_component(InstrumentImpl {
                        instrument: instrument.asset_id().into(),
                    });
                }
            }
            LootItemModifier::Trim { material, pattern } => {
                if let (Some(material), Some(pattern)) = (
                    TrimMaterial::from_name(material),
                    TrimPattern::from_name(pattern),
                ) {
                    item.set_data_component(TrimImpl::new(material, pattern));
                }
            }
        }
    }
}

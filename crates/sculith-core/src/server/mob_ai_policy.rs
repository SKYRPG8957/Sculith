use std::{collections::BTreeMap, io};

use sculith_config::MobAiConfig;
use sculith_data::entity::EntityType;

/// Validated once before starting listeners. Mob ticks use a cached flag instead.
pub(crate) struct MobAiPolicy {
    enabled: bool,
    disabled_types: Vec<bool>,
}

impl MobAiPolicy {
    pub(super) fn compile(input: &MobAiConfig) -> io::Result<Self> {
        let mut overrides = BTreeMap::new();
        for (name, &enabled) in &input.entity_types {
            let kind = EntityType::from_name(name)
                .filter(|kind| kind.mob)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unknown vanilla mob AI setting {name:?}"),
                    )
                })?;
            if let Some(previous) = overrides.insert(usize::from(kind.id), enabled)
                && previous != enabled
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("conflicting vanilla mob AI aliases for {name:?}"),
                ));
            }
        }
        let mut disabled_types = Vec::new();
        for (id, enabled) in overrides {
            if !enabled {
                disabled_types.resize(id + 1, false);
                disabled_types[id] = true;
            }
        }
        Ok(Self {
            enabled: input.enabled,
            disabled_types,
        })
    }

    pub(crate) fn disables(&self, kind: &EntityType) -> bool {
        !self.enabled
            || self
                .disabled_types
                .get(usize::from(kind.id))
                .copied()
                .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_type_does_not_disable_its_variants_and_global_off_wins() -> io::Result<()> {
        let mut config = MobAiConfig::default();
        config.entity_types.insert("zombie".into(), false);
        let policy = MobAiPolicy::compile(&config)?;
        assert!(policy.disables(&EntityType::ZOMBIE));
        assert!(!policy.disables(&EntityType::HUSK));
        config.enabled = false;
        config.entity_types.insert("zombie".into(), true);
        assert!(MobAiPolicy::compile(&config)?.disables(&EntityType::ZOMBIE));
        config.entity_types.insert("zombei".into(), false);
        assert!(MobAiPolicy::compile(&config).is_err());
        Ok(())
    }
}

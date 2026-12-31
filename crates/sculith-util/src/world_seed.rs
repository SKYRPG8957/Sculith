use crate::{
    math::java_string_hash,
    random::{RandomImpl, get_seed, legacy_rand::LegacyRand},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Represents a world generation seed.
///
/// The seed is stored as a `u64` but follows Java-style behaviour:
/// - Numeric strings are parsed as `i64` and then cast.
/// - Non-numeric strings are hashed using the Java string hash algorithm.
/// - Empty or whitespace-only input generates a random seed.
///
/// This allows compatibility with typical Minecraft-style seed inputs.
#[derive(Clone, Copy)]
pub struct Seed(pub u64);

impl From<&str> for Seed {
    fn from(value: &str) -> Self {
        let trimmed = value.trim();
        let value = (!trimmed.is_empty()).then(|| {
            let i64_value = trimmed
                .parse::<i64>()
                .unwrap_or_else(|_| i64::from(java_string_hash(trimmed)));
            i64_value as u64
        });

        Self(value.unwrap_or_else(|| LegacyRand::from_seed(get_seed()).next_i64() as u64))
    }
}

impl fmt::Display for Seed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The config parser accepts signed Java longs. An unsigned decimal
        // above i64::MAX would be hashed as a world name on the next start.
        fmt::Display::fmt(&(self.0 as i64), f)
    }
}

impl Serialize for Seed {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Seed {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from(raw.as_str()))
    }
}

//! Java `SpawnData.custom_spawn_rules`. Omitting the compound uses the mob's
//! normal placement rules. An explicit empty compound allows any light level.
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::position::BlockPos;

use crate::world::World;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LightRange {
    low: u8,
    high: u8,
}

impl LightRange {
    const ANY: Self = Self { low: 0, high: 15 };

    fn read(tag: Option<&NbtTag>) -> Option<Self> {
        let Some(tag) = tag else {
            return Some(Self::ANY);
        };
        let (low, high) = match tag {
            NbtTag::Int(n) => (*n, *n),
            NbtTag::Compound(bounds) => (
                bounds.get_int("min_inclusive")?,
                bounds.get_int("max_inclusive")?,
            ),
            NbtTag::List(values) => {
                let [low, high] = values.as_slice() else {
                    return None;
                };
                (low.extract_int()?, high.extract_int()?)
            }
            NbtTag::IntArray(values) => {
                let &[low, high] = values.as_slice() else {
                    return None;
                };
                (low, high)
            }
            _ => return None,
        };
        if low < 0 || low > high || high > 15 {
            return None;
        }
        Some(Self {
            low: u8::try_from(low).ok()?,
            high: u8::try_from(high).ok()?,
        })
    }

    fn write(self, data: &mut NbtCompound, name: &'static str) {
        if self.low == self.high {
            data.put_int(name, self.low.into());
        } else if self != Self::ANY {
            data.put_list(
                name,
                vec![NbtTag::Int(self.low.into()), NbtTag::Int(self.high.into())],
            );
        }
    }

    fn allows(self, value: u8) -> bool {
        (self.low..=self.high).contains(&value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SpawnLighting {
    block: LightRange,
    sky: LightRange,
}

impl SpawnLighting {
    pub(super) fn read(data: &NbtCompound) -> Result<Option<Self>, ()> {
        let Some(raw) = data.get("custom_spawn_rules") else {
            return Ok(None);
        };
        let raw = raw.extract_compound().ok_or(())?;
        Ok(Some(Self {
            block: LightRange::read(raw.get("block_light_limit")).ok_or(())?,
            sky: LightRange::read(raw.get("sky_light_limit")).ok_or(())?,
        }))
    }

    pub(super) fn write(self, data: &mut NbtCompound) {
        let mut rules = NbtCompound::new();
        self.block.write(&mut rules, "block_light_limit");
        self.sky.write(&mut rules, "sky_light_limit");
        data.put_compound("custom_spawn_rules", rules);
    }

    pub(super) fn allows(self, world: &World, pos: &BlockPos) -> bool {
        // Sky light here is the stored sky channel, unaffected by the hour.
        (self.sky == LightRange::ANY || self.sky.allows(world.get_sky_light_level(pos)))
            && (self.block == LightRange::ANY
                || world
                    .get_block_light_level(pos)
                    .is_some_and(|value| self.block.allows(value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_limits_accept_only_closed_ranges_within_the_light_channels() -> Result<(), &'static str>
    {
        let mut compound = NbtCompound::new();
        compound.put_int("min_inclusive", 3);
        compound.put_int("max_inclusive", 10);
        for value in [
            NbtTag::Compound(compound),
            NbtTag::List(vec![NbtTag::Int(3), NbtTag::Int(10)]),
            NbtTag::IntArray(vec![3, 10]),
        ] {
            let range = LightRange::read(Some(&value)).ok_or("invalid range")?;
            for light in 0..=15 {
                assert_eq!(range.allows(light), (3..=10).contains(&light));
            }
        }
        for value in [
            NbtTag::Int(-1),
            NbtTag::Int(16),
            NbtTag::IntArray(vec![12, 11]),
            NbtTag::List(vec![NbtTag::Int(5)]),
            NbtTag::Compound(NbtCompound::new()),
        ] {
            assert_eq!(LightRange::read(Some(&value)), None);
        }
        Ok(())
    }

    #[test]
    fn an_empty_override_survives_a_save_without_becoming_normal_placement()
    -> Result<(), &'static str> {
        let mut input = NbtCompound::new();
        assert_eq!(SpawnLighting::read(&input), Ok(None));
        input.put_compound("custom_spawn_rules", NbtCompound::new());
        let rules = SpawnLighting::read(&input)
            .map_err(|()| "invalid rules")?
            .ok_or("lost override")?;
        let mut output = NbtCompound::new();
        rules.write(&mut output);
        assert_eq!(SpawnLighting::read(&output), Ok(Some(rules)));
        Ok(())
    }
}

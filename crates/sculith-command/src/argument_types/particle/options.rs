use sculith_data::{Block, BlockStateId, item_stack::ItemStack, particle::Particle};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::math::{position::BlockPos, vector3::Vector3};

/// Registry-backed options stay in the shared palette until the viewer is known.
#[derive(Clone)]
pub struct ParticleInput {
    pub kind: Particle,
    pub bedrock_name: Option<&'static str>,
    pub options: ParticleOptions,
}

#[derive(Clone)]
pub enum ParticleOptions {
    Plain,
    Block(BlockStateId),
    Item(Box<ItemStack>),
    Color(i32),
    Dust {
        from: i32,
        to: Option<i32>,
        scale: f32,
    },
    Scalar(f32),
    Spell {
        color: i32,
        power: f32,
    },
    Delay(i32),
    Geyser {
        water: i32,
        impulse: Option<f32>,
    },
    Trail {
        target: Vector3<f64>,
        color: i32,
        duration: i32,
    },
    Vibration {
        destination: BlockPos,
        ticks: i32,
    },
}

fn block_state(value: &NbtTag) -> Option<BlockStateId> {
    if let Some(name) = value.extract_string() {
        return Some(Block::from_name(name)?.default_state.id);
    }
    let state = value.extract_compound()?;
    let block = Block::from_name(state.get_string("id")?)?;
    let Some(properties) = state.get("properties") else {
        return Some(block.default_state.id);
    };
    let fields = &properties.extract_compound()?.child_tags;
    if fields.len() > 32 {
        return None;
    }
    // Java's block state codec keeps defaults for unrecognised properties
    // and for values outside the selected block's allowed states.
    let properties: Vec<_> = fields
        .iter()
        .filter_map(|(key, tag)| block.parse_property(key, tag.extract_string()?).ok())
        .collect();
    Some(block.apply_properties(block.default_state.id, &properties))
}

fn item(value: &NbtTag) -> Option<Box<ItemStack>> {
    if let Some(stack) = value.extract_compound() {
        if let Some(count) = stack.get("count")
            && count.extract_int().is_none()
            && count.extract_byte().is_none()
        {
            return None;
        }
        if let Some(components) = stack.get("components")
            && components.extract_compound()?.child_tags.len() > 256
        {
            return None;
        }
    }
    ItemStack::read_item_stack_template(value).map(Box::new)
}

fn channel(value: &NbtTag) -> Option<u8> {
    let f = value.as_numeric_float()?;
    (0.0..=1.0).contains(&f).then_some((f * 255.0) as u8)
}

fn rgb(value: &NbtTag) -> Option<i32> {
    if let Some(packed) = value.extract_int() {
        return Some(packed);
    }
    let [r, g, b] = value.extract_list()? else {
        return None;
    };
    Some(i32::from_be_bytes([
        255,
        channel(r)?,
        channel(g)?,
        channel(b)?,
    ]))
}

fn argb(value: &NbtTag) -> Option<i32> {
    if let Some(packed) = value.extract_int() {
        return Some(packed);
    }
    // Commands use an RGBA list, while the network packs alpha first.
    let [r, g, b, a] = value.extract_list()? else {
        return None;
    };
    Some(i32::from_be_bytes([
        channel(a)?,
        channel(r)?,
        channel(g)?,
        channel(b)?,
    ]))
}

fn target(value: &NbtTag) -> Option<Vector3<f64>> {
    let [x, y, z] = value.extract_list()? else {
        return None;
    };
    let number = |v: &NbtTag| {
        v.extract_double()
            .or_else(|| v.as_numeric_float().map(f64::from))
            .filter(|n| n.is_finite())
    };
    Some(Vector3::new(number(x)?, number(y)?, number(z)?))
}

fn block_destination(value: &NbtCompound) -> Option<BlockPos> {
    if !matches!(value.get_string("type")?, "minecraft:block" | "block") {
        return None;
    }
    let (x, y, z) = if let Some([x, y, z]) = value.get_int_array("pos") {
        (*x, *y, *z)
    } else {
        let [x, y, z] = value.get_list("pos")? else {
            return None;
        };
        (x.extract_int()?, y.extract_int()?, z.extract_int()?)
    };
    if !(-33_554_432..33_554_432).contains(&x)
        || !(-33_554_432..33_554_432).contains(&z)
        || !(-2048..2048).contains(&y)
    {
        return None;
    }
    Some(BlockPos::new(x, y, z))
}

impl ParticleOptions {
    pub(super) fn parse(kind: Particle, values: &NbtCompound) -> Option<Self> {
        let float = |key: &str| values.get_numeric_float(key).filter(|n| n.is_finite());
        let positive = |key: &str| values.get_int(key).filter(|&n| n > 0);
        let power = || {
            if values.get("power").is_some() {
                float("power")
            } else {
                Some(1.0)
            }
        };
        Some(match kind {
            Particle::Block
            | Particle::BlockMarker
            | Particle::BlockCrumble
            | Particle::FallingDust
            | Particle::DustPillar => Self::Block(block_state(values.get("block_state")?)?),
            Particle::Item => Self::Item(item(values.get("item")?)?),
            Particle::Dust | Particle::DustColorTransition => {
                let (from, to) = if kind == Particle::Dust {
                    (rgb(values.get("color")?)?, None)
                } else {
                    (
                        rgb(values.get("from_color")?)?,
                        Some(rgb(values.get("to_color")?)?),
                    )
                };
                let scale = float("scale")?;
                if !(0.01..=4.0).contains(&scale) {
                    return None;
                }
                Self::Dust { from, to, scale }
            }
            Particle::TintedLeaves | Particle::Flash | Particle::EntityEffect => {
                Self::Color(argb(values.get("color")?)?)
            }
            Particle::Effect | Particle::InstantEffect => Self::Spell {
                power: power()?,
                color: if let Some(value) = values.get("color") {
                    rgb(value)?
                } else {
                    -1
                },
            },
            Particle::DragonBreath => Self::Scalar(power()?),
            Particle::SculkCharge => Self::Scalar(float("roll")?),
            Particle::BubbleColumnUp => Self::Scalar(if values.get("pop_chance").is_some() {
                float("pop_chance").filter(|x| (0.0..=1.0).contains(x))?
            } else {
                0.0
            }),
            Particle::CurrentDown => Self::Scalar(float("radius").filter(|&value| value >= 0.0)?),
            Particle::Shriek => Self::Delay(values.get_int("delay")?),
            Particle::Geyser | Particle::GeyserPlume => Self::Geyser {
                water: positive("water_blocks")?,
                impulse: None,
            },
            Particle::GeyserBase | Particle::GeyserPoof => Self::Geyser {
                water: positive("water_blocks")?,
                impulse: Some(float("burst_impulse_base")?),
            },
            Particle::Trail => Self::Trail {
                target: target(values.get("target")?)?,
                color: rgb(values.get("color")?)?,
                duration: positive("duration")?,
            },
            Particle::Vibration => Self::Vibration {
                destination: block_destination(values.get_compound("destination")?)?,
                ticks: values.get_int("arrival_in_ticks")?,
            },
            // Simple particle codecs have no fields to consume.
            _ => Self::Plain,
        })
    }
}

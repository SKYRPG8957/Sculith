use std::io::Write;

use sculith_data::{packet::clientbound::play::LEVEL_PARTICLES, particle::Particle};
use sculith_macros::java_packet;
use sculith_util::{math::vector3::Vector3, version::JavaMinecraftVersion};

use crate::{
    ClientPacket, MultiVersionJavaPacket, ServerPacket, VarInt,
    codec::item_stack_seralizer::ItemStackSerializer,
    ser::{NetworkReadExt, NetworkReadSliceExt, NetworkWriteExt, ReadingError, WritingError},
};

/// Spawns a cluster of particles at a specific location.
///
/// This is the most versatile visual packet in the protocol. It allows for
/// precise control over particle density, spread, and speed. It can also
/// carry extra data for complex particles like redstone dust (color) or
/// block/item breaking (textures).
#[java_packet(LEVEL_PARTICLES)]
#[derive(Clone, Debug, PartialEq)]
pub struct CParticle<'a> {
    /// If true, the particle renders even if the client's "Particles"
    /// setting is set to "Minimal".
    pub force_spawn: bool,
    /// If true, the distance at which particles are visible is significantly
    /// increased (from 256 to 65536 blocks). Often used for massive events.
    pub important: bool,
    /// The absolute center position of the particle cluster.
    pub position: Vector3<f64>,
    /// The maximum distance from the center that particles can spawn.
    pub offset: Vector3<f32>,
    /// The velocity or "spread" speed of the particles.
    pub max_speed: f32,
    /// The total number of particles to spawn in this cluster.
    pub particle_count: i32,
    /// The ID of the particle type (e.g., `minecraft:flame`).
    pub particle_id: VarInt,
    /// Extra data required by specific particles (e.g., block states for
    /// `block` particles or RGB values for `dust`).
    pub data: &'a [u8],
}

impl<'a> CParticle<'a> {
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub const fn new(
        force_spawn: bool,
        important: bool,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle_id: VarInt,
        data: &'a [u8],
    ) -> Self {
        Self {
            force_spawn,
            important,
            position,
            offset,
            max_speed,
            particle_count,
            particle_id,
            data,
        }
    }
}

#[must_use]
pub const fn particle_name_for_v1_7(particle: sculith_data::particle::Particle) -> &'static str {
    use sculith_data::particle::Particle::{
        AngryVillager, Block, BlockCrumble, BlockMarker, Bubble, BubbleColumnUp, BubblePop,
        CampfireSignalSmoke, Cloud, Composter, Crit, DamageIndicator, DragonBreath,
        DrippingDripstoneLava, DrippingDripstoneWater, DrippingLava, DrippingWater, Dust,
        DustColorTransition, DustPillar, DustPlume, Effect, Enchant, EnchantedHit, EntityEffect,
        Explosion, ExplosionEmitter, FallingDust, Firework, Fishing, Flame, HappyVillager, Heart,
        InstantEffect, Item, ItemSlime, ItemSnowball, LargeSmoke, Lava, Mycelium, Note, Poof,
        Portal, Rain, ReversePortal, SmallFlame, Snowflake, SoulFireFlame, Splash, SweepAttack,
        TotemOfUndying, Underwater, Witch,
    };
    match particle {
        ExplosionEmitter => "hugeexplosion",
        Explosion => "largeexplode",
        Poof => "explode",
        Firework => "fireworksSpark",
        Bubble | BubblePop | BubbleColumnUp => "bubble",
        Splash => "splash",
        Fishing => "wake",
        Underwater => "suspended",
        Crit | DamageIndicator | SweepAttack => "crit",
        EnchantedHit => "magicCrit",
        LargeSmoke | CampfireSignalSmoke => "largesmoke",
        InstantEffect => "spell",
        EntityEffect => "mobSpell",
        Effect => "mobSpellAmbient",
        Witch | TotemOfUndying | DragonBreath => "witchMagic",
        DrippingWater | DrippingDripstoneWater => "dripWater",
        DrippingLava | DrippingDripstoneLava => "dripLava",
        AngryVillager => "angryVillager",
        HappyVillager | Composter => "happyVillager",
        Mycelium => "townaura",
        Note => "note",
        Portal | ReversePortal => "portal",
        Enchant => "enchantmenttable",
        Flame | SmallFlame | SoulFireFlame => "flame",
        Lava => "lava",
        Cloud => "cloud",
        Dust | DustColorTransition | DustPillar | DustPlume => "reddust",
        ItemSnowball | Snowflake | Particle::Freezing => "snowballpoof",
        ItemSlime => "slime",
        Heart => "heart",
        BlockMarker => "barrier",
        Rain => "droplet",
        Item => "iconcrack_",
        Block | BlockCrumble => "blockcrack_",
        FallingDust => "blockdust_",
        _ => "smoke",
    }
}

#[must_use]
pub fn particle_id_from_1_7_name(name: &str) -> i32 {
    match name {
        "explode" => sculith_data::particle::Particle::Poof as i32,
        "largeexplode" => sculith_data::particle::Particle::Explosion as i32,
        "hugeexplosion" => sculith_data::particle::Particle::ExplosionEmitter as i32,
        "fireworksSpark" => sculith_data::particle::Particle::Firework as i32,
        "bubble" => sculith_data::particle::Particle::Bubble as i32,
        "splash" => sculith_data::particle::Particle::Splash as i32,
        "wake" => sculith_data::particle::Particle::Fishing as i32,
        "suspended" | "depthsuspend" => sculith_data::particle::Particle::Underwater as i32,
        "crit" => sculith_data::particle::Particle::Crit as i32,
        "magicCrit" => sculith_data::particle::Particle::EnchantedHit as i32,
        "smoke" => sculith_data::particle::Particle::Smoke as i32,
        "largesmoke" => sculith_data::particle::Particle::LargeSmoke as i32,
        "spell" | "instantSpell" => sculith_data::particle::Particle::InstantEffect as i32,
        "mobSpell" => sculith_data::particle::Particle::EntityEffect as i32,
        "mobSpellAmbient" => sculith_data::particle::Particle::Effect as i32,
        "witchMagic" => sculith_data::particle::Particle::Witch as i32,
        "dripWater" => sculith_data::particle::Particle::DrippingWater as i32,
        "dripLava" => sculith_data::particle::Particle::DrippingLava as i32,
        "angryVillager" => sculith_data::particle::Particle::AngryVillager as i32,
        "happyVillager" => sculith_data::particle::Particle::HappyVillager as i32,
        "townaura" => sculith_data::particle::Particle::Mycelium as i32,
        "note" => sculith_data::particle::Particle::Note as i32,
        "portal" => sculith_data::particle::Particle::Portal as i32,
        "enchantmenttable" => sculith_data::particle::Particle::Enchant as i32,
        "flame" => sculith_data::particle::Particle::Flame as i32,
        "lava" => sculith_data::particle::Particle::Lava as i32,
        "cloud" => sculith_data::particle::Particle::Cloud as i32,
        "reddust" => sculith_data::particle::Particle::Dust as i32,
        "snowballpoof" | "snowshovel" => sculith_data::particle::Particle::ItemSnowball as i32,
        "slime" => sculith_data::particle::Particle::ItemSlime as i32,
        "heart" => sculith_data::particle::Particle::Heart as i32,
        "barrier" => sculith_data::particle::Particle::BlockMarker as i32,
        "droplet" => sculith_data::particle::Particle::Rain as i32,
        _ => sculith_data::particle::Particle::from_name(name).map_or(0, |p| p as i32),
    }
}

// Since 26.3 the options are inline, before even the flags. The first
// omitted byte shifts every field that follows it.
const fn default_options(particle: Particle, current: bool) -> Option<&'static [u8]> {
    match particle {
        Particle::DragonBreath => Some(&[63, 128, 0, 0]),
        Particle::Effect | Particle::InstantEffect => Some(&[255, 255, 255, 255, 63, 128, 0, 0]),
        // 26.3 had no velocity field on either type.
        Particle::BubbleColumnUp | Particle::CurrentDown if current => Some(&[0; 4]),
        Particle::Block
        | Particle::BlockMarker
        | Particle::BlockCrumble
        | Particle::DustPillar
        | Particle::FallingDust
        | Particle::Item
        | Particle::Geyser
        | Particle::GeyserBase
        | Particle::GeyserPoof
        | Particle::GeyserPlume
        | Particle::Dust
        | Particle::DustColorTransition
        | Particle::EntityEffect
        | Particle::TintedLeaves
        | Particle::SculkCharge
        | Particle::Flash
        | Particle::Vibration
        | Particle::Trail
        | Particle::Shriek => None,
        _ => Some(&[]),
    }
}

/// Options whose registry numbers must be resolved for the receiving client.
pub enum ParticleTexture<'a> {
    Block(sculith_data::BlockStateId),
    Item(&'a sculith_data::item_stack::ItemStack),
}

struct TexturedParticle<'a> {
    base: CParticle<'a>,
    texture: ParticleTexture<'a>,
}

impl MultiVersionJavaPacket for TexturedParticle<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        CParticle::to_id(version)
    }
}

impl ClientPacket for TexturedParticle<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut options = Vec::new();
        match self.texture {
            ParticleTexture::Block(state) => {
                options.write_var_int(&VarInt(i32::from(state.java_id(*version))))?;
            }
            ParticleTexture::Item(stack) => ItemStackSerializer(std::borrow::Cow::Borrowed(stack))
                .write_template_with_version(&mut options, version)?,
        }
        CParticle {
            data: &options,
            ..self.base.clone()
        }
        .write_packet_data(write, version)
    }
}

impl<'a> CParticle<'a> {
    #[must_use]
    pub fn with_texture(self, texture: ParticleTexture<'a>) -> impl ClientPacket + 'a {
        TexturedParticle {
            base: self,
            texture,
        }
    }

    #[must_use]
    pub const fn supports_plain(particle: Particle) -> bool {
        default_options(particle, true).is_some()
    }

    fn options(&self, version: JavaMinecraftVersion) -> Result<&[u8], WritingError> {
        if !self.data.is_empty() {
            if !version.uses_26_4_layout()
                && (self.particle_id.0 == Particle::BubbleColumnUp as i32
                    || self.particle_id.0 == Particle::CurrentDown as i32)
            {
                return Ok(&[]);
            }
            return Ok(self.data);
        }
        let kind = u16::try_from(self.particle_id.0)
            .ok()
            .and_then(Particle::from_id)
            .ok_or_else(|| WritingError::Message("Unknown particle ID".to_owned()))?;
        default_options(kind, version.uses_26_4_layout()).ok_or_else(|| {
            WritingError::Message(format!("Missing particle options for {}", kind.to_name()))
        })
    }
}

fn read_inline_options<'a>(
    input: &mut &'a [u8],
    kind: Particle,
    version: JavaMinecraftVersion,
) -> Result<&'a [u8], ReadingError> {
    let start = *input;
    match kind {
        Particle::Block
        | Particle::BlockMarker
        | Particle::BlockCrumble
        | Particle::DustPillar
        | Particle::FallingDust
        | Particle::Shriek => {
            input.get_var_int()?;
        }
        Particle::Geyser
        | Particle::GeyserPlume
        | Particle::DragonBreath
        | Particle::EntityEffect
        | Particle::TintedLeaves
        | Particle::SculkCharge
        | Particle::Flash => {
            input.get_i32_be()?;
        }
        Particle::CurrentDown | Particle::BubbleColumnUp if version.uses_26_4_layout() => {
            input.get_f32_be()?;
        }
        Particle::GeyserBase
        | Particle::GeyserPoof
        | Particle::Dust
        | Particle::Effect
        | Particle::InstantEffect => {
            input.get_i32_be()?;
            input.get_f32_be()?;
        }
        Particle::DustColorTransition => {
            input.get_i32_be()?;
            input.get_i32_be()?;
            input.get_f32_be()?;
        }
        Particle::Item => {
            ItemStackSerializer::read_template_with_version(input, &version)?;
        }
        Particle::Trail => {
            for _ in 0..3 {
                input.get_f64_be()?;
            }
            input.get_i32_be()?;
            input.get_var_int()?;
        }
        Particle::Vibration => {
            match input.get_var_int()?.0 {
                0 => {
                    input.get_i64_be()?;
                }
                1 => {
                    input.get_var_int()?;
                    input.get_f32_be()?;
                }
                source => {
                    return Err(ReadingError::Message(format!(
                        "Unknown vibration source {source}"
                    )));
                }
            }
            input.get_var_int()?;
        }
        _ => {}
    }
    Ok(&start[..start.len() - input.len()])
}

impl<'a> CParticle<'a> {
    fn read_modern(
        input: &mut &'a [u8],
        version: JavaMinecraftVersion,
    ) -> Result<Self, ReadingError> {
        let wire = input.get_var_int()?.0;
        let particle = sculith_data::java::particle_from_java_id(wire, version)
            .ok_or_else(|| ReadingError::Message(format!("Unknown particle ID {wire}")))?;
        let data = read_inline_options(input, particle, version)?;
        let important = input.get_bool()?;
        let force_spawn = input.get_bool()?;
        let position = Vector3::new(
            input.get_f64_be()?,
            input.get_f64_be()?,
            input.get_f64_be()?,
        );
        let offset = Vector3::new(
            input.get_f32_be()?,
            input.get_f32_be()?,
            input.get_f32_be()?,
        );
        let max_speed = input.get_f32_be()?;
        let y = input.get_f32_be()?;
        let z = input.get_f32_be()?;
        let particle_count = input.get_var_int()?.0;
        let distribution = input.get_var_int()?.0;
        // The public packet type has one speed and represents the default distribution.
        if [y, z].iter().any(|v| v.to_bits() != max_speed.to_bits()) || distribution != 0 {
            return Err(ReadingError::Message(
                "Unsupported particle distribution".to_owned(),
            ));
        }
        Ok(Self {
            force_spawn,
            important,
            position,
            offset,
            max_speed,
            particle_count,
            particle_id: VarInt(i32::from(particle.to_id())),
            data,
        })
    }
}

impl ClientPacket for CParticle<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut write = write;

        if *version <= JavaMinecraftVersion::V_1_7_6 {
            let name = sculith_data::particle::Particle::from_id(self.particle_id.0 as u16)
                .map_or("smoke", particle_name_for_v1_7);
            write.write_string_bounded(name, 64)?;
        } else if *version < JavaMinecraftVersion::V_1_20_5 {
            if *version >= JavaMinecraftVersion::V_1_19 {
                write.write_var_int(&VarInt(sculith_data::java::particle(
                    self.particle_id.0,
                    *version,
                )))?;
            } else {
                write.write_i32_be(self.particle_id.0)?;
            }
        } else if *version >= JavaMinecraftVersion::V_26_3 {
            // The particle moved back to the front of the packet in 26.3
            write.write_var_int(&VarInt(sculith_data::java::particle(
                self.particle_id.0,
                *version,
            )))?;
            write.write_slice(self.options(*version)?)?;
        }

        if *version >= JavaMinecraftVersion::V_1_8 {
            write.write_bool(self.important)?;
        }
        if *version >= JavaMinecraftVersion::V_1_21_4 {
            write.write_bool(self.force_spawn)?;
        }

        if *version >= JavaMinecraftVersion::V_1_15 {
            write.write_f64_be(self.position.x)?;
            write.write_f64_be(self.position.y)?;
            write.write_f64_be(self.position.z)?;
        } else {
            write.write_f32_be(self.position.x as f32)?;
            write.write_f32_be(self.position.y as f32)?;
            write.write_f32_be(self.position.z as f32)?;
        }

        write.write_f32_be(self.offset.x)?;
        write.write_f32_be(self.offset.y)?;
        write.write_f32_be(self.offset.z)?;

        write.write_f32_be(self.max_speed)?;
        if *version >= JavaMinecraftVersion::V_26_3 {
            // Since 26.3 the speed is set per axis and the count is a var int, followed by the
            // randomization type, 0 being the default one.
            write.write_f32_be(self.max_speed)?;
            write.write_f32_be(self.max_speed)?;
            write.write_var_int(&VarInt(self.particle_count))?;
            write.write_var_int(&VarInt(0))?;
            return Ok(());
        }
        write.write_i32_be(self.particle_count)?;

        if *version >= JavaMinecraftVersion::V_1_20_5 {
            write.write_var_int(&VarInt(sculith_data::java::particle(
                self.particle_id.0,
                *version,
            )))?;
        }
        write.write_slice(self.data)?;

        Ok(())
    }
}

impl<'a> ServerPacket<'a> for CParticle<'a> {
    fn read(bytebuf: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        if *version >= JavaMinecraftVersion::V_26_3 {
            return Self::read_modern(bytebuf, *version);
        }
        let (particle_id, important, force_spawn) = if *version <= JavaMinecraftVersion::V_1_7_6 {
            let name = bytebuf.get_str_bounded_borrowed(64)?;
            let id = particle_id_from_1_7_name(name);
            (VarInt(id), false, false)
        } else if *version < JavaMinecraftVersion::V_1_20_5 {
            let id = if *version >= JavaMinecraftVersion::V_1_19 {
                bytebuf.get_var_int()?
            } else {
                VarInt(bytebuf.get_i32_be()?)
            };
            let important = bytebuf.get_bool()?;
            (id, important, false)
        } else {
            let important = bytebuf.get_bool()?;
            let force_spawn = if *version >= JavaMinecraftVersion::V_1_21_4 {
                bytebuf.get_bool()?
            } else {
                false
            };
            (VarInt(0), important, force_spawn)
        };

        let position = if *version >= JavaMinecraftVersion::V_1_15 {
            Vector3::new(
                bytebuf.get_f64_be()?,
                bytebuf.get_f64_be()?,
                bytebuf.get_f64_be()?,
            )
        } else {
            Vector3::new(
                f64::from(bytebuf.get_f32_be()?),
                f64::from(bytebuf.get_f32_be()?),
                f64::from(bytebuf.get_f32_be()?),
            )
        };

        let offset = Vector3::new(
            bytebuf.get_f32_be()?,
            bytebuf.get_f32_be()?,
            bytebuf.get_f32_be()?,
        );
        let max_speed = bytebuf.get_f32_be()?;
        let particle_count = bytebuf.get_i32_be()?;

        let (particle_id, data) = if *version >= JavaMinecraftVersion::V_1_20_5 {
            let id = bytebuf.get_var_int()?;
            let remaining = bytebuf.read_remaining_slice_borrowed(usize::MAX)?;
            (id, remaining)
        } else {
            let remaining = bytebuf.read_remaining_slice_borrowed(usize::MAX)?;
            (particle_id, remaining)
        };

        Ok(Self {
            force_spawn,
            important,
            position,
            offset,
            max_speed,
            particle_count,
            particle_id,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use sculith_data::particle::Particle;
    use sculith_util::{math::vector3::Vector3, version::JavaMinecraftVersion};

    use crate::{ClientPacket, VarInt};

    use super::CParticle;

    #[test]
    fn particle_encoding_legacy_1_7_string() {
        use crate::ser::NetworkReadSliceExt;

        let packet = CParticle::new(
            false,
            false,
            Vector3::new(1.0, 2.0, 3.0),
            Vector3::new(0.1, 0.2, 0.3),
            0.5,
            10,
            VarInt(Particle::ExplosionEmitter as i32),
            &[],
        );
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_1_7_6)
            .unwrap();

        let mut slice = bytes.as_slice();
        let name = slice.get_str_borrowed().unwrap();
        assert_eq!(name, "hugeexplosion");
    }

    #[test]
    fn particle_encoding_1_8_int_id() {
        use crate::ser::NetworkReadExt;

        let packet = CParticle::new(
            false,
            false,
            Vector3::new(1.0, 2.0, 3.0),
            Vector3::new(0.1, 0.2, 0.3),
            0.5,
            10,
            VarInt(Particle::ExplosionEmitter as i32),
            &[],
        );
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_1_8)
            .unwrap();

        let mut slice = bytes.as_slice();
        let id = slice.get_i32_be().unwrap();
        assert_eq!(id, Particle::ExplosionEmitter as i32);
    }

    #[test]
    fn particle_encoding_1_19_varint_id() {
        let packet = CParticle::new(
            false,
            false,
            Vector3::new(1.0, 2.0, 3.0),
            Vector3::new(0.1, 0.2, 0.3),
            0.5,
            10,
            VarInt(Particle::ExplosionEmitter as i32),
            &[],
        );
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_1_19)
            .unwrap();

        let mut cursor = Cursor::new(bytes);
        let id = VarInt::decode(&mut cursor).unwrap();
        assert_eq!(id, VarInt(Particle::ExplosionEmitter as i32));
    }

    fn sample(kind: Particle, data: &[u8]) -> CParticle<'_> {
        CParticle::new(
            false,
            true,
            Vector3::new(1.25, 2.0, 3.0),
            Vector3::new(0.5, 1.0, 1.5),
            0.0625,
            25,
            VarInt(kind as i32),
            data,
        )
    }

    #[test]
    fn modern_particle_options_precede_the_flags_and_survive_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ServerPacket;
        use JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};
        // ClientboundLevelParticlesPacket.STREAM_CODEC, official 26.3 and 26.4.1.
        let cases: &[(Particle, &[u8], &[u8])] = &[
            (Particle::Flame, &[39], &[40]),
            (Particle::Freezing, &[104], &[31]),
            (
                Particle::DragonBreath,
                &[15, 63, 128, 0, 0],
                &[15, 63, 128, 0, 0],
            ),
            (
                Particle::InstantEffect,
                &[56, 255, 255, 255, 255, 63, 128, 0, 0],
                &[57, 255, 255, 255, 255, 63, 128, 0, 0],
            ),
            (Particle::BubbleColumnUp, &[84], &[84, 0, 0, 0, 0]),
            (Particle::CurrentDown, &[83], &[83, 0, 0, 0, 0]),
        ];
        for &(kind, old, latest) in cases {
            for version in [V_26_3, V_26_4, V_26_4_1] {
                let mut bytes = Vec::new();
                sample(kind, &[]).write_packet_data(&mut bytes, &version)?;
                let prefix = if version == V_26_3 { old } else { latest };
                assert!(bytes.starts_with(prefix));
                let mut expected = vec![1, 0];
                for x in [1.25_f64, 2.0, 3.0] {
                    expected.extend(x.to_be_bytes());
                }
                for x in [0.5_f32, 1.0, 1.5, 0.0625, 0.0625, 0.0625] {
                    expected.extend(x.to_be_bytes());
                }
                expected.extend([25, 0]);
                assert_eq!(&bytes[prefix.len()..], expected);
                let mut input = bytes.as_slice();
                let decoded = CParticle::read(&mut input, &version)?;
                assert!(input.is_empty());
                let resolved = if kind == Particle::Freezing && version == V_26_3 {
                    Particle::Snowflake
                } else {
                    kind
                };
                assert_eq!(decoded, sample(resolved, &prefix[1..]));
            }
        }
        Ok(())
    }

    #[test]
    fn inline_particle_options_are_bounded_and_never_eat_the_position()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::ServerPacket;
        let options: &[(Particle, &[u8])] = &[
            (Particle::Block, &[0xd1, 0x35]),
            (Particle::Dust, &[0, 0xd3, 0x2c, 0x91, 0x3f, 0, 0, 0]),
            (Particle::GeyserBase, &[0, 0, 0, 0x83, 0x3f, 0x40, 0, 0]),
            (Particle::Item, &[0x8b, 8, 1, 0, 0]),
            (
                Particle::Vibration,
                &[0, 0, 0, 0, 0x40, 0, 0, 0x2f, 0xc4, 0xaa, 1],
            ),
            (Particle::Trail, &[0; 29]),
            (Particle::Shriek, &[0x8e, 1]),
        ];
        let version = JavaMinecraftVersion::V_26_4_1;
        for &(kind, data) in options {
            assert!(
                sample(kind, &[])
                    .write_packet_data(Vec::new(), &version)
                    .is_err()
            );
            let mut bytes = Vec::new();
            sample(kind, data).write_packet_data(&mut bytes, &version)?;
            let mut input = bytes.as_slice();
            assert_eq!(CParticle::read(&mut input, &version)?, sample(kind, data));
            assert!(input.is_empty());
            let mut short = &bytes[..bytes.len() - 1];
            assert!(CParticle::read(&mut short, &version).is_err());
        }
        Ok(())
    }

    #[test]
    fn textured_particles_use_the_receivers_item_template_and_block_state()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::ParticleTexture;
        use sculith_data::{Block, item::Item, item_stack::ItemStack};
        let stack = ItemStack::new(1, &Item::DIAMOND);
        let version = JavaMinecraftVersion::V_26_4_1;
        let mut item = Vec::new();
        sample(Particle::Item, &[])
            .with_texture(ParticleTexture::Item(&stack))
            .write_packet_data(&mut item, &version)?;
        assert!(item.starts_with(&[58, 0x8b, 8, 1, 0, 0, 1, 0]));
        let mut block = Vec::new();
        sample(Particle::Block, &[])
            .with_texture(ParticleTexture::Block(
                Block::DIAMOND_BLOCK.default_state.id,
            ))
            .write_packet_data(&mut block, &version)?;
        assert!(block.starts_with(&[1, 0xd1, 0x35, 1, 0]));
        Ok(())
    }
}

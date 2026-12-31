use sculith_command::argument_types::particle::{ParticleInput, ParticleOptions};
use sculith_data::{Block, particle::Particle};
use sculith_protocol::{
    codec::var_int::VarInt,
    java::client::play::{CParticle, ParticleTexture},
    ser::{NetworkWriteExt, WritingError},
};

use super::{LEGACY_PARTICLE_EVENT, emit_points, level_event, send_particle};
use crate::entity::player::Player;

/// Bedrock names select the native effect on Bedrock and a complete
/// particle with the same theme on Java.
pub fn resolve_native(
    mut input: ParticleInput,
    pos: sculith_util::math::vector3::Vector3<f64>,
) -> ParticleInput {
    input.options = match input.bedrock_name {
        Some("eyeblossom_open" | "eyeblossom_close" | "creaking_heart_trail") => {
            ParticleOptions::Trail {
                target: sculith_util::math::vector3::Vector3::new(pos.x, pos.y + 1.0, pos.z),
                color: match input.bedrock_name {
                    Some("eyeblossom_open") => 16_545_810,
                    Some("eyeblossom_close") => 6_250_335,
                    _ => 0x00ff_7819,
                },
                duration: 25,
            }
        }
        Some("creaking_crumble_body") => {
            ParticleOptions::Block(Block::PALE_OAK_WOOD.default_state.id)
        }
        Some("creaking_crumble_head") => ParticleOptions::Block(super::awake_heart()),
        Some("bubble_column_down_particle") => ParticleOptions::Scalar(0.5),
        Some("biome_tinted_leaves_particle") => ParticleOptions::Color(0xff78_ab46u32 as i32),
        Some("sculk_charge_particle") => ParticleOptions::Scalar(0.0),
        Some("shriek_particle") => ParticleOptions::Delay(0),
        Some(
            "redstone_ore_dust_particle"
            | "redstone_repeater_dust_particle"
            | "redstone_torch_dust_particle"
            | "redstone_wire_dust_particle"
            | "sculk_sensor_redstone_particle",
        ) => ParticleOptions::Dust {
            from: 0xffff_0000u32 as i32,
            to: None,
            scale: 1.0,
        },
        Some("falling_dust_concrete_powder_particle") => {
            ParticleOptions::Block(Block::WHITE_CONCRETE_POWDER.default_state.id)
        }
        Some("falling_dust_dragon_egg_particle") => {
            ParticleOptions::Block(Block::DRAGON_EGG.default_state.id)
        }
        Some("falling_dust_gravel_particle") => {
            ParticleOptions::Block(Block::GRAVEL.default_state.id)
        }
        Some("falling_dust_red_sand_particle") => {
            ParticleOptions::Block(Block::RED_SAND.default_state.id)
        }
        Some("falling_dust_sand_particle") => ParticleOptions::Block(Block::SAND.default_state.id),
        Some("falling_dust_scaffolding_particle") => {
            ParticleOptions::Block(Block::SCAFFOLDING.default_state.id)
        }
        Some("falling_dust_top_snow_particle") => {
            ParticleOptions::Block(Block::SNOW.default_state.id)
        }
        _ => input.options,
    };
    input
}

/// Constant-size options are shared by the entire audience. Block and item
/// IDs remain typed until the packet is serialized for an individual viewer.
pub fn command_data(options: &ParticleOptions) -> Result<Vec<u8>, WritingError> {
    let mut data = Vec::new();
    match *options {
        ParticleOptions::Plain | ParticleOptions::Block(_) | ParticleOptions::Item(_) => {}
        ParticleOptions::Color(color) => data.write_i32_be(color)?,
        ParticleOptions::Scalar(value) => data.write_f32_be(value)?,
        ParticleOptions::Delay(delay) => data.write_var_int(&VarInt(delay))?,
        ParticleOptions::Dust { from, to, scale } => {
            data.write_i32_be(from)?;
            if let Some(to) = to {
                data.write_i32_be(to)?;
            }
            data.write_f32_be(scale)?;
        }
        ParticleOptions::Spell { color, power } => {
            data.write_i32_be(color)?;
            data.write_f32_be(power)?;
        }
        ParticleOptions::Geyser { water, impulse } => {
            data.write_i32_be(water)?;
            if let Some(value) = impulse {
                data.write_f32_be(value)?;
            }
        }
        ParticleOptions::Trail {
            target,
            color,
            duration,
        } => {
            data.write_f64_be(target.x)?;
            data.write_f64_be(target.y)?;
            data.write_f64_be(target.z)?;
            data.write_i32_be(color)?;
            data.write_var_int(&VarInt(duration))?;
        }
        ParticleOptions::Vibration { destination, ticks } => {
            data.write_var_int(&VarInt(0))?;
            data.write_i64_be(destination.as_long())?;
            data.write_var_int(&VarInt(ticks))?;
        }
    }
    Ok(data)
}

pub fn send_command_particle(
    player: &Player,
    input: &ParticleInput,
    packet: &CParticle<'_>,
) -> bool {
    let Some(client) = player.client.bedrock() else {
        let Some(java) = player.client.java() else {
            return false;
        };
        return match input.options {
            ParticleOptions::Block(state) => {
                java.try_send_packet(&packet.clone().with_texture(ParticleTexture::Block(state)))
            }
            ParticleOptions::Item(ref item) => {
                java.try_send_packet(&packet.clone().with_texture(ParticleTexture::Item(item)))
            }
            _ => java.try_send_packet(packet),
        };
    };
    let legacy = client
        .protocol_version
        .load(std::sync::atomic::Ordering::Relaxed)
        == sculith_world::BEDROCK_26_63_PROTOCOL;
    if let Some(name) = input.bedrock_name
        && !(legacy && input.kind == Particle::Freezing)
    {
        return super::send_named(player, packet, &format!("minecraft:{name}"));
    }
    let send_texture = |texture| {
        super::textured_points(packet, &texture, legacy, |event| {
            client
                .serialize_packet(event)
                .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
        })
    };
    let (id, data) = match input.options {
        ParticleOptions::Block(state) => return send_texture(ParticleTexture::Block(state)),
        ParticleOptions::Item(ref stack) => return send_texture(ParticleTexture::Item(stack)),
        ParticleOptions::Dust { from, .. } => (33, from | 0xff00_0000u32 as i32),
        ParticleOptions::Color(color) if input.kind == Particle::EntityEffect => (34, color),
        ParticleOptions::Spell { color, .. } => (
            if input.kind == Particle::InstantEffect {
                36
            } else {
                35
            },
            color,
        ),
        _ => return send_particle(player, input.kind, packet),
    };
    emit_points(packet, |position| {
        let mut event = level_event(LEGACY_PARTICLE_EVENT | id, position);
        event.data = VarInt(data);
        client
            .serialize_packet(&event)
            .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::math::{position::BlockPos, vector3::Vector3};
    #[test]
    fn command_options_match_the_official_26_4_1_codecs() -> Result<(), WritingError> {
        let dust = ParticleOptions::Dust {
            from: 0xd3_2c_91,
            to: None,
            scale: 0.5,
        };
        assert_eq!(command_data(&dust)?, [0, 0xd3, 0x2c, 0x91, 0x3f, 0, 0, 0]);
        let trail = ParticleOptions::Trail {
            target: Vector3::new(1.25, -60.5, 3.25),
            color: 0x12_34_56,
            duration: 30,
        };
        let payload = command_data(&trail)?;
        assert_eq!(&payload[..8], &1.25f64.to_be_bytes());
        assert_eq!(&payload[24..], &[0, 0x12, 0x34, 0x56, 30]);
        let vibration = ParticleOptions::Vibration {
            destination: BlockPos::new(1, -60, 2),
            ticks: 170,
        };
        assert_eq!(
            command_data(&vibration)?,
            [0, 0, 0, 0, 0x40, 0, 0, 0x2f, 0xc4, 0xaa, 1]
        );
        Ok(())
    }
}

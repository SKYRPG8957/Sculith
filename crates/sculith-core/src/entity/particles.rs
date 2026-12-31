mod command;
use super::player::{Player, bedrock_dimension_id};
use crate::world::World;
pub use command::{command_data, resolve_native, send_command_particle};
use sculith_data::particle::Particle;
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::{
    bedrock::client::{CSpawnParticleEffect, level_event::CLevelEvent},
    codec::var_long::VarLong,
    java::client::play::{CParticle, ParticleTexture},
};
use sculith_util::math::vector3::Vector3;

const LEGACY_PARTICLE_EVENT: i32 = 0x4000;
// ViaBedrock's ParticleType.DragonBreath in protocols 2225 and 2259.
// The cloud actor uses the raw ID, the one-shot cue uses the legacy event.
pub(super) const BEDROCK_DRAGON_BREATH: i32 = 49;

pub(super) fn show_dragon_breath(actor: &super::Entity, position: Vector3<f64>) {
    let world = actor.world.load();
    let Some(tracked) = world.entity_tracker.get_tracked_entity(actor.entity_id) else {
        return;
    };
    if tracked.has_bedrock_watchers()
        && std::ptr::eq(tracked.entity.get_entity(), actor)
        && !actor.is_removed()
        && finite(position.to_f32_lossy())
    {
        let event = level_event(
            LEGACY_PARTICLE_EVENT | BEDROCK_DRAGON_BREATH,
            position.to_f32_lossy(),
        );
        tracked.send_to_tracking_players_bedrock(&event, &world);
    }
}

fn send_named(player: &Player, packet: &CParticle<'_>, effect_name: &str) -> bool {
    let Some(client) = player.client.bedrock() else {
        return false;
    };
    let Some(mut effect) = world_effect(&player.world(), packet.position, effect_name) else {
        return false;
    };
    emit_points(packet, |position| {
        effect.position = position;
        client
            .serialize_packet(&effect)
            .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
    })
}

fn world_effect(world: &World, position: Vector3<f64>, name: &str) -> Option<CSpawnParticleEffect> {
    let position = position.to_f32_lossy();
    if !finite(position) {
        return None;
    }
    Some(CSpawnParticleEffect {
        dimension: u8::try_from(bedrock_dimension_id(&world.dimension)).ok()?,
        actor_id: VarLong(-1),
        position,
        effect_name: name.to_owned(),
        molang_variables: None,
    })
}

pub fn eyeblossom(world: &World, pos: Vector3<f64>, opening: bool) {
    if world.players.load().is_empty() {
        return;
    }
    let (name, color) = if opening {
        ("minecraft:eyeblossom_open", 16_545_810i32)
    } else {
        ("minecraft:eyeblossom_close", 6_250_335i32)
    };
    let Some(bedrock) = world_effect(world, pos, name) else {
        return;
    };
    let [x, y, z] = rand::random::<[f64; 3]>();
    let end = Vector3::new(
        pos.x + x * 2.0 - 1.0,
        pos.y + y + 0.5,
        pos.z + z * 2.0 - 1.0,
    );
    let data = trail_options(end, color);
    let java = CParticle::new(
        false,
        false,
        pos,
        Vector3::default(),
        0.0,
        1,
        VarInt(Particle::Trail as i32),
        &data,
    );
    world.broadcast_editioned(&java, &bedrock);
}

fn trail_options(target: Vector3<f64>, color: i32) -> [u8; 29] {
    let mut data = [0; 29];
    data[..8].copy_from_slice(&target.x.to_be_bytes());
    data[8..16].copy_from_slice(&target.y.to_be_bytes());
    data[16..24].copy_from_slice(&target.z.to_be_bytes());
    data[24..28].copy_from_slice(&color.to_be_bytes());
    data[28] = 25; // Duration in ticks, one-byte VarInt.
    data
}

fn awake_heart() -> sculith_data::BlockStateId {
    use sculith_data::{
        Block,
        block_properties::{CreakingHeartLikeProperties, CreakingHeartState},
    };
    let mut heart =
        CreakingHeartLikeProperties::from_state_id(Block::CREAKING_HEART.default_state.id);
    heart.creaking_heart_state = CreakingHeartState::Awake;
    heart.to_state_id(&Block::CREAKING_HEART)
}

pub fn creaking_crumble(world: &World, pos: Vector3<f64>) {
    use sculith_data::Block;
    if world.players.load().is_empty() {
        return;
    }
    for (effect, height, state, count) in [
        (
            "minecraft:creaking_crumble_body",
            1.35,
            Block::PALE_OAK_WOOD.default_state.id,
            100,
        ),
        ("minecraft:creaking_crumble_head", 2.3, awake_heart(), 20),
    ] {
        let Some(bedrock) = world_effect(world, pos, effect) else {
            continue;
        };
        let java = CParticle::new(
            false,
            false,
            Vector3::new(pos.x, pos.y + height, pos.z),
            Vector3::new(0.225, 0.675, 0.225),
            0.0,
            count,
            VarInt(Particle::BlockCrumble as i32),
            &[],
        )
        .with_texture(ParticleTexture::Block(state));
        world.broadcast_editioned(&java, &bedrock);
    }
}

// Bedrock carries one position per level event. Bound the per-viewer packet
// amplification even if a plugin or a repeating command requests i32::MAX.
const MAX_BEDROCK_POINTS: i32 = 64;

const fn bedrock_event(kind: Particle) -> Option<i32> {
    // Legacy ParticleType values shared by 2225 and 2259. These are not
    // Java registry numbers. Only use events that work with event data zero.
    let id = match kind {
        Particle::Bubble => 1,
        Particle::Crit => 3,
        Particle::Smoke => 5,
        Particle::Flame => 8,
        Particle::SmallFlame => 9,
        Particle::Lava => 10,
        Particle::LargeSmoke => 11,
        Particle::ItemSnowball => 15,
        Particle::Explosion => 16,
        Particle::ExplosionEmitter => 17,
        Particle::Heart => 20,
        Particle::Portal => 23,
        Particle::Splash => 25,
        Particle::Fishing => 27,
        Particle::DrippingWater => 28,
        Particle::DrippingLava => 29,
        Particle::DrippingHoney => 30,
        Particle::DrippingDripstoneWater => 31,
        Particle::DrippingDripstoneLava => 32,
        Particle::SquidInk => 37,
        Particle::ItemSlime => 38,
        Particle::Rain => 39,
        Particle::AngryVillager => 40,
        Particle::HappyVillager => 41,
        Particle::Enchant => 42,
        Particle::Note => 44,
        Particle::Witch => 45,
        Particle::EndRod => 48,
        Particle::DragonBreath => BEDROCK_DRAGON_BREATH,
        Particle::Spit => 50,
        Particle::TotemOfUndying => 51,
        Particle::Firework => 54,
        Particle::Nautilus => 59,
        Particle::BubbleColumnUp => 60,
        Particle::CurrentDown => 61,
        Particle::Sneeze => 62,
        Particle::Mycelium => 66,
        Particle::CampfireCosySmoke => 68,
        Particle::CampfireSignalSmoke => 69,
        Particle::SoulFireFlame => 72,
        Particle::Soul => 73,
        Particle::DrippingObsidianTear => 74,
        Particle::ReversePortal => 75,
        Particle::Snowflake | Particle::Freezing => 76,
        Particle::FallingSporeBlossom => 79,
        Particle::SporeBlossomAir => 80,
        Particle::ElectricSpark => 82,
        Particle::SculkSoul => 84,
        Particle::SonicBoom => 85,
        Particle::CherryLeaves => 87,
        Particle::DustPlume => 88,
        Particle::WhiteSmoke => 89,
        Particle::VaultConnection => 90,
        Particle::GustEmitterSmall => 91,
        Particle::OminousSpawning => 93,
        Particle::PaleOakLeaves => 95,
        Particle::CopperFireFlame => 98,
        Particle::PauseMobGrowth => 99,
        Particle::ResetMobGrowth => 100,
        Particle::SulfurCubeGoo => 101,
        _ => return None,
    };
    Some(LEGACY_PARTICLE_EVENT | id)
}

/// Legacy terrain and item-crack events carry *Bedrock* palette IDs.
/// Convert once for each protocol even when a burst has many points.
fn texture_data(texture: &ParticleTexture<'_>, legacy: bool) -> Option<(i32, i32)> {
    use sculith_data::BlockState;
    use sculith_protocol::bedrock::network_item::NetworkItemDescriptor;
    match *texture {
        ParticleTexture::Block(state) => {
            let current = BlockState::to_be_network_id(state);
            let runtime = if legacy {
                BlockState::legacy_bedrock_network_id(current)
            } else {
                current
            };
            Some((21, runtime as i32))
        }
        ParticleTexture::Item(stack) => {
            let view = NetworkItemDescriptor::for_protocol(stack, legacy);
            if view.id.0 == 0 {
                return None;
            }
            Some((14, (view.id.0 << 16) | ((view.aux_value.0 & 0xffff) as i32)))
        }
    }
}

pub fn textured_points(
    packet: &CParticle<'_>,
    texture: &ParticleTexture<'_>,
    legacy: bool,
    mut send: impl FnMut(&CLevelEvent) -> bool,
) -> bool {
    let Some((id, data)) = texture_data(texture, legacy) else {
        return false;
    };
    emit_points(packet, |position| {
        let mut event = level_event(LEGACY_PARTICLE_EVENT | id, position);
        event.data = VarInt(data);
        send(&event)
    })
}

const fn level_event(id: i32, position: Vector3<f32>) -> CLevelEvent {
    CLevelEvent {
        event_id: VarInt(id),
        position,
        data: VarInt(0),
    }
}

const fn finite(v: Vector3<f32>) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}

fn gaussian_offset(spread: Vector3<f32>) -> Vector3<f32> {
    // Box-Muller pairs for the normal distribution used by Java.
    let [u, v, w, t] = rand::random::<[f32; 4]>();
    let radius = (-2.0 * (1.0 - u).ln()).sqrt();
    let (sine, cosine) = (v * std::f32::consts::TAU).sin_cos();
    let z = (-2.0 * (1.0 - w).ln()).sqrt() * (t * std::f32::consts::TAU).cos();
    Vector3::new(
        spread.x * radius * cosine,
        spread.y * radius * sine,
        spread.z * z,
    )
}

fn emit_points(packet: &CParticle<'_>, mut send: impl FnMut(Vector3<f32>) -> bool) -> bool {
    let center = packet.position.to_f32_lossy();
    if !finite(center)
        || !finite(packet.offset)
        || !packet.max_speed.is_finite()
        || packet.particle_count < 0
    {
        return false;
    }
    // Count zero is one directional particle on Java. Its offset is a
    // velocity, never a displacement of the spawn position.
    let spread = packet.particle_count > 0 && packet.offset != Vector3::default();
    let mut sent = false;
    for _ in 0..packet.particle_count.clamp(1, MAX_BEDROCK_POINTS) {
        let pos = if spread {
            center + gaussian_offset(packet.offset)
        } else {
            center
        };
        if !finite(pos) || !send(pos) {
            break;
        }
        sent = true;
    }
    sent
}

pub fn send_particle(player: &Player, kind: Particle, packet: &CParticle<'_>) -> bool {
    let Some(client) = player.client.bedrock() else {
        return player
            .client
            .java()
            .is_some_and(|client| client.try_send_packet(packet));
    };
    if kind == Particle::Freezing
        && client
            .protocol_version
            .load(std::sync::atomic::Ordering::Relaxed)
            == sculith_world::BEDROCK_26_70_PROTOCOL
    {
        return send_named(player, packet, "minecraft:freezing_ambient");
    }
    let Some(id) = bedrock_event(kind) else {
        return false;
    };
    emit_points(packet, |position| {
        client
            .serialize_packet(&level_event(id, position))
            .is_ok_and(|bytes| client.try_enqueue_packet_data(bytes))
    })
}

pub fn broadcast_bedrock(world: &World, kind: Particle, packet: &CParticle<'_>) {
    let Some(id) = bedrock_event(kind) else {
        return;
    };
    let players = world.players.load();
    let mut viewers = players.iter().filter(|p| p.client.bedrock().is_some());
    if kind == Particle::Freezing {
        for player in viewers {
            send_particle(player, kind, packet);
        }
    } else if viewers.next().is_some() {
        emit_points(packet, |position| {
            world.broadcast_bedrock_all(&level_event(id, position));
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_BEDROCK_POINTS, bedrock_event, emit_points};
    use sculith_data::particle::Particle;
    use sculith_protocol::{codec::var_int::VarInt, java::client::play::CParticle};
    use sculith_util::math::vector3::Vector3;

    #[test]
    fn a_directional_particle_keeps_its_center_and_is_counted_once() {
        let mut packet = CParticle::new(
            false,
            false,
            Vector3::new(-1.25, -60.5, 3.875),
            Vector3::new(3.0, 2.0, 1.0),
            0.75,
            0,
            VarInt(Particle::Flame as i32),
            &[],
        );
        let mut positions = Vec::new();
        assert!(emit_points(&packet, |pos| {
            positions.push(pos);
            true
        }));
        assert_eq!(positions, [packet.position.to_f32_lossy()]);
        assert_eq!(bedrock_event(Particle::Flame), Some(0x4008));
        assert_eq!(bedrock_event(Particle::Heart), Some(0x4014));
        assert_eq!(bedrock_event(Particle::Freezing), Some(0x404c));
        assert_eq!(bedrock_event(Particle::Block), None);
        packet.position.x = f64::MAX;
        assert!(!emit_points(&packet, |_| true));
    }

    #[test]
    fn particle_batches_stop_on_backpressure_and_bound_the_packet_count() {
        let mut packet = CParticle::new(
            false,
            false,
            Vector3::default(),
            Vector3::default(),
            0.0,
            i32::MAX,
            VarInt(Particle::Heart as i32),
            &[],
        );
        let mut count = 0;
        assert!(emit_points(&packet, |_| {
            count += 1;
            true
        }));
        assert_eq!(count, MAX_BEDROCK_POINTS);
        let mut attempts = 0;
        assert!(!emit_points(&packet, |_| {
            attempts += 1;
            false
        }));
        assert_eq!(attempts, 1);
        packet.particle_count = -1;
        assert!(!emit_points(&packet, |_| true));
        packet.particle_count = 1;
        packet.offset.z = f32::NAN;
        assert!(!emit_points(&packet, |_| true));
    }
}

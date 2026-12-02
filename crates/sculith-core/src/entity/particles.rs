use sculith_data::particle::Particle;
use sculith_protocol::bedrock::client::level_event::CLevelEvent;
use sculith_protocol::codec::var_int::VarInt;
use sculith_util::math::vector3::Vector3;

const LEGACY_PARTICLE_EVENT: i32 = 0x4000;

pub fn bedrock_point_particle(
    particle: Particle,
    position: Vector3<f64>,
    offset: Vector3<f32>,
    max_speed: f32,
    count: i32,
) -> Option<CLevelEvent> {
    // The Bedrock level event has no count, spread or speed fields.
    if count != 1 || offset != Vector3::default() || max_speed != 0.0 {
        return None;
    }

    let legacy_particle = match particle {
        Particle::Flame => 8,
        Particle::Lava => 10,
        Particle::DrippingWater => 28,
        Particle::DrippingLava => 29,
        Particle::DustPlume => 88,
        _ => return None,
    };
    // Check the narrowed coordinates so values outside the wire range are rejected too.
    let position = position.to_f32_lossy();
    if !position.x.is_finite() || !position.y.is_finite() || !position.z.is_finite() {
        return None;
    }

    Some(CLevelEvent {
        event_id: VarInt(LEGACY_PARTICLE_EVENT | legacy_particle),
        position,
        data: VarInt(0),
    })
}

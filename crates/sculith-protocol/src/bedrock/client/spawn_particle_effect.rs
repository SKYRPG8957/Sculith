use sculith_macros::packet;
use sculith_util::math::vector3::Vector3;

use crate::{codec::var_long::VarLong, serial::PacketWrite};

/// Named particle. Both 2225 and 2259 use a compressed actor ID and optional JSON.
/// An actor ID of -1 makes the coordinates absolute.
#[derive(PacketWrite)]
#[packet(sculith_data::bedrock_packet::SPAWN_PARTICLE_EFFECT)]
pub struct CSpawnParticleEffect {
    pub dimension: u8,
    pub actor_id: VarLong,
    pub position: Vector3<f32>,
    pub effect_name: String,
    pub molang_variables: Option<String>,
}

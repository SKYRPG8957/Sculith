// Last verified for v2169

use crate::{codec::var_int::VarInt, serial::PacketWrite};
use sculith_macros::packet;

/// Updates player health (legacy packet; attribute updates are typically preferred).
#[derive(PacketWrite)]
#[packet(sculith_data::bedrock_packet::SET_HEALTH)]
pub struct CSetHealth {
    /// New health value assigned to the player.
    pub health: VarInt,
}

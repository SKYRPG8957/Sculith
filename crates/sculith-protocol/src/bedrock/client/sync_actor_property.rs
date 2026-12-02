use sculith_macros::packet;
use sculith_nbt::NbtCompound;

use crate::serial::{PacketRead, PacketWrite};

/// Describes the property names, types and indices for a Bedrock actor type.
#[derive(PacketRead, PacketWrite)]
#[packet(sculith_data::bedrock_packet::SYNC_ACTOR_PROPERTY)]
pub struct CSyncActorProperty {
    pub definition: NbtCompound,
}

// Last verified for v2169

use sculith_macros::packet;
use sculith_util::math::position::BlockPos;

use crate::{codec::var_long::VarLong, serial::PacketWrite};

/// Window used by the command-block editor, which has no item slots.
pub const COMMAND_BLOCK_EDITOR_ID: u8 = u8::MAX;
pub const COMMAND_BLOCK_CONTAINER_TYPE: u8 = 16;

/// Sent by the server to open an inventory container screen (chest, furnace, anvil) on the client.
#[derive(PacketWrite)]
#[packet(sculith_data::bedrock_packet::CONTAINER_OPEN)]
pub struct CContainerOpen {
    /// Window ID assigned to the opened container session.
    pub container_id: u8,
    /// Container inventory type (chest, hopper, dispenser, etc.).
    pub container_type: u8,
    /// Block coordinates of the container block entity in world space.
    pub position: BlockPos,
    /// Entity ID if the container belongs to an entity (e.g. horse or donkey chest).
    pub target_entity_id: VarLong,
}

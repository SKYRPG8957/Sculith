use sculith_data::packet::clientbound::play::BLOCK_UPDATE;
use sculith_util::math::position::BlockPos;
use sculith_util::version::JavaMinecraftVersion;

use sculith_macros::java_packet;
use std::io::Write;

use crate::{
    ClientPacket, VarInt,
    ser::{NetworkWriteExt, WritingError},
};

/// Updates a single block state at a specific location in the world.
///
/// This is the most common way to sync world changes to the client, such as
/// when a player places a block, a fluid flows, or a redstone component toggles.
#[java_packet(BLOCK_UPDATE)]
pub struct CBlockUpdate {
    /// The world coordinates of the block being updated.
    pub location: BlockPos,
    /// The new block state ID.
    pub state_id: VarInt,
}

impl CBlockUpdate {
    #[must_use]
    pub const fn new(location: BlockPos, state_id: VarInt) -> Self {
        Self { location, state_id }
    }
}

impl ClientPacket for CBlockUpdate {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        let mut write = write;
        write.write_block_pos(&self.location, version)?;
        let state = u16::try_from(self.state_id.0)
            .ok()
            .and_then(sculith_data::BlockStateId::new)
            .map_or(self.state_id, |id| VarInt::from(id.java_id(*version)));
        write.write_var_int(&state)?;

        Ok(())
    }
}

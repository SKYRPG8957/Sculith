// Last verified for v2169

use pumpkin_macros::packet;
use sculith_util::math::position::BlockPos;

use crate::{
    codec::{var_int::VarInt, var_ulong::VarULong},
    serial::{PacketRead, PacketWrite},
};

/// Player actions sent by the client, or a dimension-change acknowledgement sent by the server.
#[derive(Debug, PacketRead, PacketWrite)]
#[packet(pumpkin_data::bedrock_packet::PLAYER_ACTION)]
pub struct SPlayerAction {
    /// Runtime entity ID of the executing player.
    pub player_runtime_id: VarULong,
    /// Specific action type triggered.
    pub action: PlayerActionType,
    /// Coordinates of the target block involved in the action, or zero if none.
    pub block_position: BlockPos,
    /// Result block position (e.g. adjacent position where a block would be placed).
    pub result_pos: BlockPos,
    /// Face of the block targeted by the action.
    pub face: VarInt,
}

/// Category of action performed by a player.
#[derive(Clone, Copy, Debug, PacketRead, PacketWrite)]
#[repr(i32)]
#[serial(varint)]
pub enum PlayerActionType {
    Unknown = -1,
    StartDestroyBlock,
    AbortDestroyBlock,
    StopDestroyBlock,
    GetUpdatedBlock,
    /// Seems to be not used, or atleast not send by client
    DropItem,
    StartSleeping,
    StopSleeping,
    Respawn,
    StartJump,
    StartSprinting,
    StopSprinting,
    StartSneaking,
    StopSneaking,
    CreativeDestroyBlock,
    ChangeDimensionAck,
    StartGliding,
    StopGliding,
    DenyDestroyBlock,
    CrackBlock,
    ChangeSkin,
    UpdatedEnchantingSeed,
    StartSwimming,
    StopSwimming,
    StartSpinAttack,
    StopSpinAttack,
    InteractWithBlock,
    PredictDestroyBlock,
    ContinueDestroyBlock,
    StartItemUseOn,
    StopItemUseOn,
    HandledTeleport,
    MissedSwing,
    StartCrawling,
    StopCrawling,
    StartFlying,
    StopFlying,
    ClientAckServerData,
    StartUsingItem,
    InternalUpdate,
    Count,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimension_change_ack_uses_the_bidirectional_player_action_payload() {
        // Runtime ID 300, action 14, two zero BlockPos fields and zero face.
        let payload = [0xac, 0x02, 0x1c, 0, 0, 0, 0, 0, 0, 0];
        let mut input = payload.as_slice();
        let packet = SPlayerAction::read(&mut input).unwrap();
        assert!(input.is_empty());
        assert_eq!(packet.player_runtime_id.0, 300);
        assert!(matches!(
            packet.action,
            PlayerActionType::ChangeDimensionAck
        ));
        let mut bytes = Vec::new();
        packet.write(&mut bytes).unwrap();
        assert_eq!(bytes, payload);
    }
}

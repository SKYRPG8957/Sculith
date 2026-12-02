use sculith_data::Block;
use sculith_protocol::bedrock::server::command_block_update::{
    CommandBlockMode, CommandBlockTarget, SCommandBlockUpdate,
};
use sculith_util::GameMode;

use crate::{
    block::{
        blocks::command::{CommandBlock, CommandBlockEdit},
        entities::command_block::CommandBlockTiming,
    },
    entity::player::Player,
};

pub(in crate::net::bedrock) fn apply_update(player: &Player, packet: &SCommandBlockUpdate<'_>) {
    let CommandBlockTarget::Block {
        position,
        mode,
        needs_redstone,
        conditional,
    } = packet.target
    else {
        return;
    };
    if !player.can_use_game_master_blocks()
        || player.try_bedrock_block_reach(&position, GameMode::Creative, 1.0) != Some(true)
    {
        return;
    }
    let world = player.world();
    if !player.can_simulate_in(&world) || !player.has_stable_world_membership() {
        return;
    }
    let block = match mode {
        CommandBlockMode::Impulse => &Block::COMMAND_BLOCK,
        CommandBlockMode::Repeating => &Block::REPEATING_COMMAND_BLOCK,
        CommandBlockMode::Chain => &Block::CHAIN_COMMAND_BLOCK,
    };
    if CommandBlock::apply_edit(
        &world,
        position,
        CommandBlockEdit {
            block,
            command: packet.command,
            conditional,
            automatic: !needs_redstone,
            track_output: packet.track_output,
            timing: Some(CommandBlockTiming::new(
                packet.tick_delay,
                packet.execute_on_first_tick,
            )),
        },
    ) {
        player.update_last_action_time();
    }
}

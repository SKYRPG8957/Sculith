use super::{Arc, Block, CommandBlockMode, JavaClient, Player, SSetCommandBlock, TextComponent};
use crate::block::blocks::command::{CommandBlock, CommandBlockEdit};
use crate::block::entities::command_block::CommandBlockEntity;

impl JavaClient {
    pub fn handle_set_command_block(&self, player: &Arc<Player>, command: &SSetCommandBlock<'_>) {
        if !player.can_use_game_master_blocks() {
            return;
        }
        let world = player.world();
        let block = match CommandBlockMode::try_from(command.mode) {
            Ok(CommandBlockMode::Impulse) => &Block::COMMAND_BLOCK,
            Ok(CommandBlockMode::Repeating) => &Block::REPEATING_COMMAND_BLOCK,
            Ok(CommandBlockMode::Chain) => &Block::CHAIN_COMMAND_BLOCK,
            Err(()) => {
                if world
                    .get_block_entity(&command.pos)
                    .is_some_and(|entity| entity.resource_location() == CommandBlockEntity::ID)
                {
                    self.try_kick(&TextComponent::text("Invalid Command block mode"));
                }
                return;
            }
        };
        if CommandBlock::apply_edit(
            &world,
            command.pos,
            CommandBlockEdit {
                block,
                command: command.command,
                conditional: command.is_conditional(),
                automatic: command.is_automatic(),
                track_output: command.track_output(),
                timing: None,
            },
        ) {
            player.send_system_message(&TextComponent::text(format!(
                "Command set: {}",
                command.command
            )));
        }
    }
}

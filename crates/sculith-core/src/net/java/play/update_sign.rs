#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    pub fn handle_sign_update(&self, player: &Player, sign_data: &SUpdateSign<'_>) {
        // `ServerGamePacketListenerImpl#updateSignText` resets the action time before validating.
        player.update_last_action_time();

        let world = player.get_entity().world.load_full();
        // Vanilla checks the chunk before looking up the block entity. The reusable
        // `may_update_text` gate repeats this for the Bedrock path, which has no pre-check.
        if !world
            .level
            .is_chunk_loaded(&sign_data.location.chunk_position())
        {
            return;
        }

        let Some(block_entity) = world.get_block_entity(&sign_data.location) else {
            return;
        };
        let lines = [
            Box::<str>::from(sign_data.line_1),
            Box::<str>::from(sign_data.line_2),
            Box::<str>::from(sign_data.line_3),
            Box::<str>::from(sign_data.line_4),
        ];
        crate::block::entities::sign::submit_sign_text(
            &world,
            player,
            &block_entity,
            [(sign_data.is_front_text, lines)],
        );
    }
}

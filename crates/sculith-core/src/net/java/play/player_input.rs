#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    pub fn handle_player_input(
        &self,
        player: &Arc<Player>,
        input: &SPlayerInput,
        server: &Arc<Server>,
    ) {
        player.apply_player_input_for(
            server,
            crate::entity::player::PlayerInput::from_bits_retain(input.input),
        );
    }
}

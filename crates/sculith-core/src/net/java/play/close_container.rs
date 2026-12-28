use super::{Arc, JavaClient, Player};
use sculith_protocol::java::server::play::SCloseContainer;

impl JavaClient {
    pub fn handle_close_container(&self, player: &Arc<Player>, packet: &SCloseContainer) {
        if let Ok(id) = u8::try_from(packet.window_id.0) {
            player.close_screen_if_current(Some(id));
        }
    }
}

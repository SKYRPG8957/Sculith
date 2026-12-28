#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::bedrock::client::container_open::{
    COMMAND_BLOCK_CONTAINER_TYPE, COMMAND_BLOCK_EDITOR_ID,
};

impl BedrockClient {
    pub fn handle_container_close(&self, player: &Arc<Player>, packet: &SContainerClose) {
        if packet.container_id == COMMAND_BLOCK_EDITOR_ID
            && packet.container_type == COMMAND_BLOCK_CONTAINER_TYPE
        {
            return;
        }
        if packet.container_id == 0 || packet.container_id == 0xff {
            self.inventory_opened.store(false, Ordering::Relaxed);
        }
        // Bedrock sends 0xff when it rejected the open (for example, chat
        // took focus). All other replies identify one particular window.
        let expected = (packet.container_id != 0xff).then_some(packet.container_id);
        let closed = player.close_screen_if_current(expected);

        self.try_enqueue_client_packet(&SContainerClose {
            container_id: packet.container_id,
            container_type: packet.container_type,
            server_initiated_close: false,
        });

        if closed {
            self.resend_player_inventory(player);
        }
    }
}

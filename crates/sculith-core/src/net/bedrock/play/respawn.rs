use crate::net::bedrock::rejoin_respawn;
use sculith_protocol::bedrock::server::RespawnState;

#[allow(clippy::wildcard_imports)]
use super::*;

impl BedrockClient {
    pub fn handle_respawn(&self, player: &Arc<Player>, packet: &SRespawn) {
        if packet.state != RespawnState::ClientReadyToSpawn
            || !player.living_entity.is_dead_or_dying()
            || rejoin_respawn::defer_ready(self, player)
        {
            return;
        }

        self.try_enqueue_client_packet(&player.bedrock_respawn_packet(RespawnState::ReadyToSpawn));
    }

    pub(crate) fn resume_bedrock_manual_respawn(
        &self,
        player: &Arc<Player>,
        ready: bool,
        action: bool,
    ) {
        if self.is_closed() || !player.living_entity.is_dead_or_dying() {
            return;
        }
        if ready {
            self.try_enqueue_client_packet(
                &player.bedrock_respawn_packet(RespawnState::ReadyToSpawn),
            );
        }
        if action {
            player.request_client_respawn();
        }
    }
}

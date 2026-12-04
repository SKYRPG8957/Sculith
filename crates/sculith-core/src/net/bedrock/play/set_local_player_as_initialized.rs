#[allow(clippy::wildcard_imports)]
use super::*;
use crate::net::bedrock::rejoin_respawn::{self, RejoinPhase};
use sculith_protocol::bedrock::client::modal_form_request::CModalFormRequest;

const MAX_JOIN_FORMS: usize = 10;
const MAX_JOIN_FORM_BYTES: usize = 32_768;

impl BedrockClient {
    /// Opens an edition-specific plugin form, deferring it during the initial loading screen.
    pub async fn send_plugin_form(&self, form: serde_json::Value) -> Result<u32, &'static str> {
        let id = self
            .allocate_form_id()
            .ok_or("Form IDs exhausted for this connection")?;
        let packet = CModalFormRequest {
            form_id: VarUInt(id),
            form_ui_json: CModalFormRequest::encode_plugin_form(form),
        };
        if self.is_current_protocol() {
            let mut waiting = self
                .activity
                .join_forms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(waiting) = waiting.as_mut() {
                if waiting.len() >= MAX_JOIN_FORMS
                    || packet.form_ui_json.len() > MAX_JOIN_FORM_BYTES
                {
                    return Err("Initial Bedrock form queue limit exceeded");
                }
                waiting.push(packet);
                return Ok(id);
            }
        }
        self.send_packet(&packet).await;
        Ok(id)
    }

    pub fn handle_set_local_player_as_initialized(
        &self,
        player: &Arc<Player>,
        packet: &SSetLocalPlayerAsInitialized,
    ) {
        if packet.player_id.0 != player.entity_id() as u64
            || !player.bedrock_spawned.load(Ordering::Acquire)
        {
            return;
        }
        let Some(waiting) = self
            .activity
            .join_forms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            // Subsequent teleports are confirmed by movement at the destination.
            return;
        };
        debug!(
            "Player {} initialized (Runtime ID: {})",
            player.gameprofile.name, packet.player_id.0
        );
        // This is sent when the client has finished loading and rendering the world.
        player.set_client_loaded(true);
        // Resend persisted vitals after the client is ready, even if an earlier
        // pre-spawn update already populated the server's change-tracking cache.
        player.send_health();
        self.send_latency_probe();
        // Packet observers can open another form, so delivery runs outside the lock.
        for packet in waiting {
            self.try_enqueue_client_packet(&packet);
        }
        player.deliver_initial_bedrock_form(self);
        rejoin_respawn::note(self, player, RejoinPhase::Initialized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::{play_input_session, split_raw_packet};
    use sculith_protocol::{Packet, serial::PacketRead};
    use serde_json::json;

    #[tokio::test]
    async fn plugin_forms_wait_for_the_correct_spawn_confirmation() {
        let directory = tempfile::tempdir().unwrap();
        let (_server, world, player, client) = play_input_session(&directory).await;
        let mut outgoing = client
            .outgoing_packet_queue_recv
            .lock()
            .await
            .take()
            .unwrap();
        let form = |title| json!({"type": "form", "title": title, "buttons": [{"text": "OK"}]});
        let first = client.send_plugin_form(form("첫 화면")).await.unwrap();
        let second = client.send_plugin_form(form("두 번째")).await.unwrap();
        assert_eq!([first, second], [0, 1]);
        assert!(outgoing.try_recv().is_err());

        let player_id = player.entity_id() as u64;
        client.handle_set_local_player_as_initialized(
            &player,
            &SSetLocalPlayerAsInitialized {
                player_id: VarULong(player_id + 1),
            },
        );
        assert!(outgoing.try_recv().is_err());

        let initialized = SSetLocalPlayerAsInitialized {
            player_id: VarULong(player_id),
        };
        player.set_client_loaded(false);
        client.handle_set_local_player_as_initialized(&player, &initialized);
        assert!(!player.has_client_loaded());
        assert!(outgoing.try_recv().is_err());

        player.bedrock_spawned.store(true, Ordering::Release);
        client.handle_set_local_player_as_initialized(&player, &initialized);
        assert!(player.has_client_loaded());
        let mut received = Vec::new();
        while let Ok(packet) = outgoing.try_recv() {
            let (id, body) = split_raw_packet(&packet.data).unwrap();
            if i32::from(id) == CModalFormRequest::PACKET_ID {
                let form = CModalFormRequest::read(&mut body.as_ref()).unwrap();
                let json: serde_json::Value = serde_json::from_str(&form.form_ui_json).unwrap();
                assert_eq!(json["elements"][0]["text"], "OK");
                received.push((form.form_id.0, json["title"].as_str().unwrap().to_owned()));
            }
        }
        assert_eq!(
            received,
            [
                (first, "첫 화면".to_owned()),
                (second, "두 번째".to_owned())
            ]
        );
        player.set_client_loaded(false);
        client.handle_set_local_player_as_initialized(&player, &initialized);
        assert!(!player.has_client_loaded());
        assert!(outgoing.try_recv().is_err());
        client.close().await;
        world.level.shutdown().await;
    }
}

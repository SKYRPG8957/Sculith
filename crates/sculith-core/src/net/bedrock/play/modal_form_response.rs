#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::bedrock::server::modal_form_response::{
    FORM_CANCEL_USER_BUSY, SModalFormResponse,
};

impl BedrockClient {
    pub fn handle_modal_form_response(
        &self,
        player: &Arc<Player>,
        server: &Arc<Server>,
        packet: SModalFormResponse<'_>,
    ) {
        let response = packet.json_response.as_deref();
        let busy = packet.form_cancel_reason == Some(FORM_CANCEL_USER_BUSY)
            && response.is_none_or(|value| value.trim() == "null");
        match player.bedrock_form_response(packet.form_id.0, response, busy) {
            crate::entity::player::forms::FormReply::Valid { id, data } => {
                player.fire_form_response(server, id, data);
                return;
            }
            crate::entity::player::forms::FormReply::RetryBedrock { wire_id, delay } => {
                let Some(client) = player.client.bedrock().cloned() else {
                    return;
                };
                let player = Arc::downgrade(player);
                self.spawn_task(async move {
                    tokio::select! {
                        () = client.closing.wait() => {}
                        () = tokio::time::sleep(delay) => {
                            if let Some(player) = player.upgrade() {
                                player.deliver_bedrock_form_retry(&client, wire_id);
                            }
                        }
                    }
                });
                return;
            }
            crate::entity::player::forms::FormReply::Invalid => return,
            crate::entity::player::forms::FormReply::Unhandled => {}
        }
        let mut event =
            crate::plugin::api::events::player::bedrock_form_response::BedrockFormResponseEvent::new(
                player.clone(),
                packet.form_id.0,
                packet
                    .json_response
                    .filter(|data| data != "null")
                    .map(std::borrow::Cow::into_owned),
            );
        server.plugin_manager.fire_blocking(server, &mut event);
    }
}

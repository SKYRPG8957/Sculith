#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::bedrock::server::block_actor_data::SBlockActorData;

fn parse_bedrock_sign_lines(text: &str) -> [Box<str>; 4] {
    let mut lines = [Box::from(""), Box::from(""), Box::from(""), Box::from("")];
    for (i, line) in text.split('\n').take(4).enumerate() {
        lines[i] = Box::from(line);
    }
    lines
}

impl BedrockClient {
    pub fn handle_block_actor_data(&self, player: &Arc<Player>, packet: &SBlockActorData) {
        let id = packet.actor_data_tags.get_string("id").unwrap_or("");
        if id == "Sign" || id == "HangingSign" {
            Self::handle_sign_block_actor_data(player, packet);
        }
    }

    fn handle_sign_block_actor_data(player: &Arc<Player>, packet: &SBlockActorData) {
        player.update_last_action_time();

        let world = player.get_entity().world.load_full();
        let Some(block_entity) = world.get_block_entity(&packet.block_position) else {
            return;
        };
        // Dye and glow are changed by the item interaction.
        let tags = &packet.actor_data_tags;
        let legacy = if tags.get_compound("FrontText").is_none()
            && tags.get_compound("BackText").is_none()
        {
            tags.get_string("Text")
        } else {
            None
        };
        let front = tags
            .get_compound("FrontText")
            .and_then(|f| f.get_string("Text"))
            .or(legacy);
        let back = tags
            .get_compound("BackText")
            .and_then(|f| f.get_string("Text"))
            .or(legacy);
        let edits = [(true, front), (false, back)]
            .into_iter()
            .filter_map(|(side, raw)| raw.map(|text| (side, parse_bedrock_sign_lines(text))));
        crate::block::entities::sign::submit_sign_text(&world, player, &block_entity, edits);
    }
}

#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::bedrock::server::block_actor_data::SBlockActorData;

fn parse_bedrock_sign_lines(text: &str) -> [&str; 4] {
    // Some clients include a final line terminator. Leave any fifth line
    // attached to the fourth so shared validation rejects the entire edit.
    let mut lines = text.strip_suffix('\n').unwrap_or(text).splitn(4, '\n');
    std::array::from_fn(|_| {
        let line = lines.next().unwrap_or_default();
        line.strip_suffix('\r').unwrap_or(line)
    })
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

#[cfg(test)]
mod tests {
    use super::parse_bedrock_sign_lines;

    #[test]
    fn bedrock_lines_preserve_blank_rows_and_expose_extra_lines() {
        assert_eq!(
            parse_bedrock_sign_lines("한글\r\n\r\nthird\r\n넷\r\n"),
            ["한글", "", "third", "넷"]
        );
        assert_eq!(parse_bedrock_sign_lines("one\ntwo"), ["one", "two", "", ""]);
        assert!(parse_bedrock_sign_lines("1\n2\n3\n4\n5")[3].contains('\n'));
    }
}

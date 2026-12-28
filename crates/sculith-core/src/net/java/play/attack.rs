#[allow(clippy::wildcard_imports)]
use super::*;
use crate::entity::boss::ender_dragon::EnderDragonPart;

pub(super) fn attack_target(world: &World, id: i32) -> Option<Arc<dyn EntityBase>> {
    world
        .get_entity_by_id(id)
        .or_else(|| EnderDragonPart::by_id(world, id))
}

impl JavaClient {
    pub fn handle_attack(&self, player: &Arc<Player>, attack: &SAttack, server: &Arc<Server>) {
        if !player.has_client_loaded() {
            return;
        }
        player.update_last_action_time();
        let entity_id = attack.entity_id;
        let player_entity = &player.get_entity();
        let world = player_entity.world.load_full();

        if entity_id.0 == player.entity_id() {
            self.try_kick(&TextComponent::translate_cross(
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED,
                translation::java::MULTIPLAYER_DISCONNECT_INVALID_ENTITY_ATTACKED,
                [],
            ));
            return;
        }

        let Some(target) = attack_target(&world, entity_id.0) else {
            // A removal and an already-sent attack can cross on the wire.
            let _ = server.plugin_manager.fire_blocking_lazy(server, || {
                PlayerInteractUnknownEntityEvent::new(player, entity_id.0, ActionType::Attack)
            });
            return;
        };
        if !player.can_interact_with_entity(target.as_ref(), 1.0) {
            return;
        }
        let mut event = PlayerInteractEntityEvent::new(
            player,
            target,
            ActionType::Attack,
            None,
            player_entity.is_sneaking(),
        );
        server.plugin_manager.fire_blocking(server, &mut event);
        if !event.cancelled && event.action == ActionType::Attack {
            player.attack_from_client(server, &world, &event.target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::mixed_block_session;
    use sculith_data::{entity::EntityType, packet::CURRENT_MC_VERSION};
    use sculith_protocol::{ClientPacket, MultiVersionJavaPacket, RawPacket, ServerPacket};
    use sculith_util::version::JavaMinecraftVersion;

    #[tokio::test]
    async fn attacks_after_an_entity_removal_keep_java_connected()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, [_, java], bedrock_client) = mixed_block_session(&directory).await;
        let client = java.client.java().ok_or("missing test Java connection")?;
        let target = crate::entity::r#type::from_type(
            &EntityType::PIG,
            java.position(),
            &world,
            uuid::Uuid::new_v4(),
        );
        let entity_id = VarInt(target.get_entity().entity_id);
        world.add_entity_silent(target.clone());
        assert!(world.get_entity_by_id(entity_id.0).is_some());
        world.remove_entity(target.as_ref());
        assert!(world.get_entity_by_id(entity_id.0).is_none());

        let mut payload = Vec::new();
        SAttack { entity_id }.write_packet_data(&mut payload, &CURRENT_MC_VERSION)?;
        client
            .handle_play_packet(
                &java,
                &server,
                &RawPacket {
                    id: SAttack::to_id(CURRENT_MC_VERSION),
                    payload: payload.into(),
                },
            )
            .map_err(|err| err.to_string())?;
        assert!(!client.is_closed());

        let version = JavaMinecraftVersion::V_1_21_11;
        let mut payload = Vec::new();
        SInteract {
            entity_id,
            r#type: VarInt(ActionType::Attack as i32),
            target_position: None,
            hand: None,
            sneaking: false,
        }
        .write_packet_data(&mut payload, &version)?;
        let attack = SInteract::read(&mut payload.as_slice(), &version)?;
        client.handle_interact(&java, &attack, &server);
        assert!(!client.is_closed());

        client.handle_attack(
            &java,
            &SAttack {
                entity_id: VarInt(java.entity_id()),
            },
            &server,
        );
        assert!(client.is_closed());

        world.players.store(Arc::default());
        bedrock_client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

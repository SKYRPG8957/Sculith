#[allow(clippy::wildcard_imports)]
use super::*;
use sculith_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::{client::play::CSetContainerSlot, server::play::CreativeSlotEdit},
};

impl JavaClient {
    pub fn handle_set_creative_slot(
        &self,
        player: &Arc<Player>,
        packet: SSetCreativeSlot,
    ) -> Result<(), InventoryError> {
        self.handle_creative_edit(player, CreativeSlotEdit::Apply(packet))
    }

    pub(in crate::net::java) fn handle_creative_edit(
        &self,
        player: &Arc<Player>,
        edit: CreativeSlotEdit,
    ) -> Result<(), InventoryError> {
        if player.gamemode.load() != GameMode::Creative {
            return Err(InventoryError::PermissionError);
        }
        let (slot_id, requested) = match edit {
            CreativeSlotEdit::Apply(packet) => (
                packet.slot,
                Some(
                    packet
                        .clicked_item
                        .to_stack_for_version(&sculith_data::packet::CURRENT_MC_VERSION),
                ),
            ),
            CreativeSlotEdit::UnsupportedSong(slot) => (slot, None),
        };
        let valid_slot = (1..=45).contains(&slot_id);
        let before = valid_slot.then(|| {
            player
                .player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_slot(slot_id as usize)
                .get_cloned_stack()
        });
        let world = player.world();
        let allowed = requested.filter(|stack| {
            (stack.is_empty() || stack.item_count <= stack.get_max_stack_size())
                && player.allow_creative_change(slot_id, stack)
        });
        if let Some(before) = before {
            let (current, revision, changed) = {
                let mut handler = player
                    .player_screen_handler
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let slot = handler.get_slot(slot_id as usize);
                let current = slot.get_cloned_stack();
                if let Some(item_stack) = allowed
                    && Arc::ptr_eq(&world, &player.world())
                    && before.uid == current.uid
                    && before.are_equal(&current)
                {
                    slot.set_stack(item_stack);
                }
                let current = slot.get_cloned_stack();
                handler.set_received_stack(slot_id as usize, current.clone());
                let changed = !before.are_equal(&current);
                (
                    current,
                    handler.get_behaviour().next_revision() as i32,
                    changed,
                )
            };
            if changed {
                player.sync_screen_slot_equipment(slot_id as usize, &current);
            }
            self.try_send_packet(&CSetContainerSlot::new(
                0,
                revision,
                slot_id,
                &ItemStackSerializer::from(current),
            ));
        } else if slot_id < 0
            && let Some(item_stack) = allowed
            && Arc::ptr_eq(&world, &player.world())
            && !item_stack.is_empty()
        {
            player.drop_item(item_stack);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bedrock::mixed_block_session;
    use sculith_util::version::JavaMinecraftVersion::{V_26_3, V_26_4, V_26_4_1};

    #[tokio::test]
    async fn unsupported_pack_song_restores_the_existing_creative_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (_server, world, [_, java], bedrock) = mixed_block_session(&directory).await;
        let client = java.client.java().ok_or("missing Java connection")?;
        java.gamemode.store(GameMode::Creative);
        let stack = ItemStack::new(2, &Item::DIAMOND);
        let slot = || {
            java.player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_slot(36)
                .get_cloned_stack()
        };
        java.player_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_slot(36)
            .set_stack(stack.clone());
        for (version, holder) in [(V_26_3, 23u8), (V_26_4, 24), (V_26_4_1, 24)] {
            client.version.store(version);
            let id = DataComponent::JukeboxPlayable.java_id(version);
            let bytes = [0, 36, 1, 1, 1, 0, id, 1, holder];
            let edit = SSetCreativeSlot::read_for_login(
                &mut bytes.as_slice(),
                version,
                u32::from(holder),
            )?;
            let pending = client.queued_packets_for_test().ok_or("missing queue")?;
            client.handle_creative_edit(&java, edit)?;
            let after = slot();
            assert_eq!(after.uid, stack.uid);
            assert!(after.are_equal(&stack));
            assert_eq!(client.queued_packets_for_test(), Some(pending + 1));
            assert!(!client.is_closed());
        }
        world.players.store(Arc::default());
        bedrock.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

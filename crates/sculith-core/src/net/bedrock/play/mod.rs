use std::{
    num::NonZero,
    sync::{Arc, atomic::Ordering},
};

use sculith_data::{
    data_component_impl::{ConsumableImpl, ConsumeAnimation, EquipmentSlot, FoodImpl},
    item_stack::ItemStack,
};
use sculith_inventory::{
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandler},
};
use sculith_protocol::{
    bedrock::{
        client::{
            chunk_radius_updated::CChunkRadiusUpdated, container_open::CContainerOpen,
            inventory_content::CInventoryContent, inventory_slot::CInventorySlot,
            player_hotbar::CPlayerHotbar, update_block::CUpdateBlock,
        },
        network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
        server::{
            actor_event::{ActorEventID, SActorEvent},
            actor_pick_request::SActorPickRequest,
            animate::{AnimateAction, SAnimate},
            block_pick_request::SBlockPickRequest,
            command_request::SCommandRequest,
            container_close::SContainerClose,
            emote::SEmote,
            emote_list::SEmoteList,
            interact::{Action, SInteract},
            inventory_transaction::{
                TransactionData, WINDOW_ID_ARMOUR, WINDOW_ID_INVENTORY, WINDOW_ID_OFF_HAND,
                WINDOW_ID_UI,
            },
            mob_equipment::SMobEquipment,
            player_action::{PlayerActionType as PlayerAction, SPlayerAction},
            player_auth_input::{InputData, SPlayerAuthInput},
            request_chunk_radius::SRequestChunkRadius,
            respawn::SRespawn,
            set_local_player_as_initialized::SSetLocalPlayerAsInitialized,
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        client::play::{Animation, CEntityAnimation, CSwingArm, CSystemChatMessage},
        server::play::ActionType,
    },
};
use sculith_util::{GameMode, Hand, math::position::BlockPos, text::TextComponent};

use sculith_inventory::Inventory;

use crate::{
    entity::{EntityBase, player::Player},
    net::{DisconnectReason, bedrock::BedrockClient},
    plugin::player::{
        item_held::PlayerItemHeldEvent,
        player_chat::PlayerChatEvent,
        player_interact_entity_event::PlayerInteractEntityEvent,
        player_interact_event::{InteractAction, PlayerInteractEvent},
    },
    server::{Server, seasonal_events},
    world::{BlockBreakingProgress, chunker},
};
use sculith_data::BlockDirection;
use tracing::{debug, info};

/// The offhand is slot 1 of Bedrock's hand container (`HandSlot::Offhand`) in item stack requests
pub(crate) const OFF_HAND_BEDROCK_SLOT: u32 = 1;

const fn map_bedrock_slot_to_screen_handler(window_id: i32, slot: u32) -> Option<usize> {
    match window_id {
        WINDOW_ID_INVENTORY => {
            if slot < 9 {
                // Hotbar: Bedrock 0-8 -> Screen Handler 36-44
                Some(slot as usize + 36)
            } else if slot < 36 {
                // Main Inventory: Bedrock 9-35 -> Screen Handler 9-35
                Some(slot as usize)
            } else {
                None
            }
        }
        WINDOW_ID_ARMOUR => {
            if slot < 4 {
                // Armor: Bedrock 0-3 -> Screen Handler 5-8
                Some(slot as usize + 5)
            } else {
                None
            }
        }
        WINDOW_ID_OFF_HAND => {
            if slot <= OFF_HAND_BEDROCK_SLOT {
                // Offhand: Bedrock slot 1 of the hand container (Mainhand is 0) -> Screen Handler 45
                Some(45)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Bedrock container id, name and slot of a Java player-screen slot, the inverse of
/// [`map_bedrock_slot_to_screen_handler`]. Like Geyser's `PlayerInventoryTranslator`.
pub(crate) const fn bedrock_inventory_slot(
    player_screen_slot: i16,
) -> Option<(u32, ContainerName, u32)> {
    match player_screen_slot {
        5..=8 => Some((
            WINDOW_ID_ARMOUR as u32,
            ContainerName::Armor,
            (player_screen_slot - 5) as u32,
        )),
        9..=35 => Some((
            WINDOW_ID_INVENTORY as u32,
            ContainerName::Inventory,
            player_screen_slot as u32,
        )),
        36..=44 => Some((
            WINDOW_ID_INVENTORY as u32,
            ContainerName::Inventory,
            (player_screen_slot - 36) as u32,
        )),
        45 => Some((
            WINDOW_ID_OFF_HAND as u32,
            ContainerName::Offhand,
            OFF_HAND_BEDROCK_SLOT,
        )),
        _ => None,
    }
}

/// Same as [`bedrock_inventory_slot`] for a `PlayerInventory` index
pub(crate) const fn bedrock_player_inventory_slot(
    index: usize,
) -> Option<(u32, ContainerName, u32)> {
    match index {
        // Hotbar first on both sides
        0..=35 => Some((
            WINDOW_ID_INVENTORY as u32,
            ContainerName::Inventory,
            index as u32,
        )),
        // Feet to head here, head to feet on Bedrock
        36..=39 => bedrock_inventory_slot((44 - index) as i16),
        PlayerInventory::OFF_HAND_SLOT => bedrock_inventory_slot(45),
        _ => None,
    }
}

/// Sends one slot of the Bedrock player's own containers
pub(crate) fn send_bedrock_inventory_slot(
    bedrock: &BedrockClient,
    target: (u32, ContainerName, u32),
    stack: &ItemStack,
) {
    match bedrock.serialize_inventory_slot(target, stack) {
        Ok(packet) => bedrock.try_enqueue_packet(packet),
        Err(error) => tracing::error!("Failed to serialize Bedrock packet: {error}"),
    }
}

const CURSOR_SLOT: (u32, ContainerName, u32) = (WINDOW_ID_UI as u32, ContainerName::Cursor, 0);

fn inventory_content_packet(
    container_id: u32,
    container_name: ContainerName,
    slots: Vec<NetworkItemStackDescriptor>,
) -> CInventoryContent {
    CInventoryContent {
        container_id: VarUInt(container_id),
        slots,
        full_container_name: FullContainerName {
            container_name,
            dynamic_id: None,
        },
        storage_item: NetworkItemStackDescriptor::default(),
    }
}

impl BedrockClient {
    pub(crate) fn inventory_stack(&self, stack: &ItemStack) -> NetworkItemStackDescriptor {
        NetworkItemStackDescriptor::for_protocol(stack, !self.uses_26_70_layout())
    }

    fn serialize_inventory_slot(
        &self,
        (container_id, container_name, slot): (u32, ContainerName, u32),
        stack: &ItemStack,
    ) -> std::io::Result<bytes::Bytes> {
        // Like Geyser, the offhand is always sent as a whole one-item container.
        if container_name == ContainerName::Offhand {
            self.serialize_packet(&inventory_content_packet(
                container_id,
                container_name,
                vec![self.inventory_stack(stack)],
            ))
        } else {
            self.serialize_packet(&CInventorySlot {
                container_id: VarUInt(container_id),
                slot: VarUInt(slot),
                full_container_name: Some(FullContainerName {
                    container_name,
                    dynamic_id: None,
                }),
                storage_item: None,
                item: self.inventory_stack(stack),
            })
        }
    }

    pub(crate) fn encode_player_inventory_slot(
        &self,
        slot: usize,
        stack: &ItemStack,
    ) -> Option<bytes::Bytes> {
        self.serialize_inventory_slot(bedrock_player_inventory_slot(slot)?, stack)
            .ok()
    }
}

pub(crate) fn send_bedrock_cursor_stack(bedrock: &BedrockClient, stack: &ItemStack) {
    send_bedrock_inventory_slot(bedrock, CURSOR_SLOT, stack);
}

pub mod actor_event;
pub mod animate;
pub mod block_actor_data;
pub mod chat_command;
pub mod chat_message;
pub(super) mod command_block;
pub mod container_close;
pub mod emote;
pub mod emote_list;
pub mod interaction;
pub mod inventory_action;
pub mod item_stack_request;
mod legacy_inventory;
pub mod mob_equipment;
pub mod modal_form_response;
pub mod network_stack_latency;
pub mod pick_item;
pub mod player_action;
pub mod player_auth_input;
pub mod player_block_action;
pub mod player_hotbar;
pub(crate) mod player_inventory;
mod regional_block_use;
pub mod request_ability;
pub mod request_chunk_radius;
pub mod respawn;
pub mod set_local_player_as_initialized;
pub mod stonecutter;

#[cfg(test)]
mod tests {
    use super::{
        ContainerName, OFF_HAND_BEDROCK_SLOT, WINDOW_ID_ARMOUR, WINDOW_ID_OFF_HAND,
        bedrock_inventory_slot, bedrock_player_inventory_slot, map_bedrock_slot_to_screen_handler,
    };

    #[test]
    fn player_screen_slots_round_trip_through_bedrock() {
        for slot in 0..=45 {
            let Some((container_id, _, bedrock_slot)) = bedrock_inventory_slot(slot) else {
                // The crafting grid has no Bedrock inventory slot
                assert!(slot < 5);
                continue;
            };
            assert_eq!(
                map_bedrock_slot_to_screen_handler(container_id as i32, bedrock_slot),
                Some(slot as usize)
            );
        }
    }

    #[test]
    fn player_inventory_slots_map_to_bedrock_containers() {
        assert_eq!(
            bedrock_player_inventory_slot(4),
            Some((0, ContainerName::Inventory, 4))
        );
        // Chest
        assert_eq!(
            bedrock_player_inventory_slot(38),
            Some((WINDOW_ID_ARMOUR as u32, ContainerName::Armor, 1))
        );
        // Head
        assert_eq!(
            bedrock_player_inventory_slot(39),
            Some((WINDOW_ID_ARMOUR as u32, ContainerName::Armor, 0))
        );
        assert_eq!(
            bedrock_player_inventory_slot(40),
            Some((
                WINDOW_ID_OFF_HAND as u32,
                ContainerName::Offhand,
                OFF_HAND_BEDROCK_SLOT
            ))
        );
    }
}

pub mod advancement;
mod beacon_payment;
mod cartography;
pub(crate) mod chunk_delivery;
pub mod client_move;
pub mod client_push;
mod creative;
mod experience;
mod experience_pickup;
mod flight;
pub mod forms;
mod item_use;
pub(crate) mod maps;
mod merchant;
mod merchant_inputs;
mod move_check;
pub(crate) use merchant::MerchantDrop;
mod picking;
pub(crate) mod respawn;
pub(crate) use respawn::bedrock_dimension_id;
mod shoulders;
mod smithing;
pub mod statistics;
mod storage_click;
pub(crate) mod world_transfer;

pub(crate) use client_move::PlayerInput;
pub use client_move::{ClientMove, ClientMoveOutcome};
pub(crate) use item_use::ItemUseSnapshot;

use core::f32;
use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering,
};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::entity::attributes::{Modifier, ModifierOperation};
use crate::entity::particles::send_particle;
use crate::entity::passive::abstract_horse::player_jump_pending_scale;
use crate::net::bedrock::rejoin_respawn::{self, RejoinPhase};
use crate::plugin::api::events::block::block_damage::BlockDamageEvent;
use crate::plugin::api::events::enchantment::{EnchantItemEvent, PrepareItemEnchantEvent};
use crate::world::scoreboard::{BedrockScoreboard, Scoreboard, bedrock_hud};
use advancement::PlayerAdvancement;
use crossbeam::channel::Receiver;
use crossbeam::queue::SegQueue;
use sculith_config::PVPConfig;
use sculith_data::dimension::Dimension;
use sculith_data::fluid::Fluid;
use sculith_inventory::Inventory;
use sculith_inventory::player::ender_chest_inventory::EnderChestInventory;
use sculith_protocol::RawPacket;
use sculith_protocol::bedrock::client::set_time::CSetTime;
use sculith_protocol::bedrock::client::set_title::{CSetTitle, TitleType as BedrockTitleType};
use sculith_protocol::bedrock::client::update_abilities::{Ability, CUpdateAbilities};
use sculith_protocol::bedrock::client::{
    CSetActorMotion, CommandPermissionLevel, PlayerPermissionLevel, SerializedAbilitiesData,
};
use sculith_protocol::bedrock::client::{
    SerializedAbilitiesDataSerializedLayer,
    add_player::CAddPlayer,
    common::BuildPlatform,
    move_player::CMovePlayer as CBedrockMovePlayer,
    player_list::{CPlayerList, PlayerListEntry},
    set_actor_data::{MetadataValue, PropertySyncData, entity_data_flag, entity_data_key},
    update_attributes::{
        AttributeData as BedrockAttribute, CUpdateAttributes as CBedrockAttributes,
    },
};
use sculith_protocol::bedrock::server::{
    respawn::{RespawnState, SRespawn as SBedrockRespawn},
    text::{SText, TextPacketType},
};
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_util::arc_cell::ArcCell;
use sculith_util::atomic_cell::AtomicCell;
use sculith_util::translation::Locale;
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::chunk::ChunkData;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum CustomScoreboard {
    Java(Scoreboard),
    Bedrock(BedrockScoreboard),
}

impl From<Scoreboard> for CustomScoreboard {
    fn from(sb: Scoreboard) -> Self {
        Self::Java(sb)
    }
}

impl From<BedrockScoreboard> for CustomScoreboard {
    fn from(sb: BedrockScoreboard) -> Self {
        Self::Bedrock(sb)
    }
}

#[derive(Copy, Clone)]
pub struct JavaPlayer<'a>(pub &'a Player);

impl JavaPlayer<'_> {
    pub async fn send_packet<C: sculith_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.0.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    pub async fn send_custom_payload(&self, channel: &str, data: &[u8]) {
        let packet = CCustomPayload::new(channel, data);
        self.send_packet(&packet).await;
    }

    pub fn send_stats(&self) {
        self.0.send_stats();
    }

    pub fn set_scoreboard(&self, scoreboard: Option<Scoreboard>) {
        *self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            scoreboard.map(CustomScoreboard::Java);
        self.0.send_scoreboard();
    }

    pub fn reset_scoreboard(&self) {
        self.set_scoreboard(None);
    }

    pub fn get_scoreboard(&self) -> Option<Scoreboard> {
        let guard = self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref() {
            Some(sb.clone())
        } else {
            None
        }
    }
}

#[derive(Copy, Clone)]
pub struct BedrockPlayer<'a>(pub &'a Player);

impl BedrockPlayer<'_> {
    pub async fn send_packet<P: sculith_protocol::BClientPacket + Sync>(&self, packet: &P) {
        if let ClientPlatform::Bedrock(client) = self.0.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    pub fn set_scoreboard(&self, scoreboard: Option<BedrockScoreboard>) {
        *self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            scoreboard.map(CustomScoreboard::Bedrock);
        self.0.send_scoreboard();
    }

    pub fn reset_scoreboard(&self) {
        self.set_scoreboard(None);
    }

    pub fn get_scoreboard(&self) -> Option<BedrockScoreboard> {
        let guard = self
            .0
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Bedrock(sb)) = guard.as_ref() {
            Some(sb.clone())
        } else {
            None
        }
    }

    #[must_use]
    pub fn get_team(&self) -> Option<crate::world::scoreboard::Team> {
        self.0.get_team()
    }

    #[must_use]
    pub fn client_data(&self) -> Option<Arc<sculith_protocol::bedrock::server::login::ClientData>> {
        if let ClientPlatform::Bedrock(client) = self.0.client.as_ref() {
            let data = client.client_data.load();
            (**data).clone()
        } else {
            None
        }
    }

    #[must_use]
    pub fn device_os(&self) -> Option<i32> {
        self.client_data().map(|d| d.device_os)
    }

    #[must_use]
    pub fn device_id(&self) -> Option<String> {
        self.client_data().map(|d| d.device_id.clone())
    }

    #[must_use]
    pub fn device_model(&self) -> Option<String> {
        self.client_data().map(|d| d.device_model.clone())
    }

    #[must_use]
    pub fn game_version(&self) -> Option<String> {
        self.client_data().map(|d| d.game_version.clone())
    }

    #[must_use]
    pub fn language_code(&self) -> Option<String> {
        self.client_data().map(|d| d.language_code.clone())
    }

    #[must_use]
    pub fn current_input_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.current_input_mode)
    }

    #[must_use]
    pub fn default_input_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.default_input_mode)
    }

    #[must_use]
    pub fn ui_profile(&self) -> Option<i32> {
        self.client_data().map(|d| d.ui_profile)
    }

    #[must_use]
    pub fn gui_scale(&self) -> Option<i32> {
        self.client_data().map(|d| d.gui_scale)
    }

    #[must_use]
    pub fn max_view_distance(&self) -> Option<i32> {
        self.client_data().map(|d| d.max_view_distance)
    }

    #[must_use]
    pub fn memory_tier(&self) -> Option<i32> {
        self.client_data().map(|d| d.memory_tier)
    }

    #[must_use]
    pub fn graphics_mode(&self) -> Option<i32> {
        self.client_data().map(|d| d.graphics_mode)
    }
}
use crate::net::bedrock::play::item_stack_request::BEACON_PAYMENT_SLOT;
use crate::net::bedrock::play::{
    bedrock_inventory_slot, bedrock_player_inventory_slot, send_bedrock_cursor_stack,
    send_bedrock_inventory_slot,
};
use sculith_data::attributes::Attributes;
use sculith_data::block_properties::HorizontalFacing;
use sculith_data::damage::DamageScaling;
use sculith_data::damage::DamageType;
use sculith_data::data_component_impl::{AttributeModifiersImpl, EnchantmentsImpl, Operation};
use sculith_data::data_component_impl::{
    BlocksAttacksImpl, EquipmentSlot, EquippableImpl, GliderImpl, ToolImpl, WeaponImpl,
};
use sculith_data::effect::StatusEffect;
use sculith_data::entity::{EntityPose, EntityStatus, EntityType, MovementEmission};
use sculith_data::item_stack::{DamageResult, ItemStack};
use sculith_data::particle::Particle;
use sculith_data::sound::{Sound, SoundCategory};
use sculith_data::statistic::StatisticCategory;
use sculith_data::tag::Taggable;
use sculith_data::{
    Block, BlockState, BlockStateId, Enchantment, screen::WindowType, tag, translation,
};
use sculith_inventory::beacon_screen_handler::BeaconScreenHandler;
use sculith_inventory::cartography_table_screen_handler::CartographyTableScreenHandler;
use sculith_inventory::crafting::crafting_inventory::CraftingInventory;
use sculith_inventory::double::DoubleInventory;
use sculith_inventory::generic_container_screen_handler::GenericContainerScreenHandler;
use sculith_inventory::merchant::merchant_screen_handler::{MerchantScreenHandler, TradeRewards};
use sculith_inventory::mount_screen_handler::MountScreenHandler;
use sculith_inventory::player::{
    player_inventory::PlayerInventory, player_screen_handler::PlayerScreenHandler,
};
use sculith_inventory::screen_handler::{
    ClickType, InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenHandlerFactory,
    ScreenHandlerListener, SharedScreenHandler,
};
use sculith_inventory::slot::Slot;
use sculith_inventory::smithing_table_screen_handler::SmithingTableScreenHandler;
use sculith_inventory::sync_handler::SyncHandler;
use sculith_macros::send_cancellable;
use sculith_nbt::compound::NbtCompound;
use sculith_nbt::tag::NbtTag;
use sculith_protocol::IdOr;
use sculith_protocol::SoundEvent;
use sculith_protocol::bedrock::client::container_open::CContainerOpen;
use sculith_protocol::bedrock::client::{CUpdateEquip, HORSE_CONTAINER_TYPE};
use sculith_protocol::bedrock::server::actor_event::{ActorEventID, SActorEvent};
use sculith_protocol::codec::var_int::VarInt;
use sculith_protocol::codec::var_long::VarLong;
use sculith_protocol::codec::var_ulong::VarULong;
use sculith_protocol::java::client::play::{
    Animation, CAcknowledgeBlockChange, CActionBar, CAwardStats, CBlockUpdate, CChangeDifficulty,
    CCloseContainer, CCombatDeath, CCustomPayload, CDisguisedChatMessage, CEntityAnimation,
    CEntityVelocity, CGameEvent, CHurtAnimation, CItemCooldown, COpenBook, COpenMountScreen,
    COpenScreen, COpenSignEditor, CParticle, CPlayServerLinks, CPlayerAbilities, CPlayerInfoUpdate,
    CPlayerPosition, CPlayerSpawnPosition, CRespawn, CSetCamera, CSetContainerContent,
    CSetContainerProperty, CSetContainerSlot, CSetCursorItem, CSetHealth, CSetPlayerInventory,
    CSetSelectedSlot, CSoundEffect, CStopSound, CSubtitle, CSystemChatMessage, CTabList,
    CTitleAnimation, CTitleText, CUnloadChunk, CUpdateMobEffect, CUpdateTime, GameEvent,
    PlayerAction, PlayerInfoFlags, PlayerSpawnData, PreviousMessage, Statistic,
};
use sculith_protocol::java::server::play::{
    SClickSlot, SContainerButtonClick, SRenameItem, SlotActionType,
};
use sculith_util::identifier::Identifier;
use sculith_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use sculith_util::permission::PermissionLvl;
use sculith_util::resource_location::ResourceLocation;
use sculith_util::text::TextComponent;
use sculith_util::text::click::ClickEvent;
use sculith_util::text::color::NamedColor;
use sculith_util::text::hover::HoverEvent;
use sculith_util::{Difficulty, GameMode, Hand};
use sculith_world::biome;
use sculith_world::cylindrical_chunk_iterator::Cylindrical;
use sculith_world::world::BlockFlags;

use crate::block;
use crate::block::blocks::{chests::paired_chest_for_inventory, straw_bed::StrawBedBlock};
use crate::block::entities::beacon::BeaconBlockEntity;
use crate::command::context::command_source::CommandSource;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::{CommandSender, client_suggestions};
use crate::data::SaveJSONConfiguration;
use crate::log_at_level;
use crate::net::{ClientPlatform, GameProfile};
use crate::net::{DisconnectReason, PlayerConfig};
use crate::plugin::api::events::entity::horse_jump::HorseJumpEvent;
use crate::plugin::player::inventory_interact::InventoryClickEvent;
use crate::plugin::player::player_change_world::PlayerChangeWorldEvent;
use crate::plugin::player::player_gamemode_change::PlayerGamemodeChangeEvent;
use crate::plugin::player::player_permission_check::PlayerPermissionCheckEvent;
use crate::plugin::player::player_teleport::PlayerTeleportEvent;
use crate::plugin::server::packet::PacketSentEvent;
use crate::server::{
    Server, StorageTransferError, TickDeadline, player_commands::PlayerCommandIngress,
};
use crate::world::{BlockBreakingProgress, World, chunker::ViewPublication};
use bytes::Bytes;

use super::boss::ender_dragon::{EnderDragonEntity, EnderDragonPart};
use super::breath::BreathManager;
use super::combat::{
    self, AttackType, can_smash_attack, mace_smash_damage_bonus, mace_smash_knockback,
    player_attack_sound,
};
use super::hunger::HungerManager;
use super::item::ItemEntity;
use super::living::LivingEntity;
use super::mob::warden_spawn_tracker::WardenSpawnTracker;
use super::{Entity, EntityBase, GearDamage, NBTStorage, NBTStorageInit};
use sculith_data::potion::Effect;
const MAX_CACHED_SIGNATURES: u8 = 128; // Vanilla: 128
const MAX_PREVIOUS_MESSAGES: u8 = 20; // Vanilla: 20

const PERSONAL_CRAFTING_INPUTS_TAG: &str = "SculithCraftingInputs";

fn write_personal_crafting_inputs(nbt: &mut NbtCompound, inputs: &[ItemStack]) {
    let items: Vec<_> = inputs
        .iter()
        .enumerate()
        .filter(|(_, stack)| !stack.is_empty())
        .map(|(index, stack)| {
            let mut item = NbtCompound::new();
            item.put_byte("Slot", index as i8);
            stack.write_item_stack(&mut item);
            NbtTag::Compound(item)
        })
        .collect();
    if !items.is_empty() {
        nbt.put(PERSONAL_CRAFTING_INPUTS_TAG, NbtTag::List(items));
    }
}

fn read_personal_crafting_inputs(nbt: &NbtCompound, inputs: &mut [ItemStack]) {
    inputs.fill_with(|| ItemStack::EMPTY.clone());
    if let Some(items) = nbt.get_list(PERSONAL_CRAFTING_INPUTS_TAG) {
        for tag in items {
            if let Some(item) = tag.extract_compound()
                && let Some(slot) = item.get_byte("Slot")
                && let Ok(index) = usize::try_from(slot)
                && let Some(input) = inputs.get_mut(index)
                && let Some(stack) = ItemStack::read_item_stack(item)
            {
                *input = stack;
            }
        }
    }
}

fn write_root_vehicle(nbt: &mut NbtCompound, uuid: Uuid) {
    let value = uuid.as_u128();
    let mut root_vehicle = NbtCompound::new();
    root_vehicle.put(
        "Attach",
        NbtTag::IntArray(vec![
            (value >> 96) as i32,
            (value >> 64) as i32,
            (value >> 32) as i32,
            value as i32,
        ]),
    );
    nbt.put("RootVehicle", NbtTag::Compound(root_vehicle));
}

fn read_root_vehicle(nbt: &NbtCompound) -> Option<Uuid> {
    let root_vehicle = nbt.get_compound("RootVehicle")?;
    let uuid = if let Some([most, more, less, least]) = root_vehicle.get_int_array("Attach") {
        [*most, *more, *less, *least]
    } else {
        let [most, more, less, least] = root_vehicle.get_list("Attach")? else {
            return None;
        };
        [
            most.extract_int()?,
            more.extract_int()?,
            less.extract_int()?,
            least.extract_int()?,
        ]
    };

    Some(Uuid::from_u128(
        (uuid[0] as u32 as u128) << 96
            | (uuid[1] as u32 as u128) << 64
            | (uuid[2] as u32 as u128) << 32
            | uuid[3] as u32 as u128,
    ))
}

fn encode_saved_world_root(root: &Path) -> Option<String> {
    let root_name = root.to_str()?;
    Some(if root.is_absolute() {
        root_name.to_owned()
    } else {
        root_name.replace(std::path::MAIN_SEPARATOR, "/")
    })
}

fn write_last_death_location(nbt: &mut NbtCompound, dimension: &ResourceLocation, pos: &BlockPos) {
    let mut death_compound = NbtCompound::new();
    death_compound.put_string("dimension", dimension.clone());
    death_compound.put("pos", NbtTag::IntArray(vec![pos.0.x, pos.0.y, pos.0.z]));
    nbt.put_compound("LastDeathLocation", death_compound);
}

fn read_last_death_location(nbt: &NbtCompound) -> Option<(ResourceLocation, BlockPos)> {
    let death = nbt.get_compound("LastDeathLocation")?;
    let dimension_str = death.get_string("dimension")?;
    Identifier::try_from(dimension_str).ok()?;
    let dimension = dimension_str.to_string();
    let pos = if let Some(pos_array) = death.get_int_array("pos")
        && pos_array.len() >= 3
    {
        BlockPos(Vector3::new(pos_array[0], pos_array[1], pos_array[2]))
    } else {
        let list = death.get_list("pos")?;
        let [x, y, z] = list else { return None };
        BlockPos(Vector3::new(
            x.extract_int()?,
            y.extract_int()?,
            z.extract_int()?,
        ))
    };
    Some((dimension, pos))
}

pub const DATA_VERSION: i32 = 5023; // 26.3

/// Food exhaustion applied for every block a player mines.
///
/// Vanilla: `Block#playerDestroy` calls `player.causeFoodExhaustion(0.005F)`.
/// `ServerPlayerGameMode#destroyBlock` only reaches `playerDestroy` for
/// non-creative players holding a tool that can harvest the block, so callers
/// must apply the same gating.
pub const MINE_BLOCK_EXHAUSTION: f32 = 0.005; // Vanilla: 0.005F

#[derive(Clone, Copy)]
pub(crate) struct BedrockMiningTool {
    pub(crate) slot: usize,
    pub(crate) stack_uid: NonZero<i32>,
}

const fn bedrock_container_slot(
    window_type: Option<WindowType>,
    slot_idx: usize,
) -> Option<(sculith_protocol::bedrock::network_item::ContainerName, u8)> {
    use sculith_protocol::bedrock::network_item::ContainerName;
    match window_type {
        Some(WindowType::Crafting) => match slot_idx {
            0 => Some((ContainerName::CreatedOutput, 0)),
            1..=9 => Some((ContainerName::CraftingInput, (32 + slot_idx - 1) as u8)),
            _ => None,
        },
        Some(WindowType::Furnace) => match slot_idx {
            0 => Some((ContainerName::FurnaceIngredient, 0)),
            1 => Some((ContainerName::FurnaceFuel, 1)),
            2 => Some((ContainerName::FurnaceResult, 2)),
            _ => None,
        },
        Some(WindowType::BlastFurnace) => match slot_idx {
            0 => Some((ContainerName::BlastFurnaceIngredient, 0)),
            1 => Some((ContainerName::FurnaceFuel, 1)),
            2 => Some((ContainerName::FurnaceResult, 2)),
            _ => None,
        },
        Some(WindowType::Smoker) => match slot_idx {
            0 => Some((ContainerName::SmokerIngredient, 0)),
            1 => Some((ContainerName::FurnaceFuel, 1)),
            2 => Some((ContainerName::FurnaceResult, 2)),
            _ => None,
        },
        Some(WindowType::BrewingStand) => match slot_idx {
            0..=2 => Some((ContainerName::BrewingStandResult, slot_idx as u8)),
            3 => Some((ContainerName::BrewingStandInput, 3)),
            4 => Some((ContainerName::BrewingStandFuel, 4)),
            _ => None,
        },
        Some(WindowType::Enchantment) => match slot_idx {
            0 => Some((ContainerName::EnchantingInput, 0)),
            1 => Some((ContainerName::EnchantingMaterial, 1)),
            _ => None,
        },
        Some(WindowType::Beacon) => match slot_idx {
            0 => Some((ContainerName::BeaconPayment, BEACON_PAYMENT_SLOT)),
            _ => None,
        },
        Some(WindowType::Anvil) => match slot_idx {
            0 => Some((ContainerName::AnvilInput, 0)),
            1 => Some((ContainerName::AnvilMaterial, 1)),
            2 => Some((ContainerName::AnvilResultPreview, 2)),
            _ => None,
        },
        Some(WindowType::Grindstone) => match slot_idx {
            0 => Some((ContainerName::GrindstoneInput, 0)),
            1 => Some((ContainerName::GrindstoneAdditional, 1)),
            2 => Some((ContainerName::GrindstoneResultPreview, 2)),
            _ => None,
        },
        Some(WindowType::Stonecutter) => match slot_idx {
            0 => Some((ContainerName::StonecutterInput, 0)),
            1 => Some((ContainerName::StonecutterResultPreview, 1)),
            _ => None,
        },
        Some(WindowType::CartographyTable) => match slot_idx {
            0..=1 => {
                Some(crate::net::bedrock::play::player_inventory::CARTOGRAPHY_INPUTS[slot_idx])
            }
            _ => None,
        },
        Some(WindowType::Loom) => match slot_idx {
            0 => Some((ContainerName::LoomInput, 0)),
            1 => Some((ContainerName::LoomDye, 1)),
            2 => Some((ContainerName::LoomMaterial, 2)),
            3 => Some((ContainerName::LoomResultPreview, 3)),
            _ => None,
        },
        // Bedrock predicts the result from CraftingData. Slot 50 exists only
        // during the request, never as a fourth stored item in the UI.
        Some(WindowType::Smithing) => match slot_idx {
            0..=2 => Some(crate::net::bedrock::play::player_inventory::SMITHING_INPUTS[slot_idx]),
            _ => None,
        },
        Some(WindowType::Merchant) => match slot_idx {
            0 => Some((ContainerName::Trade2Ingredient1, 4)),
            1 => Some((ContainerName::Trade2Ingredient2, 5)),
            2 => Some((ContainerName::Trade2ResultPreview, 50)),
            _ => None,
        },
        Some(
            WindowType::Generic9x1
            | WindowType::Generic9x2
            | WindowType::Generic9x3
            | WindowType::Jukebox
            | WindowType::Generic9x4
            | WindowType::Generic9x5
            | WindowType::Generic9x6
            | WindowType::Generic3x3
            | WindowType::Crafter3x3
            | WindowType::Hopper
            | WindowType::ShulkerBox,
        ) => Some((ContainerName::LevelEntity, slot_idx as u8)),
        Some(WindowType::Lectern) | None => None,
    }
}

/// Bedrock shows one mount equipment slot, then the chest slots from 1.
const fn bedrock_mount_slot(
    equip_slot: usize,
    slot_idx: usize,
) -> Option<(sculith_protocol::bedrock::network_item::ContainerName, u8)> {
    use sculith_protocol::bedrock::network_item::ContainerName;
    if slot_idx == equip_slot {
        Some((ContainerName::HorseEquip, 0))
    } else if slot_idx >= MountScreenHandler::SLOT_INVENTORY_START {
        Some((ContainerName::LevelEntity, (slot_idx - 1) as u8))
    } else {
        None
    }
}

const fn bedrock_slot_window(window: u32, window_type: Option<WindowType>) -> u32 {
    match window_type {
        Some(WindowType::Smithing | WindowType::CartographyTable | WindowType::Beacon) => {
            sculith_protocol::bedrock::server::inventory_transaction::WINDOW_ID_UI as u32
        }
        _ => window,
    }
}

fn bedrock_container_type(window_type: Option<WindowType>, block: Option<&'static Block>) -> u8 {
    match window_type {
        Some(WindowType::Crafting) => 1,
        Some(WindowType::Furnace) => 2,
        Some(WindowType::Enchantment) => 3,
        Some(WindowType::BrewingStand) => 4,
        Some(WindowType::Anvil) => 5,
        Some(WindowType::Generic3x3) => {
            if block == Some(&Block::DROPPER) {
                7
            } else {
                6
            }
        }
        Some(WindowType::Hopper) => 8,
        Some(WindowType::Beacon) => 13,
        Some(WindowType::Merchant) => 15,
        Some(WindowType::Loom) => 24,
        Some(WindowType::Grindstone) => 26,
        Some(WindowType::BlastFurnace) => 27,
        Some(WindowType::Smoker) => 28,
        Some(WindowType::Stonecutter) => 29,
        Some(WindowType::CartographyTable) => 30,
        Some(WindowType::Smithing) => 33,
        Some(WindowType::Crafter3x3) => 36,
        _ => 0,
    }
}

enum StorageClickTarget {
    Slot(Arc<dyn Slot>),
    Cursor(Arc<Mutex<ItemStack>>),
}

impl StorageClickTarget {
    fn stack(&self) -> ItemStack {
        match self {
            Self::Slot(slot) => slot.get_cloned_stack(),
            Self::Cursor(cursor) => cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}

fn storage_click_target(
    handler: &dyn ScreenHandler,
    packet: &SClickSlot,
) -> Option<StorageClickTarget> {
    let storage = handler
        .as_any()
        .downcast_ref::<GenericContainerScreenHandler>()?;
    let behaviour = handler.get_behaviour();
    let storage_size = storage.inventory.size();
    let slot = usize::try_from(packet.slot).ok();
    match packet.mode {
        SlotActionType::QuickMove => behaviour
            .slots
            .get(slot?)
            .filter(|slot| !slot.get_cloned_stack().is_empty())
            .cloned()
            .map(StorageClickTarget::Slot),
        SlotActionType::Pickup | SlotActionType::Swap => slot
            .filter(|&index| index < storage_size)
            .and_then(|index| behaviour.slots.get(index))
            .cloned()
            .map(StorageClickTarget::Slot),
        SlotActionType::PickupAll if packet.button == 0 => {
            let cursor = behaviour
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let storage_slots = behaviour.slots.get(..storage_size)?;
            (!cursor.is_empty()
                && cursor.item_count < cursor.get_max_stack_size()
                && storage_slots.iter().any(|slot| {
                    slot.get_cloned_stack()
                        .are_items_and_components_equal(&cursor)
                }))
            .then(|| StorageClickTarget::Cursor(behaviour.cursor_stack.clone()))
        }
        SlotActionType::QuickCraft
            if (packet.button & 3) == 2
                && behaviour
                    .drag_slots
                    .iter()
                    .any(|&index| (index as usize) < storage_size) =>
        {
            Some(StorageClickTarget::Cursor(behaviour.cursor_stack.clone()))
        }
        _ => None,
    }
}

/// Represents a Minecraft player entity.
///
/// A `Player` is a special type of entity that represents a human player connected to the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemCooldown {
    pub start_tick: i32,
    pub duration: i32,
}

impl ItemCooldown {
    pub(crate) fn remaining_at(self, tick: i32) -> Option<i32> {
        let remaining = self
            .duration
            .saturating_sub(tick.wrapping_sub(self.start_tick));
        (remaining > 0).then_some(remaining)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerWeather {
    Clear,
    Downfall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpamType {
    Chat,
    Command,
}

/// Terrain can stay anchored while simulation follows the player's actual chunk.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct HeldChunkTickets {
    pub(crate) view: Option<(Vector2<i32>, i8)>,
    pub(crate) simulation: Option<(Vector2<i32>, i8)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandCatalogRefresh {
    Idle,
    Requested,
    Sending,
}

#[repr(C)]
pub struct Player {
    /// The underlying living entity object that represents the player.
    pub living_entity: LivingEntity,
    /// The player's game profile information, including their username and UUID.
    pub gameprofile: GameProfile,
    /// The client connection associated with the player.
    pub client: Arc<ClientPlatform>,
    /// The player's inventory.
    pub inventory: Arc<PlayerInventory>,
    /// The player's `EnderChest` inventory.
    pub ender_chest_inventory: Arc<EnderChestInventory>,
    /// The player's configuration settings. Changes when the player changes their settings.
    pub config: ArcCell<PlayerConfig>,
    forms: std::sync::Mutex<forms::FormSession>,
    /// The player's current gamemode (e.g., Survival, Creative, Adventure).
    pub gamemode: AtomicCell<GameMode>,
    /// The player's previous gamemode
    pub previous_gamemode: AtomicCell<Option<GameMode>>,
    /// The entity ID of the entity that the player is currently spectating/camera targeting.
    pub camera_target_id: AtomicCell<Option<i32>>,
    /// The player's spawnpoint
    pub respawn_point: std::sync::Mutex<Option<RespawnPoint>>,
    /// The player's last death location (vanilla `ServerPlayer.lastDeathLocation`).
    pub last_death_location: std::sync::Mutex<Option<(ResourceLocation, BlockPos)>>,
    /// The player's sleep status
    pub sleeping_since: AtomicCell<Option<u8>>,
    /// Head position of the bed the player is currently sleeping in.
    pub sleeping_bed_pos: AtomicCell<Option<BlockPos>>,
    /// Whether the player is ignored when calculating the percentage of sleeping players needed to skip the night.
    pub sleeping_ignored: AtomicBool,
    /// Manages the player's breath level
    pub breath_manager: BreathManager,
    /// Manages the player's hunger level.
    pub hunger_manager: HungerManager,
    /// The ID of the currently open container (if any).
    pub open_container: AtomicCell<Option<u64>>,
    /// The block position of the currently open container screen (if any).
    pub open_container_pos: AtomicCell<Option<BlockPos>>,
    /// Sync id and Bedrock equipment slot of an open mount screen.
    bedrock_mount_screen: AtomicCell<Option<(u8, usize)>>,
    /// The village position where Raid Omen was triggered.
    pub raid_omen_position: AtomicCell<Option<BlockPos>>,
    /// Starting position when riding a vehicle in lava (for advancement tracking).
    pub entered_lava_pos: AtomicCell<Option<Vector3<f64>>>,
    /// The item currently being held by the player.
    pub carried_item: Mutex<Option<ItemStack>>,
    /// The player's abilities and special powers.
    ///
    /// This field represents the various abilities that the player possesses, such as flight, invulnerability, and other special effects.
    ///
    /// **Note:** When the `abilities` field is updated, the server should send a `send_abilities_update` packet to the client to notify them of the changes.
    pub abilities: std::sync::Mutex<Abilities>,
    /// Player statistics
    pub stats: std::sync::Mutex<statistics::Statistics>,
    /// The current stage of block destruction of the block the player is breaking.
    pub current_block_destroy_stage: AtomicI32,
    /// The per-tick block destruction progress last sent to Bedrock clients.
    pub current_block_breaking_speed: AtomicU32,
    /// The held item's Efficiency level last synced to the client via the `mining_efficiency`
    /// attribute. -1 means never synced
    pub synced_mining_efficiency_level: AtomicI32,
    /// Indicates if the player is currently mining a block.
    pub mining: AtomicBool,
    pub start_mining_time: AtomicI32,
    pub tick_counter: AtomicI32,
    /// Bounds the distance which the client may report per tick.
    move_budget: Mutex<move_check::MoveBudget>,
    flight_time: flight::FlightTime,
    map_views: maps::MapViews,
    pub mining_pos: Mutex<BlockPos>,
    /// Vanilla `hasDelayedDestroy`: a finish below the progress threshold continues in tick.
    pub has_delayed_destroy: AtomicBool,
    /// Position of the block being broken by vanilla's delayed destroy.
    pub delayed_destroy_pos: Mutex<BlockPos>,
    /// Start tick of the delayed destroy.
    pub delayed_tick_start: AtomicI32,
    /// Control mask exposed to native plugins.
    pub last_input: AtomicI8,
    /// A counter for teleport IDs used to track pending teleports.
    pub teleport_id_count: AtomicI32,
    /// The pending teleport information, including the teleport ID and target location.
    pub awaiting_teleport: Mutex<Option<(VarInt, Vector3<f64>)>>,
    /// The coordinates of the chunk section the player is currently watching.
    pub watched_section: AtomicCell<Cylindrical>,
    pub(crate) registered_chunk_view: Mutex<Option<Cylindrical>>,
    pub(crate) chunk_view_publication: AtomicCell<ViewPublication>,
    /// The last time the player performed an action (for idle timeout).
    pub last_action_time: AtomicCell<Instant>,
    /// The ping in millis.
    pub ping: AtomicU32,
    /// The amount of ticks since the player's last attack.
    pub last_attacked_ticks: AtomicU32,
    /// The player's last known experience level.
    pub last_sent_health: AtomicI32,
    pub last_sent_food: AtomicU8,
    pub last_food_saturation: AtomicBool,
    /// The player's permission level.
    pub permission_lvl: AtomicCell<PermissionLvl>,
    pub(crate) recipe_revision: AtomicU64,
    pub(crate) recipe_view: crate::server::recipe::RecipeView,
    pub(crate) command_catalog_refresh: AtomicCell<CommandCatalogRefresh>,
    pub subscribed_debug_sample: AtomicBool,
    /// Whether the client has reported that it has loaded.
    pub client_loaded: AtomicBool,
    pub bedrock_spawned: AtomicBool,
    /// Whether the player is frozen in place (movement locked for dialogues/cutscenes).
    pub is_movement_locked: AtomicBool,
    /// The amount of time (in ticks) the client has to report having finished loading before being timed out.
    pub client_loaded_timeout: AtomicU32,
    /// Counter for tracking chat and command spam. Decays each server tick.
    pub chat_spam_tick_count: AtomicU32,
    /// Item usage tracking for bows, crossbows, etc.
    pub using_item: AtomicBool,
    pub item_use_start_time: AtomicI32,
    pub using_hand: AtomicCell<Option<Hand>>,
    experience: Mutex<experience::PlayerExperienceState>,
    pub item_cooldowns: std::sync::Mutex<HashMap<String, ItemCooldown>>,
    pub experience_pick_up_delay: Mutex<u32>,
    pub chunk_sender: Mutex<crate::net::ChunkSender>,
    pub chunk_listener: Mutex<Receiver<(Vector2<i32>, Weak<ChunkData>)>>,
    pub held_chunk_tickets: Mutex<HeldChunkTickets>,
    pub chunk_send_epoch: AtomicU32,
    pub has_played_before: AtomicBool,
    pub(crate) initial_spawn_complete: crate::net::lifecycle::InitialSpawn,
    root_vehicle_uuid: AtomicCell<Option<Uuid>>,
    pub chat_session: Arc<Mutex<ChatSession>>,
    pub signature_cache: Mutex<MessageCache>,
    pub player_screen_handler: Arc<std::sync::Mutex<PlayerScreenHandler>>,
    pub current_screen_handler: std::sync::Mutex<Arc<std::sync::Mutex<dyn ScreenHandler>>>,
    /// The temporary inputs in this player's personal 2×2 crafting grid.
    pub(crate) personal_crafting_inventory: Arc<CraftingInventory>,
    /// One carried stack follows the player through every inventory screen.
    inventory_cursor: Arc<Mutex<ItemStack>>,
    pub screen_handler_sync_id: AtomicU8,
    changing_screen: AtomicBool,
    pub screen_handler_listener: Arc<dyn ScreenHandlerListener>,
    pub inventory_changed: Arc<AtomicBool>,
    pending_trade_advancement: AtomicU8,
    pub screen_handler_sync_handler: Arc<SyncHandler>,
    pub tab_list_header: Mutex<TextComponent>,
    pub tab_list_footer: Mutex<TextComponent>,
    pub display_name: std::sync::Mutex<Option<TextComponent>>,
    pub tab_list_name: Mutex<Option<TextComponent>>,
    pub tab_list_order: AtomicI32,
    pub tab_list_latency: AtomicI32,
    pub tab_list_listed: AtomicBool,
    pub per_player_time: AtomicCell<Option<(u64, bool)>>,
    pub per_player_weather: AtomicCell<Option<PlayerWeather>>,
    pub custom_scoreboard: std::sync::Mutex<Option<CustomScoreboard>>,
    pub compass_target: AtomicCell<Option<sculith_util::math::position::BlockPos>>,
    /// Legacy coordinate slot retained for native plugin ABI compatibility.
    pub respawn_location: AtomicCell<Option<sculith_util::math::position::BlockPos>>,
    pub hidden_players: Mutex<std::collections::HashSet<uuid::Uuid>>,
    pub advancements: Arc<Mutex<PlayerAdvancement>>,
    pub enchantment_seed: AtomicI32,
    /// Ticks spent gliding, vanilla `fallFlyTicks`
    pub fall_fly_ticks: AtomicI32,
    pub fishing_bobber: AtomicI32,
    pub bedrock_skin: sculith_util::arc_cell::ArcCell<sculith_protocol::bedrock::client::Skin>,
    bedrock_roster: std::sync::Mutex<Option<(Arc<sculith_protocol::bedrock::client::Skin>, Bytes)>>,
    pub seen_credits: AtomicBool,
    pub warden_spawn_tracker: std::sync::Mutex<WardenSpawnTracker>,
    pub score: AtomicI32,
    pub spawn_extra_particles_on_fall: AtomicBool,
    pub post_effects: std::sync::Mutex<Vec<String>>,
    /// Java play packets waiting to be processed during the player tick.
    pub inbound_packets: SegQueue<RawPacket>,
    shoulders: Mutex<shoulders::Shoulders>,
    world_change: AtomicCell<world_transfer::WorldChange>,
    tps_action_bar: AtomicBool,
    /// Persistence key for this admission. Network identity and permissions use the profile.
    pub(crate) save_id: uuid::Uuid,
    beacon_payment: beacon_payment::BeaconPayment,
    merchant_inputs: merchant_inputs::MerchantInputs,
    java_storage: storage_click::Queue,
    missed_steps: AtomicCell<Option<client_move::MissedSteps>>,
}

// Packet listeners run synchronously before the open or close reaches the
// wire. A recursive change would replace an unpublished screen or close twice.
struct ScreenChange<'a>(&'a AtomicBool);

impl Drop for ScreenChange<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

use base64::prelude::*;
use sculith_protocol::Property;
use serde::Deserialize;

// Bit masks for the Java skin pixels that Bedrock requires to be opaque.
// Adapted from Geyser's SkinProvider under the MIT License.
const SKIN_OPAQUE_MASK: &str = "AP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAADwD/D/D/8AAPAP8P8P/wAA8A/w/w//AADwD/D/D/8AAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAP///////w8A////////DwD///////8PAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAADwD/APAAAAAPAP8A8AAAAA8A/wDwAAAADwD/APAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAA=";
const LEGACY_SKIN_OPAQUE_MASK: &str = "AP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAAD//wAAAAAAAP//AAAAAAAA//8AAAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAAD/////AAAAAP////8AAAAA/////wAAAADwD/D/D/APAPAP8P8P8A8A8A/w/w/wDwDwD/D/D/APAP////////8A/////////wD/////////AP////////8A/////////wD/////////AP////////8A/////////wD/////////AP////////8A/////////wD/////////AA==";

#[derive(Deserialize)]
struct TexturesProperty {
    textures: Textures,
}

#[derive(Deserialize)]
struct Textures {
    #[serde(rename = "SKIN")]
    skin: Option<SkinTexture>,
}

#[derive(Deserialize)]
struct SkinTexture {
    url: String,
    #[serde(default)]
    metadata: Option<SkinMetadata>,
}

#[derive(Deserialize)]
struct SkinMetadata {
    #[serde(default)]
    model: Option<String>,
}

fn decode_skin_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let width = reader.info().width;
    let height = reader.info().height;
    if width != 64 || (height != 32 && height != 64) {
        return None;
    }
    let buf_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_size];
    let output_info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(output_info.buffer_size());

    let rgba = match output_info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut rgba = Vec::with_capacity((width * height * 4) as usize);
            for rgb in buf.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], u8::MAX]);
            }
            rgba
        }
        png::ColorType::Grayscale => {
            let mut rgba = Vec::with_capacity((width * height * 4) as usize);
            for &gray in &buf {
                rgba.extend_from_slice(&[gray, gray, gray, u8::MAX]);
            }
            rgba
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity((width * height * 4) as usize);
            for ga in buf.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            rgba
        }
        png::ColorType::Indexed => return None,
    };

    if rgba.len() != (width * height * 4) as usize {
        return None;
    }

    Some((width, height, rgba))
}

pub(crate) enum PvpRestriction {
    Disabled,
    Creative,
}

impl Player {
    pub const FULL_SLEEP_TICKS: u8 = 100;
    pub const SLEEP_TIMER_RESET_TICKS: u8 = 110;

    pub(crate) fn set_bedrock_fallback_skin_id(
        skin: &mut sculith_protocol::bedrock::client::Skin,
        player_uuid: Uuid,
    ) {
        // The shared placeholder needs a per-player ID for Bedrock's skin cache.
        if skin.skin_id == "Standard_Custom" {
            let skin_id = format!("sculith:{player_uuid}");
            skin.skin_id.clone_from(&skin_id);
            skin.full_id = skin_id;
        }
    }

    pub async fn fetch_skin(
        properties: &[Property],
    ) -> Option<sculith_protocol::bedrock::client::Skin> {
        let textures_prop = properties.iter().find(|p| &*p.name == "textures")?;
        let decoded = BASE64_STANDARD
            .decode(textures_prop.value.as_bytes())
            .ok()?;
        let textures: TexturesProperty = serde_json::from_slice(&decoded).ok()?;
        let skin_texture = textures.textures.skin?;
        let url = skin_texture.url;
        let is_slim = skin_texture
            .metadata
            .as_ref()
            .and_then(|m| m.model.as_deref())
            .is_some_and(|model| model == "slim");

        let client = sculith_auth::client();
        let bytes = client.get(&url).send().await.ok()?.bytes().await.ok()?;
        let (width, height, mut rgba) = decode_skin_png(&bytes)?;

        let opaque_mask = BASE64_STANDARD
            .decode(if height == 32 {
                LEGACY_SKIN_OPAQUE_MASK
            } else {
                SKIN_OPAQUE_MASK
            })
            .ok()?;
        for pixel_index in 0..(width * height) as usize {
            if opaque_mask[pixel_index >> 3] & (1 << (pixel_index & 7)) != 0 {
                rgba[pixel_index * 4 + 3] = u8::MAX;
            }
        }

        let mut skin = sculith_protocol::bedrock::client::Skin::steve();
        skin.set_slim(is_slim);
        skin.image_width = width;
        skin.image_height = height;
        skin.skin_data = rgba;
        skin.skin_id.clone_from(&url);
        skin.full_id = url;
        Some(skin)
    }

    #[expect(clippy::too_many_lines, clippy::items_after_statements)]
    pub fn new(
        client: Arc<ClientPlatform>,
        gameprofile: GameProfile,
        config: PlayerConfig,
        world: &Arc<World>,
        gamemode: GameMode,
    ) -> Self {
        let inventory_changed = Arc::new(AtomicBool::new(true));

        struct ScreenListener(Arc<AtomicBool>);

        impl ScreenHandlerListener for ScreenListener {
            fn on_slot_update(
                &self,
                _screen_handler: &ScreenHandlerBehaviour,
                _slot: u8,
                _stack: ItemStack,
            ) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let server = world.server.upgrade().unwrap_or_else(|| {
            tracing::error!("server inactive");
            std::process::exit(1);
        });

        let player_uuid = gameprofile.id;

        let living_entity = LivingEntity::new(Entity::from_uuid(
            player_uuid,
            world.clone(),
            Vector3::new(0.0, 100.0, 0.0),
            &EntityType::PLAYER,
        ));
        living_entity.entity.invulnerable.store(
            matches!(gamemode, GameMode::Creative | GameMode::Spectator),
            Ordering::Relaxed,
        );
        living_entity
            .entity
            .no_physics
            .store(gamemode == GameMode::Spectator, Ordering::Relaxed);
        if gamemode == GameMode::Spectator {
            living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        let inventory = Arc::new(PlayerInventory::new(
            living_entity.entity_equipment.clone(),
            living_entity.equipment_slots.clone(),
        ));

        let ender_chest_inventory = Arc::new(EnderChestInventory::new());

        let player_screen_handler =
            PlayerScreenHandler::new(&inventory, None, 0, Some(server.recipe_manager.clone()));
        let inventory_cursor = player_screen_handler.get_behaviour().cursor_stack.clone();
        let personal_crafting_inventory = player_screen_handler.crafting_inventory();
        let player_screen_handler = Arc::new(Mutex::new(player_screen_handler));

        // Initialize abilities based on gamemode (like vanilla's GameMode.setAbilities())
        let mut abilities = Abilities::default();
        abilities.set_for_gamemode(gamemode);

        let mut bedrock_skin = sculith_protocol::bedrock::client::Skin::steve();
        Self::set_bedrock_fallback_skin_id(&mut bedrock_skin, player_uuid);

        let supports_player_loaded = match client.as_ref() {
            ClientPlatform::Java(client) => client.version.load() >= JavaMinecraftVersion::V_1_21_4,
            ClientPlatform::Bedrock(_) => true,
        };
        let initially_loaded = !supports_player_loaded;

        Self {
            living_entity,
            shoulders: Mutex::new(shoulders::Shoulders::default()),
            config: ArcCell::new(Arc::new(config)),
            forms: std::sync::Mutex::new(forms::FormSession::default()),
            advancements: Arc::new(Mutex::new(
                server
                    .advancement_manager
                    .clone()
                    .new_player_advancement(gameprofile.id),
            )),
            save_id: gameprofile.id,
            gameprofile,
            client,
            awaiting_teleport: Mutex::new(None),
            breath_manager: BreathManager::default(),
            // TODO: Load this from previous instance
            hunger_manager: HungerManager::default(),
            current_block_destroy_stage: AtomicI32::new(-1),
            current_block_breaking_speed: AtomicU32::new(0),
            synced_mining_efficiency_level: AtomicI32::new(-1),
            enchantment_seed: AtomicI32::new(rand::random()),
            fall_fly_ticks: AtomicI32::new(0),
            open_container: AtomicCell::new(None),
            open_container_pos: AtomicCell::new(None),
            bedrock_mount_screen: AtomicCell::new(None),
            raid_omen_position: AtomicCell::new(None),
            entered_lava_pos: AtomicCell::new(None),
            tick_counter: AtomicI32::new(0),
            move_budget: Mutex::new(move_check::MoveBudget::new()),
            flight_time: flight::FlightTime::new(),
            map_views: maps::MapViews::default(),
            start_mining_time: AtomicI32::new(0),
            last_input: AtomicI8::new(0),
            carried_item: Mutex::new(None),
            experience_pick_up_delay: Mutex::new(0),
            teleport_id_count: AtomicI32::new(0),
            mining: AtomicBool::new(false),
            mining_pos: Mutex::new(BlockPos::ZERO),
            has_delayed_destroy: AtomicBool::new(false),
            delayed_destroy_pos: Mutex::new(BlockPos::ZERO),
            delayed_tick_start: AtomicI32::new(0),
            abilities: std::sync::Mutex::new(abilities),
            stats: std::sync::Mutex::new(statistics::Statistics::default()),
            gamemode: AtomicCell::new(gamemode),
            previous_gamemode: AtomicCell::new(None),
            camera_target_id: AtomicCell::new(None),
            is_movement_locked: AtomicBool::new(false),
            // TODO: Send the CPlayerSpawnPosition packet when the client connects with proper values
            respawn_point: std::sync::Mutex::new(None),
            last_death_location: std::sync::Mutex::new(None),
            sleeping_since: AtomicCell::new(None),
            sleeping_bed_pos: AtomicCell::new(None),
            sleeping_ignored: AtomicBool::new(false),
            watched_section: AtomicCell::new(Cylindrical::new(
                Vector2::new(0, 0),
                NonZero::<u8>::MIN,
            )),
            registered_chunk_view: Mutex::default(),
            chunk_view_publication: AtomicCell::new(ViewPublication::Ready),
            last_action_time: AtomicCell::new(std::time::Instant::now()),
            ping: AtomicU32::new(0),
            last_attacked_ticks: AtomicU32::new(0),
            client_loaded: AtomicBool::new(initially_loaded),
            bedrock_spawned: AtomicBool::new(false),
            client_loaded_timeout: AtomicU32::new(if initially_loaded { 0 } else { 60 }),
            chat_spam_tick_count: AtomicU32::new(0),
            // Item usage tracking
            using_item: AtomicBool::new(false),
            item_use_start_time: AtomicI32::new(0),
            using_hand: AtomicCell::new(None),
            // Minecraft has no way to change the default permission level of new players.
            // Minecraft's default permission level is 0.
            permission_lvl: server
                .data
                .operator_config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_entry(&player_uuid)
                .map_or(
                    AtomicCell::new(server.advanced_config.commands.default_op_level),
                    |op| AtomicCell::new(op.level),
                ),
            recipe_revision: AtomicU64::new(u64::MAX),
            recipe_view: crate::server::recipe::RecipeView::default(),
            command_catalog_refresh: AtomicCell::new(CommandCatalogRefresh::Idle),
            inventory,
            ender_chest_inventory,
            experience: Mutex::default(),
            item_cooldowns: std::sync::Mutex::new(HashMap::new()),
            chunk_sender: Mutex::new(crate::net::ChunkSender::new()),
            chunk_listener: Mutex::new(world.level.chunk_listener.add_global_chunk_listener()),
            held_chunk_tickets: Mutex::default(),
            chunk_send_epoch: AtomicU32::new(0),
            last_sent_health: AtomicI32::new(-1),
            last_sent_food: AtomicU8::new(0),
            last_food_saturation: AtomicBool::new(true),
            subscribed_debug_sample: AtomicBool::new(false),
            has_played_before: AtomicBool::new(false),
            initial_spawn_complete: crate::net::lifecycle::InitialSpawn::default(),
            root_vehicle_uuid: AtomicCell::new(None),
            chat_session: Arc::new(Mutex::new(ChatSession::default())), // Placeholder value until the player actually sets their session id
            signature_cache: Mutex::new(MessageCache::default()),
            player_screen_handler: player_screen_handler.clone(),
            current_screen_handler: std::sync::Mutex::new(player_screen_handler),
            personal_crafting_inventory,
            inventory_cursor,
            screen_handler_sync_id: AtomicU8::new(0),
            changing_screen: AtomicBool::new(false),
            screen_handler_listener: Arc::new(ScreenListener(inventory_changed.clone())),
            inventory_changed,
            pending_trade_advancement: AtomicU8::new(0),
            screen_handler_sync_handler: Arc::new(SyncHandler::new()),
            tab_list_header: Mutex::new(TextComponent::text("")),
            tab_list_footer: Mutex::new(TextComponent::text("")),
            display_name: std::sync::Mutex::new(None),
            tab_list_name: Mutex::new(None),
            tab_list_order: AtomicI32::new(0),
            tab_list_latency: AtomicI32::new(0),
            tab_list_listed: AtomicBool::new(true),
            per_player_time: AtomicCell::new(None),
            per_player_weather: AtomicCell::new(None),
            custom_scoreboard: std::sync::Mutex::new(None),
            compass_target: AtomicCell::new(None),
            respawn_location: AtomicCell::new(None),
            hidden_players: Mutex::new(std::collections::HashSet::new()),
            fishing_bobber: AtomicI32::new(-1),
            bedrock_skin: ArcCell::new(Arc::new(bedrock_skin)),
            bedrock_roster: std::sync::Mutex::default(),
            seen_credits: AtomicBool::new(false),
            warden_spawn_tracker: std::sync::Mutex::new(WardenSpawnTracker::default()),
            score: AtomicI32::new(0),
            spawn_extra_particles_on_fall: AtomicBool::new(false),
            post_effects: std::sync::Mutex::new(Vec::new()),
            inbound_packets: SegQueue::new(),
            world_change: AtomicCell::new(world_transfer::WorldChange::Idle),
            tps_action_bar: AtomicBool::new(false),
            beacon_payment: beacon_payment::BeaconPayment::default(),
            merchant_inputs: merchant_inputs::MerchantInputs::default(),
            java_storage: storage_click::Queue::default(),
            missed_steps: AtomicCell::new(None),
        }
    }

    #[must_use]
    pub fn get_post_effects(&self) -> Vec<String> {
        self.post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn has_post_effect(&self, effect: &str) -> bool {
        self.post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|e| e == effect)
    }

    pub fn add_post_effect(&self, effect: String) -> bool {
        let mut effects = self
            .post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if effects.iter().any(|e| e == &effect) {
            return false;
        }
        effects.push(effect);
        self.try_send_client_packet(&sculith_protocol::java::client::play::CPostEffects::new(
            &effects,
        ));
        true
    }

    pub fn remove_post_effect(&self, effect: &str) -> bool {
        let mut effects = self
            .post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        effects.iter().position(|e| e == effect).is_some_and(|pos| {
            effects.remove(pos);
            self.try_send_client_packet(&sculith_protocol::java::client::play::CPostEffects::new(
                &effects,
            ));
            true
        })
    }

    pub fn clear_post_effects(&self) -> usize {
        let mut effects = self
            .post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if effects.is_empty() {
            return 0;
        }
        let count = effects.len();
        effects.clear();
        self.try_send_client_packet(&sculith_protocol::java::client::play::CPostEffects::new(
            &effects,
        ));
        count
    }

    pub fn send_post_effects(&self) {
        let effects = self
            .post_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.try_send_client_packet(&sculith_protocol::java::client::play::CPostEffects::new(
            &effects,
        ));
    }

    /// Sets the tab list header and footer for Java Edition clients.
    ///
    /// Note: Tab list header and footer formatting is a Java Edition-specific protocol feature
    /// and is safely ignored on Bedrock Edition clients.
    pub fn set_tab_list(&self, tab_list: impl Into<crate::plugin::api::tab_list::TabList>) {
        let list = tab_list.into();
        self.set_tab_list_header_footer(&list.header, &list.footer);
    }

    pub fn set_tab_list_header_footer(&self, header: &TextComponent, footer: &TextComponent) {
        *self
            .tab_list_header
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = header.clone();
        *self
            .tab_list_footer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = footer.clone();
        self.try_send_client_packet(&CTabList::new(header, footer));
    }

    pub fn start_cooldown(&self, group: String, duration: i32) {
        self.record_item_cooldown(group.clone(), duration);
        self.send_item_cooldown(group, duration);
    }

    /// Records the authoritative state before a host can dispatch its packet.
    pub fn record_item_cooldown(&self, group: String, duration: i32) -> ItemCooldown {
        let mut cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bedrock = self.client.bedrock();
        let regional = bedrock.filter(|client| client.is_current_protocol());
        let world_tick = self.tick_counter.load(Ordering::Relaxed);
        let cooldown = ItemCooldown {
            start_tick: regional.map_or(world_tick, |client| {
                client.start_item_cooldown_clock(world_tick)
            }),
            duration,
        };
        cooldowns.insert(group, cooldown);
        drop(cooldowns);
        if let Some(client) = regional {
            client.offer_item_cooldowns(self);
        }
        cooldown
    }

    /// Sends the remaining time for a deferred notification if its state is still current.
    pub fn send_current_item_cooldown(&self, group: String, expected: ItemCooldown) {
        let remaining = {
            let cooldowns = self
                .item_cooldowns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cooldowns
                .get(&group)
                .copied()
                .filter(|cooldown| *cooldown == expected)
                .map(|cooldown| {
                    cooldown
                        .remaining_at(self.item_cooldown_tick())
                        .unwrap_or(0)
                })
        };
        if let Some(remaining) = remaining {
            self.send_item_cooldown(group, remaining);
        }
    }

    fn send_item_cooldown(&self, group: String, duration: i32) {
        if let Some(client) = self.client.bedrock() {
            // BDS uses a namespaced horn category but bare names for e.g. ender pearls.
            let category = match group.as_str() {
                "goat_horn" | "minecraft:goat_horn" => "minecraft:goat_horn",
                _ => group.strip_prefix("minecraft:").unwrap_or(&group),
            }
            .to_owned();
            client.try_enqueue_client_packet(
                &sculith_protocol::bedrock::client::CStartItemCooldown {
                    category,
                    duration: VarInt(duration.max(0)),
                },
            );
        } else {
            self.try_send_client_packet(&CItemCooldown::new(group, VarInt(duration)));
        }
    }

    fn item_cooldown_tick(&self) -> i32 {
        let world_tick = self.tick_counter.load(Ordering::Relaxed);
        self.client
            .bedrock()
            .map_or(world_tick, |client| client.item_cooldown_tick(world_tick))
    }

    pub fn get_cooldown(&self, group: &str) -> f32 {
        let cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cooldowns
            .get(group)
            .and_then(|cooldown| {
                cooldown
                    .remaining_at(self.item_cooldown_tick())
                    .map(|remaining| {
                        1.0 - ((cooldown.duration - remaining) as f32 / cooldown.duration as f32)
                    })
            })
            .unwrap_or(0.0)
    }

    pub fn is_on_cooldown(&self, group: &str) -> bool {
        let mut cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cooldown) = cooldowns.get(group) {
            if cooldown.remaining_at(self.item_cooldown_tick()).is_some() {
                return true;
            }
            cooldowns.remove(group);
        }
        false
    }

    pub fn set_display_name(&self, display_name: Option<TextComponent>) {
        let mut guard = self
            .display_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = display_name;
        // Update the tab list for everyone
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateDisplayName(guard.as_ref())],
            }],
        ));
    }

    pub fn get_tab_list_name(&self) -> Option<TextComponent> {
        self.tab_list_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_tab_list_name(&self, name: Option<TextComponent>) {
        let mut guard = self
            .tab_list_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = name;
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateDisplayName(guard.as_ref())],
            }],
        ));
    }

    pub fn set_tab_list_order(&self, order: i32) {
        self.tab_list_order.store(order, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateListOrder(VarInt(order))],
            }],
        ));
    }

    pub fn set_tab_list_latency(&self, latency: i32) {
        self.tab_list_latency.store(latency, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LATENCY.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateLatency(VarInt(latency))],
            }],
        ));
    }

    pub fn set_tab_list_listed(&self, listed: bool) {
        self.tab_list_listed.store(listed, Ordering::Relaxed);
        let world = self.world();
        world.broadcast_packet_all(&CPlayerInfoUpdate::new(
            PlayerInfoFlags::UPDATE_LISTED.bits(),
            &[sculith_protocol::java::client::play::Player {
                uuid: self.gameprofile.id,
                actions: &[PlayerAction::UpdateListed(listed)],
            }],
        ));
    }

    /// Spawns a task associated with this player-client. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable amount of time or select
    /// on `Self::await_close_interrupt` to cancel the task when the client is closed
    ///
    /// Returns an `Option<JoinHandle<F::Output>>`. If the client is closed, this returns `None`.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.client.spawn_task(task)
    }

    /// Pairs tracked entities in chunks that were just queued for a player.
    fn pair_entities_in_chunks(
        &self,
        world: &crate::world::World,
        chunks: &[sculith_util::math::vector2::Vector2<i32>],
    ) {
        if chunks.is_empty() {
            return;
        }
        if let Some(player) = world.get_player_by_uuid(self.gameprofile.id)
            && std::ptr::eq(player.as_ref(), self)
            && std::ptr::eq(self.world().as_ref(), world)
        {
            world
                .entity_tracker
                .update_player_chunks(&player, world, chunks);
        }
    }

    /// Bedrock tab-list entry -> carries the skin, so it must precede `AddPlayer`.
    #[must_use]
    pub fn bedrock_player_list(&self) -> CPlayerList {
        self.bedrock_player_list_for(&self.bedrock_skin.load_full())
    }

    fn bedrock_player_list_for(
        &self,
        skin: &sculith_protocol::bedrock::client::Skin,
    ) -> CPlayerList {
        CPlayerList {
            action: CPlayerList::ACTION_ADD,
            entries: vec![PlayerListEntry {
                uuid: self.gameprofile.id,
                entity_unique_id: VarLong(i64::from(self.entity_id())),
                username: self.gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: skin.clone(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0; 4],
            }],
        }
    }

    pub(crate) fn bedrock_roster_bytes(&self) -> std::io::Result<Bytes> {
        let mut cached = self
            .bedrock_roster
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let skin = self.bedrock_skin.load_full();
        if let Some((previous, bytes)) = cached.as_ref()
            && Arc::ptr_eq(previous, &skin)
        {
            return Ok(bytes.clone());
        }
        let mut frame = Vec::new();
        crate::net::bedrock::BedrockClient::write_raw_packet(
            &self.bedrock_player_list_for(&skin),
            &mut frame,
        )?;
        let bytes = Bytes::from(frame);
        *cached = Some((skin, bytes.clone()));
        Ok(bytes)
    }

    /// Bedrock remote-player spawn -> the `PlayerList` entry must precede `AddPlayer`.
    #[must_use]
    pub fn bedrock_spawn_packets(&self) -> (CPlayerList, CAddPlayer) {
        (self.bedrock_player_list(), self.bedrock_add_player(false))
    }

    fn bedrock_add_player(&self, legacy: bool) -> CAddPlayer {
        let entity = self.get_entity();
        let entity_id = i64::from(self.entity_id());
        let profile = &self.gameprofile;
        let mut entity_data = entity.bedrock_metadata();
        let packed_effects = self.living_entity.packed_bedrock_effect_particles();
        if packed_effects != 0 {
            crate::entity::effect::bedrock_particles::BedrockEffectParticles::write_actor_data(
                &mut entity_data,
                packed_effects,
            );
        }
        // name tag only shows on the crosshair without this.
        entity_data.set(
            sculith_protocol::bedrock::client::set_actor_data::entity_data_key::ALWAYS_SHOW_NAME_TAG,
            sculith_protocol::bedrock::client::set_actor_data::MetadataValue::Byte(1),
        );
        CAddPlayer {
            uuid: profile.id,
            player_name: profile.name.clone(),
            target_runtime_id: VarULong(entity_id as u64),
            platform_chat_id: String::new(),
            position: entity.pos.load().to_f32_lossy(),
            velocity: entity.velocity.load().to_f32_lossy(),
            rotation: Vector2::new(entity.pitch.load(), entity.yaw.load()),
            y_head_rotation: entity.head_yaw.load(),
            carried_item:
                sculith_protocol::bedrock::network_item::NetworkItemStackDescriptor::for_protocol(
                    &self.inventory.held_item(),
                    legacy,
                ),
            player_game_type: self.gamemode.load().into(),
            entity_data,
            synced_properties: PropertySyncData::default(),
            abilities_data: SerializedAbilitiesData {
                target_player_raw_id: entity_id,
                player_permissions: PlayerPermissionLevel::Visitor,
                command_permissions: CommandPermissionLevel::Any,
                layers: vec![SerializedAbilitiesDataSerializedLayer {
                    serialized_layer: SerializedAbilitiesDataSerializedLayer::BASE,
                    abilities_set: 0,
                    ability_value: 0,
                    fly_speed: 0.05,
                    vertical_fly_speed: 0.05,
                    walk_speed: 0.1,
                }],
            },
            actor_links: entity.bedrock_actor_links(),
            passenger_of_block: None,
            device_id: String::new(),
            build_platform: BuildPlatform::Unknown,
        }
    }

    pub const fn inventory(&self) -> &Arc<PlayerInventory> {
        &self.inventory
    }

    pub const fn ender_chest_inventory(&self) -> &Arc<EnderChestInventory> {
        &self.ender_chest_inventory
    }

    /// Opens the player's ender chest screen.
    pub fn open_ender_chest(self: &Arc<Self>) -> Option<u8> {
        self.increment_stat(
            sculith_data::statistic::StatisticCategory::Custom,
            sculith_data::statistic::CustomStatistic::OpenEnderchest as i32,
            1,
        );
        let inventory = self.ender_chest_inventory();
        self.open_handled_screen(
            &crate::block::blocks::ender_chest::EnderChestScreenFactory {
                inventory: inventory.clone(),
                tracker: None,
            },
            None,
        )
    }

    /// Removes the [`Player`] out of the current [`World`].
    pub async fn remove(self: &Arc<Self>) {
        self.prepare_world_departure();
        let world = self.world();
        world.remove_player(self, true).await;
        self.release_departure_world(&world);
    }

    pub(crate) fn prepare_world_departure(&self) {
        if !self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_any()
            .is::<PlayerScreenHandler>()
        {
            self.on_handled_screen_closed();
        }
        // Include a purchase made just before disconnect in the departure save.
        self.finish_merchant_trades();

        let vehicle = self.living_entity.entity.get_vehicle();
        if let Some(vehicle) = vehicle {
            self.root_vehicle_uuid
                .store(Some(vehicle.get_entity().entity_uuid));
            vehicle
                .get_entity()
                .remove_passenger_on_disconnect(self.entity_id());
        }

        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .increment_custom(statistics::CustomStatistic::LeaveGame, 1);
    }

    pub(crate) fn release_departure_world(&self, world: &World) {
        let unwatched = self.release_world_watchers(world);
        self.clean_up_chunk_tickets(&world.level);
        if let Ok(mut sender) = self.chunk_sender.lock() {
            sender.reset();
            if let Some(client) = self.client.bedrock() {
                client.clear_terrain_loads();
            }
        }
        world.queue_entity_chunk_changes(unwatched);
        let level = &world.level;
        world.queue_entity_chunk_changes(level.clean_memory());

        debug!(
            "Removed player id {} from world {} ({} chunks remain cached)",
            self.gameprofile.name,
            world.get_world_name(),
            level.loaded_chunk_count(),
        );
    }

    pub(crate) fn pending_vehicle_uuid(&self) -> Option<Uuid> {
        self.root_vehicle_uuid.load()
    }

    pub(crate) fn waiting_for_vehicle(&self, uuid: Uuid) -> bool {
        self.pending_vehicle_uuid() == Some(uuid)
    }

    pub(crate) fn try_restore_vehicle(self: &Arc<Self>, vehicle: &Arc<dyn EntityBase>) -> bool {
        let uuid = vehicle.get_entity().entity_uuid;
        // The cell's compare-exchange takes a write lock even for a mismatch.
        // Keep the atomic claim so concurrent pairings can restore a match only once.
        if !self.waiting_for_vehicle(uuid)
            || self
                .root_vehicle_uuid
                .compare_exchange(Some(uuid), None)
                .is_err()
        {
            return false;
        }

        vehicle
            .get_entity()
            .add_passenger(vehicle.clone(), self.clone());
        true
    }

    pub fn clean_up_chunk_tickets(&self, level: &Arc<sculith_world::level::Level>) {
        let mut held = self
            .held_chunk_tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut lock = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (pos, ticket_level) in [held.view.take(), held.simulation.take()]
            .into_iter()
            .flatten()
        {
            lock.remove_ticket(pos, ticket_level);
        }
        lock.send_change();
        level.should_unload.store(true, Ordering::Relaxed);
        level.level_channel.notify();
    }

    pub fn update_chunk_tickets_for_gamemode(self: &Arc<Self>) {
        crate::world::chunker::update_position(self);
    }

    pub fn change_world_chunks(
        &self,
        old_level: &Arc<sculith_world::level::Level>,
        new_world: &Arc<crate::world::World>,
    ) {
        if let Some(client) = self.client.bedrock() {
            client.begin_chunk_view();
        }
        self.clean_up_chunk_tickets(old_level);
        if let Ok(mut listener) = self.chunk_listener.lock() {
            *listener = new_world.level.chunk_listener.add_global_chunk_listener();
        }
        self.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        let mut sender = self
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sender.reset();
        if let Some(client) = self.client.bedrock() {
            client.clear_terrain_loads();
        }
        // A Bedrock spawn of the old world may have marked the player loaded meanwhile
        self.set_client_loaded(false);
    }

    /// Hitting a fireball or wind charge sends it where the player looks.
    fn deflect_projectile(&self, victim: &dyn EntityBase) -> bool {
        if !crate::entity::projectile::is_redirectable(victim.get_entity())
            || victim.get_projectile_owner().is_none()
            || !crate::entity::projectile_deflection::deflect(
                victim,
                crate::entity::projectile_deflection::ProjectileDeflection::AimDeflect,
                Some(self),
                Some(self.gameprofile.id),
                true,
                Vector3::new(1.0, 1.0, 1.0),
            )
        {
            return false;
        }
        self.world().play_sound(
            Sound::EntityPlayerAttackNodamage,
            SoundCategory::Players,
            &self.position(),
        );
        true
    }

    /// Returns the player damage restriction from the server and world settings.
    pub(crate) fn pvp_restriction(
        &self,
        world: &World,
        config: &PVPConfig,
    ) -> Option<PvpRestriction> {
        if !world.pvp_enabled(config) {
            return Some(PvpRestriction::Disabled);
        }
        (config.protect_creative && self.is_creative()).then_some(PvpRestriction::Creative)
    }

    /// Rechecks a client's direct attack after its interaction callbacks complete.
    pub(crate) fn attack_from_client(
        &self,
        server: &Server,
        world: &Arc<World>,
        victim: &Arc<dyn EntityBase>,
    ) {
        let target = victim.get_entity();
        if target.entity_id == self.entity_id()
            || !server.content.item(self.inventory.held_item().item)
            || target.is_removed()
            || self.is_spectator()
            || self.living_entity.is_dead_or_dying()
            || victim.is_spectator()
            || victim
                .get_living_entity()
                .is_some_and(LivingEntity::is_dead_or_dying)
            || !Arc::ptr_eq(world, &self.world())
            || !Arc::ptr_eq(world, &target.world.load())
            || world
                .get_entity_by_id(target.entity_id)
                .or_else(|| {
                    self.client.java()?;
                    EnderDragonPart::by_id(world, target.entity_id)
                })
                .is_none_or(|current| !Arc::ptr_eq(&current, victim))
        {
            return;
        }

        if target.entity_type == &EntityType::ENDER_DRAGON
            && let Some(dragon) = victim.cast_any().downcast_ref::<EnderDragonEntity>()
        {
            if let Some(part) = dragon.melee_part(self, self.entity_interaction_range() + 1.0) {
                self.attack_at(victim, part.as_ref());
            }
            return;
        }
        if !self.can_interact_with_entity(victim.as_ref(), 1.0) {
            return;
        }

        if let Some(player) = victim.get_player() {
            match player.pvp_restriction(world, &server.advanced_config.pvp) {
                Some(PvpRestriction::Disabled) => return,
                Some(PvpRestriction::Creative) => {
                    world.play_sound(
                        Sound::EntityPlayerAttackNodamage,
                        SoundCategory::Players,
                        &player.position(),
                    );
                    return;
                }
                None => {}
            }
        }

        self.attack(victim);
    }

    pub(crate) fn apply_melee_potion_effects(&self, mut damage: f64) -> f64 {
        let effects = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Bedrock applies Strength before Weakness, regardless of effect arrival order.
        if let Some(strength) = effects.get(&StatusEffect::STRENGTH) {
            for _ in 0..=strength.amplifier {
                damage = damage.mul_add(1.3, 1.0);
            }
        }
        if let Some(weakness) = effects.get(&StatusEffect::WEAKNESS) {
            for _ in 0..=weakness.amplifier {
                damage = damage.mul_add(0.8, -0.5);
            }
        }
        damage.max(0.0)
    }

    pub fn attack(&self, victim: &Arc<dyn EntityBase>) {
        if victim.get_entity().entity_type == &EntityType::ENDER_DRAGON
            && let Some(part) = victim.cast_any().downcast_ref::<EnderDragonPart>()
        {
            if let Some(dragon) = self.world().get_entity_by_uuid(part.dragon_uuid) {
                self.attack_at(&dragon, part);
            }
            return;
        }
        self.attack_at(victim, victim.as_ref());
    }

    // A part owns the damage multiplier. Animations, weapon effects and
    // combat history must reference the live actor shared by both editions.
    #[expect(clippy::too_many_lines)]
    fn attack_at(&self, victim: &Arc<dyn EntityBase>, hit: &dyn EntityBase) {
        let world = self.world();
        let Some(server) = world.server.upgrade() else {
            return;
        };
        let victim_entity = victim.get_entity();
        let attacker_entity = &self.living_entity.entity;
        let config = &server.advanced_config.pvp;

        let is_spin_attack = self.living_entity.is_auto_spin_attack();
        let spin_weapon = if is_spin_attack {
            self.living_entity
                .auto_spin_attack_item_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        } else {
            None
        };

        let inventory = self.inventory();
        let held_slot = usize::from(inventory.get_selected_slot());
        let (item_stack, spin_slot) = match spin_weapon {
            Some((stack, slot)) => (stack, slot),
            None => (inventory.get_slot(held_slot), None),
        };
        if !item_stack.is_empty() && !is_spin_attack {
            self.increment_stat(
                statistics::StatisticCategory::Used,
                item_stack.item.id as i32,
                1,
            );
        }

        let base_damage = if is_spin_attack {
            f64::from(self.living_entity.auto_spin_attack_dmg.load())
        } else {
            self.living_entity
                .get_attribute_value(&Attributes::ATTACK_DAMAGE)
        };
        let mut damage_multiplier = 1.0;
        let mut extra_ench_damage = 0.0;
        let mut knockback_level = 0u32;

        if let Some(enchantments) = item_stack.get_data_component::<EnchantmentsImpl>() {
            for (enchantment, level) in enchantments.enchantment.iter() {
                if *enchantment == &Enchantment::SHARPNESS {
                    extra_ench_damage += f64::from(*level);
                } else {
                    enchantment.modify_damage_against(
                        *level,
                        &mut extra_ench_damage,
                        Some(victim_entity.entity_type),
                    );
                }
                let mut kb = 0.0f32;
                enchantment.modify_knockback(*level, &mut kb);
                knockback_level += kb as u32;
            }
        }
        let is_bedrock = matches!(self.client.as_ref(), ClientPlatform::Bedrock(_));
        let attack_cooldown_progress = if !is_bedrock
            && let Some(min_charge) = item_stack
                .get_data_component::<sculith_data::data_component_impl::MinimumAttackChargeImpl>(
            )
            && min_charge.charge > 0.0
        {
            let attack_speed = if item_stack.is_empty() {
                4.0 - 2.4
            } else {
                let added_speed = item_stack
                    .get_data_component::<AttributeModifiersImpl>()
                    .and_then(|modifiers| {
                        modifiers.attribute_modifiers.iter().rfind(|modifier| {
                            modifier.operation == Operation::AddValue
                                && modifier.id == "minecraft:base_attack_speed"
                        })
                    })
                    .map_or(0.0, |modifier| modifier.amount);
                4.0 + added_speed
            };
            let charge_progress = self.get_attack_cooldown_progress(
                f64::from(server.basic_config.tps),
                5.0,
                attack_speed,
            );
            if (charge_progress as f32) < min_charge.charge {
                return;
            }
            self.get_attack_cooldown_progress(f64::from(server.basic_config.tps), 0.5, attack_speed)
        } else {
            // Bedrock ordinary hits use the shared weapon damage at any interval.
            1.0
        };
        self.last_attacked_ticks.store(0, Ordering::Relaxed);

        if self.deflect_projectile(victim.as_ref()) {
            return;
        }

        // Only reduce attack damage if in cooldown
        // TODO: Enchantments are reduced in the same way, just without the square.
        if attack_cooldown_progress < 1.0 {
            damage_multiplier = attack_cooldown_progress.powi(2).mul_add(0.8, 0.2);
        }

        let mut damage = self.apply_melee_potion_effects(
            base_damage * damage_multiplier + extra_ench_damage * attack_cooldown_progress,
        );

        let pos = hit.get_entity().pos.load();
        let living_target = victim.get_living_entity().is_some();
        let attack_type = AttackType::for_weapon(
            self,
            attack_cooldown_progress as f32,
            &item_stack,
            living_target,
        );

        let is_mace_smash = item_stack.item.id == sculith_data::item::Item::MACE.id
            && can_smash_attack(&self.living_entity);
        // Vanilla adds the weapon's damage bonus before the critical hit multiplier.
        if is_mace_smash {
            let fall_distance = self.living_entity.fall_distance.load();
            let mut smash_bonus_per_block = 0.0f64;
            if let Some(enchantments) = item_stack.get_data_component::<EnchantmentsImpl>() {
                for (enchantment, level) in enchantments.enchantment.iter() {
                    enchantment.modify_fall_based_damage(*level, &mut smash_bonus_per_block);
                }
            }
            damage += smash_bonus_per_block
                .mul_add(fall_distance, mace_smash_damage_bonus(fall_distance));
        }

        if matches!(attack_type, AttackType::Critical) {
            damage *= 1.5;
        }

        let old_movement = victim_entity.velocity.load();
        if !hit.damage_with_context(
            hit,
            damage as f32,
            if is_mace_smash {
                DamageType::MACE_SMASH
            } else {
                item_stack
                    .get_data_component::<sculith_data::data_component_impl::DamageTypeImpl>()
                    .map_or(DamageType::PLAYER_ATTACK, |dt| dt.damage_type)
            },
            None,
            Some(self),
            Some(self),
        ) {
            world.play_sound(
                Sound::EntityPlayerAttackNodamage,
                SoundCategory::Players,
                &self.living_entity.entity.pos.load(),
            );
            return;
        }

        if is_mace_smash && damage >= 100.0 {
            self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::DealtOverkillDamage);
        }

        let is_mace_smash_living = is_mace_smash && living_target;
        if is_mace_smash_living {
            let attacker = &self.living_entity.entity;
            let velocity = attacker.velocity.load();
            self.set_velocity(Vector3::new(velocity.x, f64::from(0.01f32), velocity.z));
            let impact_pos = self.living_entity.calculate_impact_position();
            self.living_entity
                .set_ignore_fall_damage_from_current_impulse(true, impact_pos);

            let fall_distance = self.living_entity.fall_distance.load();
            let sound = if victim_entity.on_ground.load(Ordering::Relaxed) {
                self.spawn_extra_particles_on_fall
                    .store(true, Ordering::Relaxed);
                if fall_distance > 5.0 {
                    Sound::ItemMaceSmashGroundHeavy
                } else {
                    Sound::ItemMaceSmashGround
                }
            } else {
                Sound::ItemMaceSmashAir
            };
            world.play_sound(sound, SoundCategory::Players, &attacker.pos.load());
            mace_smash_knockback(&world, self, victim.as_ref());
        }

        crate::enchantment::EnchantmentHelper::on_post_attack(self, victim_entity, &item_stack);

        if is_mace_smash_living {
            self.living_entity.fall_distance.store(0.0);
        }

        player_attack_sound(&pos, &world, attack_type);

        if matches!(attack_type, AttackType::Critical) {
            let je_packet =
                CEntityAnimation::new(victim_entity.entity_id.into(), Animation::CriticalEffect);
            let be_packet = sculith_protocol::bedrock::server::animate::SAnimate {
                action: sculith_protocol::bedrock::server::animate::AnimateAction::CriticalHit,
                target_actor_runtime_id: VarULong(victim_entity.entity_id as u64),
                data: 0.0,
                swing_source: None,
                hand: 0,
            };
            world.broadcast_editioned(&je_packet, &be_packet);
        }

        self.living_entity.last_attacking_id.store(
            victim_entity.entity_id,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.living_entity.last_attack_time.store(
            self.living_entity
                .entity
                .tick_count
                .load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );

        if living_target {
            // Vanilla `Player.attack` adds `LivingEntity.getKnockback()` - ATTACK_KNOCKBACK
            // plus the Knockback enchantment, halved - plus 0.5 for a sprint attack, on top
            // of the base knockback the victim's damage handling applies. A plain hit adds
            // nothing. `handle_knockback` halves `strength`, so these are twice the vanilla
            // amount.
            let mut knockback_strength = f64::from(knockback_level)
                + self
                    .living_entity
                    .get_attribute_value(&Attributes::ATTACK_KNOCKBACK);
            match attack_type {
                AttackType::Knockback => knockback_strength += 1.0,
                AttackType::Sweeping => {
                    combat::spawn_sweep_particle(attacker_entity, &world, &pos);

                    combat::sweep(
                        &world,
                        self,
                        victim.as_ref(),
                        &item_stack,
                        damage as f32,
                        config,
                    );
                }
                _ => {}
            }
            // Vanilla only pushes the victim when the extra knockback is non-zero;
            // `Entity::knockback` halves the current velocity, so calling it with 0.0
            // would still slow the victim down.
            if config.knockback && knockback_strength > 0.0 {
                combat::handle_knockback(
                    attacker_entity,
                    victim.as_ref(),
                    knockback_strength,
                    damage as f32,
                );
            }
        }

        combat::sync_hit_player_velocity(victim.as_ref(), old_movement);

        let durability_cost = Self::combat_weapon_durability_cost(&item_stack);
        if let Some(slot) = spin_slot {
            if self
                .inventory
                .equipment_slot_index(&slot)
                .is_some_and(|idx| self.inventory.get_slot(idx).item.id == item_stack.item.id)
            {
                self.damage_item_in_slot(&slot, durability_cost);
            }
        } else if is_spin_attack {
            self.damage_held_item(durability_cost);
        } else {
            self.damage_inventory_slot(
                &EquipmentSlot::MAIN_HAND,
                held_slot,
                &item_stack,
                durability_cost,
            );
        }

        // Vanilla `Player#attack` ends the successful-hit branch with
        // `causeFoodExhaustion(0.1F)`. Only landed hits exhaust; the miss/no-damage
        // case returned early above.
        self.add_exhaustion(0.1);

        if config.swing {}
    }

    /// Returns the durability cost for using the held item as a weapon in combat.
    /// Derived from the `Weapon` data component: items without it (e.g. shears, tools
    /// not designed for combat) take no durability damage on attack.
    /// Items with the component use its `item_damage_per_attack` value (default 1;
    /// axes, pickaxes, shovels, and hoes carry a value of 2).
    fn combat_weapon_durability_cost(stack: &ItemStack) -> i32 {
        stack
            .get_data_component::<WeaponImpl>()
            .map_or(0, |w| w.item_damage_per_attack as i32)
    }

    /// Pushes current inventory contents to the client via `CONTAINER_SET_SLOT`.
    ///
    /// `minecraft:set_player_inventory` is missing on 1.21.0/1.21.1 and is not
    /// applied to the local hotbar on later 1.21.x clients. Screen-handler slot
    /// updates are the vanilla path and (should) work on every supported version.
    pub fn sync_inventory_to_client(&self) {
        if let Ok(mut handler) = self.player_screen_handler.try_lock() {
            handler.send_content_updates();
        }

        let Ok(current_guard) = self.current_screen_handler.try_lock() else {
            return;
        };
        let current = current_guard.clone();
        drop(current_guard);

        let player_screen_ptr = Arc::as_ptr(&self.player_screen_handler).cast::<()>();
        let current_ptr = Arc::as_ptr(&current).cast::<()>();
        if player_screen_ptr == current_ptr {
            return;
        }

        if let Ok(mut handler) = current.try_lock() {
            handler.send_content_updates();
        }
    }

    pub fn try_send_slot_set_packet(&self, packet: &CSetPlayerInventory) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                if let Some(target) = bedrock_player_inventory_slot(packet.slot.0 as usize) {
                    send_bedrock_inventory_slot(bedrock, target, &packet.item.0);
                }
            }
        }
    }

    /// Broadcasts the equipment behind a changed player screen slot (armor, offhand, held hotbar slot)
    pub fn sync_screen_slot_equipment(&self, screen_slot: usize, stack: &ItemStack) {
        if let Some(slot) =
            sculith_inventory::screen_handler::player_screen_equipment_slot(screen_slot)
        {
            self.enqueue_equipment_change(&slot, stack);
        } else if (36..45).contains(&screen_slot)
            && self.inventory().get_selected_slot() as usize == screen_slot - 36
        {
            self.living_entity
                .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack.clone())]);
        }
    }

    pub fn sync_hand_slot(&self, slot_index: usize, stack: ItemStack) {
        self.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot_index as i32).into(),
            &ItemStackSerializer::from(stack.clone()),
        ));
        self.sync_inventory_to_client();

        if slot_index == self.inventory.get_selected_slot() as usize {
            self.living_entity
                .send_equipment_changes(&[(EquipmentSlot::MAIN_HAND, stack)]);
        } else if slot_index == PlayerInventory::OFF_HAND_SLOT {
            self.living_entity
                .send_equipment_changes(&[(EquipmentSlot::OFF_HAND, stack)]);
        }
    }

    /// Damages a stack through the player's item events; the caller handles inventory and break updates.
    pub fn damage_item_stack(&self, stack: &mut ItemStack, amount: i32) -> DamageResult {
        self.damage_item_stack_internal(stack, amount, true, |_| true)
    }

    /// Vanilla `ItemStack.hurtWithoutBreaking`: applies durability damage clamped at `max_damage - 1`.
    pub fn hurt_item_stack_without_breaking(
        &self,
        stack: &mut ItemStack,
        amount: i32,
    ) -> DamageResult {
        self.damage_item_stack_internal(stack, amount, false, |_| true)
    }

    fn damage_item_stack_internal(
        &self,
        stack: &mut ItemStack,
        amount: i32,
        allow_break: bool,
        commit: impl FnOnce(&ItemStack) -> bool,
    ) -> DamageResult {
        if matches!(
            self.gamemode.load(),
            GameMode::Creative | GameMode::Spectator
        ) || amount <= 0
            || !stack.is_damageable()
            || stack.is_unbreakable()
        {
            return DamageResult::Untouched;
        }

        let original_item = stack.item;
        let world = self.world();
        let player_context = world
            .server
            .upgrade()
            .zip(world.get_player_by_uuid(self.gameprofile.id));
        let amount = if let Some((server, player)) = &player_context {
            let mut event =
                crate::plugin::api::events::player::player_item_damage::PlayerItemDamageEvent::new(
                    player.clone(),
                    original_item.registry_key.to_string(),
                    amount,
                );
            server.plugin_manager.fire_blocking(server, &mut event);
            if event.cancelled {
                return DamageResult::Untouched;
            }
            event.damage
        } else {
            amount
        };

        let result = if allow_break {
            stack.damage_item(amount)
        } else {
            stack.damage_item_without_breaking(amount)
        };
        if result == DamageResult::Untouched || !commit(stack) {
            return DamageResult::Untouched;
        }
        let vehicle_type = self
            .living_entity
            .entity
            .get_vehicle()
            .map(|v| format!("minecraft:{}", v.get_entity().entity_type.resource_name));
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::ItemDurabilityChanged {
                item_id: original_item.registry_key.to_string(),
                vehicle_type,
            },
        );
        if result == DamageResult::Broken
            && let Some((server, player)) = player_context
        {
            let mut event =
                crate::plugin::api::events::player::player_item_break::PlayerItemBreakEvent::new(
                    player,
                    original_item.registry_key.to_string(),
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        result
    }

    /// Applies `amount` durability damage to the item in `slot`.
    /// Broadcasts an [`EntityStatus`] break event and syncs the slot if the item is destroyed.
    pub fn damage_item_in_slot(&self, slot: &EquipmentSlot, amount: i32) -> bool {
        let Some(slot_index) = self.inventory.equipment_slot_index(slot) else {
            return false;
        };
        self.damage_inventory_slot(
            slot,
            slot_index,
            &self.inventory.get_slot(slot_index),
            amount,
        )
    }

    pub(crate) fn damage_inventory_slot(
        &self,
        slot: &EquipmentSlot,
        slot_index: usize,
        expected: &ItemStack,
        amount: i32,
    ) -> bool {
        if amount <= 0 {
            return false;
        }
        let current = self.inventory.get_slot(slot_index);
        if current.uid != expected.uid || !current.are_equal(expected) {
            return false;
        }
        let world = self.world();
        let mut damaged = expected.clone();
        let result = self.damage_item_stack_internal(&mut damaged, amount, true, |replacement| {
            let _inventory_edit = self.hold_bedrock_inventory_edit();
            Arc::ptr_eq(&world, &self.world())
                && self.inventory.replace_slot_if_unchanged(
                    slot_index,
                    expected,
                    replacement.clone(),
                )
        });
        if result == DamageResult::Untouched {
            return false;
        }

        let break_sound = expected
            .get_data_component::<sculith_data::data_component_impl::BreakSoundImpl>()
            .and_then(|bs| match bs.sound {
                sculith_data::data_component_impl::IdOr::Id(s) => Some(s),
                sculith_data::data_component_impl::IdOr::Value(_) => None,
            });
        if result == DamageResult::Broken {
            self.increment_stat(
                statistics::StatisticCategory::Broken,
                expected.item.id as i32,
                1,
            );
            if let Some(sound) = break_sound {
                self.world().play_sound(
                    sound,
                    sculith_data::sound::SoundCategory::Players,
                    &self.living_entity.entity.pos.load(),
                );
            }
            if self.inventory.equipment_slot_index(slot) == Some(slot_index) {
                self.world().send_entity_status(
                    &self.living_entity.entity,
                    super::equipment_break_status(slot),
                    ActorEventID::None,
                );
            }
        }
        let _inventory_edit = self.hold_bedrock_inventory_edit();
        let current = self.inventory.get_slot(slot_index);
        self.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot_index as i32).into(),
            &ItemStackSerializer::from(current.clone()),
        ));
        self.sync_inventory_to_client();
        if self.inventory.equipment_slot_index(slot) == Some(slot_index) {
            self.living_entity
                .send_equipment_changes(&[(slot.clone(), current)]);
        }
        true
    }

    /// Checks and triggers location-based enchantments (e.g. Frost Walker) on the player's equipped armor.
    pub fn check_location_enchantments(&self, pos: Vector3<f64>, on_ground: bool) {
        if on_ground {
            let boots = self.inventory.get_slot(36);
            if !boots.is_empty() {
                crate::enchantment::EnchantmentHelper::on_location_changed(
                    self.get_entity(),
                    &boots,
                    pos,
                );
            }
        }
    }

    /// Convenience wrapper – damages the currently held (main-hand) item.
    pub fn damage_held_item(&self, amount: i32) -> bool {
        self.damage_item_in_slot(&EquipmentSlot::MAIN_HAND, amount)
    }

    pub fn apply_tool_damage_for_block_break(&self, state: &BlockState) {
        if matches!(
            self.gamemode.load(),
            GameMode::Creative | GameMode::Spectator
        ) {
            return;
        }

        let damage = Self::mining_tool_damage(&self.inventory().held_item(), state);
        if damage > 0 {
            self.damage_held_item(damage);
        }
    }

    pub(crate) fn mining_tool_damage(stack: &ItemStack, state: &BlockState) -> i32 {
        // Shears pay the tool component's normal cost even on instant breaks,
        // except when extinguishing fire. Creative skips this path entirely.
        let exempt = if stack.item == &sculith_data::item::Item::SHEARS {
            state.id.to_block().has_tag(&tag::Block::MINECRAFT_FIRE)
        } else {
            state.hardness <= 0.0
        };
        if exempt {
            return 0;
        }
        stack
            .get_data_component::<ToolImpl>()
            .map_or(0, |tool| tool.damage_per_block as i32)
    }

    pub fn set_respawn_point(
        &self,
        dimension: Dimension,
        block_pos: BlockPos,
        yaw: f32,
        pitch: f32,
        forced: bool,
    ) -> bool {
        self.record_respawn_point(
            RespawnPoint::new(&self.world(), dimension, block_pos, yaw, forced),
            pitch,
        )
    }

    /// Sets a respawn point in a particular world and dimension.
    pub fn set_respawn_point_in_world(
        &self,
        world: &World,
        block_pos: BlockPos,
        yaw: f32,
        pitch: f32,
        forced: bool,
    ) -> bool {
        self.record_respawn_point(
            RespawnPoint::new(world, world.dimension.clone(), block_pos, yaw, forced),
            pitch,
        )
    }

    fn record_respawn_point(&self, mut point: RespawnPoint, pitch: f32) -> bool {
        if !point.force
            && let Some(respawn_point) = self
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            && point.world_root == respawn_point.world_root
            && point.dimension == respawn_point.dimension
            && point.position == respawn_point.position
        {
            return false;
        }

        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_spawn_change::PlayerSpawnChangeEvent {
                    player: player_arc,
                    new_spawn: Some(point.position),
                    forced: point.force,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return false;
            }
            if let Some(pos) = event.new_spawn {
                point.position = pos;
            }
        }

        let pitch = Self::clamp_respawn_pitch(pitch);
        let java_spawn = CPlayerSpawnPosition::new(
            point.position,
            point.yaw,
            pitch,
            point.dimension.minecraft_name.to_owned(),
        );
        let bedrock_spawn = sculith_protocol::bedrock::client::CSetSpawnPosition {
            spawn_position_type:
                sculith_protocol::bedrock::client::SpawnPositionType::PlayerRespawn,
            block_position: point.position,
            dimension_type: respawn::bedrock_dimension_id(&point.dimension).into(),
            spawn_block_pos: point.position,
        };
        self.store_saved_respawn(point, pitch);
        self.client
            .try_enqueue_packet_editioned(&java_spawn, &bedrock_spawn);
        true
    }

    /// Find a valid spawn position around a bed.
    /// Vanilla uses a complex algorithm based on bed facing direction.
    /// We use a simplified version that tries cardinal directions first.
    fn find_bed_spawn_position(
        world: &Arc<crate::world::World>,
        bed_pos: &BlockPos,
        facing: HorizontalFacing,
    ) -> Option<Vector3<f64>> {
        // Get offsets based on bed facing direction (vanilla-like order)
        let offsets = Self::get_bed_spawn_offsets(facing);

        for (dx, dz) in offsets {
            let check_pos = BlockPos(Vector3::new(
                bed_pos.0.x + dx,
                bed_pos.0.y,
                bed_pos.0.z + dz,
            ));

            if let Some(pos) = Self::find_respawn_pos(world, &check_pos) {
                return Some(pos);
            }

            // Also try one block down (for beds on elevated platforms)
            let check_pos_down = BlockPos(Vector3::new(
                bed_pos.0.x + dx,
                bed_pos.0.y - 1,
                bed_pos.0.z + dz,
            ));
            if let Some(pos) = Self::find_respawn_pos(world, &check_pos_down) {
                return Some(pos);
            }
        }

        // Try on the bed itself as last resort
        if let Some(pos) = Self::find_respawn_pos(world, bed_pos) {
            return Some(pos);
        }

        None
    }

    /// Get spawn position offsets around a bed based on facing direction.
    /// This is a simplified version of vanilla's getAroundBedOffsets.
    fn get_bed_spawn_offsets(facing: HorizontalFacing) -> Vec<(i32, i32)> {
        let (fx, fz) = match facing {
            HorizontalFacing::North => (0, -1),
            HorizontalFacing::South => (0, 1),
            HorizontalFacing::West => (-1, 0),
            HorizontalFacing::East => (1, 0),
        };

        // Clockwise rotation
        let (rx, rz) = (-fz, fx);

        vec![
            (rx, rz),                   // Right of bed
            (-rx, -rz),                 // Left of bed
            (rx - fx, rz - fz),         // Right-back
            (-rx - fx, -rz - fz),       // Left-back
            (-fx, -fz),                 // Behind foot
            (-fx * 2, -fz * 2),         // Further behind
            (rx + fx, rz + fz),         // Right-front
            (-rx + fx, -rz + fz),       // Left-front
            (fx, fz),                   // In front
            (rx - fx * 2, rz - fz * 2), // Far right-back
        ]
    }

    /// Find a valid spawn position around a respawn anchor.
    fn find_anchor_spawn_position(
        world: &Arc<crate::world::World>,
        anchor_pos: &BlockPos,
    ) -> Option<Vector3<f64>> {
        // Vanilla VALID_HORIZONTAL_SPAWN_OFFSETS
        let horizontal_offsets: [(i32, i32); 8] = [
            (0, -1),
            (-1, 0),
            (0, 1),
            (1, 0),
            (-1, -1),
            (1, -1),
            (-1, 1),
            (1, 1),
        ];

        // Try at same level, then one down, then one up
        for dy in [0, -1, 1] {
            for (dx, dz) in horizontal_offsets {
                let check_pos = BlockPos(Vector3::new(
                    anchor_pos.0.x + dx,
                    anchor_pos.0.y + dy,
                    anchor_pos.0.z + dz,
                ));

                if let Some(pos) = Self::find_respawn_pos(world, &check_pos) {
                    return Some(pos);
                }
            }
        }

        // Also try directly above the anchor
        let above_pos = anchor_pos.up();
        Self::find_respawn_pos(world, &above_pos)
    }

    /// Check if a position is valid for respawning (vanilla Dismounting.findRespawnPos logic).
    /// Returns the spawn position if valid, None otherwise.
    fn find_respawn_pos(world: &Arc<crate::world::World>, pos: &BlockPos) -> Option<Vector3<f64>> {
        let (block, state) = world.get_block_and_state(pos);
        let below_state = world.get_block_state(&pos.down());

        // Check if block at position is invalid for spawn (e.g., inside solid block)
        if block.has_tag(&tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE) {
            return None;
        }

        // Check if block above is also invalid
        let above_block = world.get_block(&pos.up());
        if above_block.has_tag(&tag::Block::MINECRAFT_INVALID_SPAWN_INSIDE) {
            return None;
        }

        // Need solid floor below or at position
        let has_floor = below_state.is_solid() || state.is_solid();
        if !has_floor {
            return None;
        }

        // Position must not be inside a solid block
        if state.is_solid() && !state.is_air() {
            return None;
        }

        // Create player-sized bounding box at this position
        let x = f64::from(pos.0.x) + 0.5;
        let y = f64::from(pos.0.y) + 0.1;
        let z = f64::from(pos.0.z) + 0.5;
        let spawn_pos = Vector3::new(x, y, z);

        // Player dimensions: 0.6 wide, 1.8 tall
        let half_width = 0.3;
        let height = 1.8;
        let player_box = BoundingBox::new(
            Vector3::new(x - half_width, y, z - half_width),
            Vector3::new(x + half_width, y + height, z + half_width),
        );

        // Check if the space is empty (no block collisions)
        if !world.is_space_empty(player_box) {
            return None;
        }

        Some(spawn_pos)
    }

    pub fn sleep(&self, bed_head_pos: BlockPos) {
        // TODO: Stop riding

        self.get_entity().set_pose(EntityPose::Sleeping);
        // Vanilla `setPosToBed`; `to_f64` already centers X and Z.
        self.living_entity
            .entity
            .set_pos(bed_head_pos.to_f64().add_raw(0.0, 0.6875, 0.0));
        self.get_entity().set_synced_data(
            sculith_data::tracked_data::player::SLEEPING_POS_ID,
            Some(bed_head_pos),
        );
        self.get_entity().set_velocity(Vector3::default());

        self.sleeping_since.store(Some(0));
        self.sleeping_bed_pos.store(Some(bed_head_pos));
        self.set_stat(
            statistics::StatisticCategory::Custom,
            statistics::CustomStatistic::TimeSinceRest as i32,
            0,
        );
    }

    pub fn get_off_ground_speed(&self) -> f64 {
        let sprinting = self.get_entity().is_sprinting();

        if !self.get_entity().has_vehicle() {
            let fly_speed =
                self.abilities.try_lock().ok().and_then(|abilities| {
                    abilities.flying.then_some(f64::from(abilities.fly_speed))
                });

            if let Some(flying) = fly_speed {
                return if sprinting { flying * 2.0 } else { flying };
            }
        }

        if sprinting { 0.025_999_999 } else { 0.02 }
    }

    pub fn is_flying(&self) -> bool {
        self.abilities.try_lock().is_ok_and(|a| a.flying)
    }

    pub fn set_sprinting(&self, is_sprinting: bool) {
        self.living_entity.set_sprinting(is_sprinting);
    }

    #[must_use]
    pub fn get_block_speed_factor(&self) -> f32 {
        self.living_entity.get_block_speed_factor()
    }

    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.sleeping_bed_pos.load().is_some()
    }

    #[must_use]
    pub fn is_swimming(&self) -> bool {
        !self.is_flying()
            && self.gamemode.load() != GameMode::Spectator
            && self.get_entity().is_swimming()
    }

    pub(crate) fn apply_bedrock_swim_input(&self, swimming: bool) {
        let entity = self.get_entity();
        let was_swimming = entity.is_swimming();
        entity.set_swimming(swimming && self.can_swim_bedrock());
        if self.can_fit_pose(EntityPose::Swimming) {
            self.apply_player_pose();
        }
        let actual = entity.is_swimming();
        if actual == was_swimming && actual != swimming {
            // Restore the server's flag when the client predicted an invalid or vetoed change.
            entity.set_bedrock_flag(entity_data_flag::SWIMMING, actual);
        }
    }

    pub(crate) fn apply_bedrock_crawl_input(&self, crawling: bool) {
        let entity = self.get_entity();
        let was_crawling = entity.is_bedrock_crawling();
        self.update_player_pose();
        let actual = entity.is_bedrock_crawling();
        if actual == was_crawling && actual != crawling {
            // Correct predicted crawling on open ground or standing under a low ceiling.
            entity.send_bedrock_flags_two();
        }
    }

    fn can_swim_bedrock(&self) -> bool {
        let entity = self.get_entity();
        if self.is_flying() || self.gamemode.load() == GameMode::Spectator || entity.has_vehicle() {
            return false;
        }

        // The fluid cache is updated by the entity tick, after movement input.
        let position = entity.pos.load();
        let feet = BlockPos::floored_v(position);
        let world = entity.world.load();
        let (fluid, state) = world.get_fluid_and_fluid_state(&feet);
        fluid.matches_type(&Fluid::WATER)
            && position.y
                < f64::from(feet.0.y) + f64::from(world.get_fluid_height(&feet, fluid, &state))
    }

    pub fn update_swimming(&self) {
        let entity = self.get_entity();
        if matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)) {
            if entity.is_swimming() && !self.can_swim_bedrock() {
                entity.set_swimming(false);
            }
            return;
        }

        if self.is_flying() {
            entity.set_swimming(false);
        } else {
            let is_sprinting = entity.is_sprinting();
            let in_water = entity.is_in_water();
            let is_passenger = entity.has_vehicle();

            if entity.is_swimming() {
                entity.set_swimming(is_sprinting && in_water && !is_passenger);
            } else {
                let is_under_water = entity.is_under_water();
                if !is_sprinting || !is_under_water || is_passenger {
                    entity.set_swimming(false);
                    return;
                }
                let block_pos = entity.block_pos.load();
                let world = entity.world.load();
                let (fluid, _) = world.get_fluid_and_fluid_state(&block_pos);
                let is_water_block = fluid.id == sculith_data::fluid::Fluid::WATER.id
                    || fluid.id == sculith_data::fluid::Fluid::FLOWING_WATER.id;

                entity.set_swimming(is_water_block);
            }
        }
    }

    /// Vanilla `Player.startAutoSpinAttack`.
    pub fn start_auto_spin_attack(
        &self,
        activation_ticks: i32,
        dmg: f32,
        item_stack: ItemStack,
        slot: Option<EquipmentSlot>,
    ) {
        self.release_shoulders();
        self.living_entity
            .start_auto_spin_attack(activation_ticks, dmg, item_stack, slot);
        self.update_player_pose();
    }

    fn can_fit_pose(&self, pose: EntityPose) -> bool {
        let entity = self.get_entity();
        let dimensions = entity.get_dimensions(pose);
        let position = entity.pos.load();
        let aabb = BoundingBox::new_from_pos(position.x, position.y, position.z, &dimensions);
        entity
            .world
            .load()
            .is_space_empty(aabb.contract_all(1.0E-7))
    }

    #[must_use]
    pub fn get_desired_pose(&self) -> EntityPose {
        let entity = self.get_entity();
        if self.is_sleeping() {
            EntityPose::Sleeping
        } else if self.is_swimming() {
            EntityPose::Swimming
        } else if entity.is_fall_flying() {
            EntityPose::FallFlying
        } else if self.living_entity.is_auto_spin_attack() {
            EntityPose::SpinAttack
        } else if entity.is_sneaking() && !self.is_flying() {
            EntityPose::Crouching
        } else {
            EntityPose::Standing
        }
    }

    pub fn update_player_pose(&self) {
        let entity = self.get_entity();
        if !self.living_entity.is_dead_or_dying()
            && self.gamemode.load() != GameMode::Spectator
            && !entity.has_vehicle()
            && !entity.is_swimming()
            && (matches!(self.client.as_ref(), ClientPlatform::Bedrock(_))
                || !entity.is_sprinting()
                || !entity.is_under_water())
        {
            let desired = self.get_desired_pose();
            if matches!(desired, EntityPose::Standing | EntityPose::Crouching)
                && self.can_fit_pose(desired)
            {
                // Swimming fits inside both standing and crouching boxes, and cannot start here.
                entity.set_pose(desired);
                return;
            }
        }
        if !self.can_fit_pose(EntityPose::Swimming) {
            return;
        }

        self.update_swimming();
        self.apply_player_pose();
    }

    fn apply_player_pose(&self) {
        if self.living_entity.is_dead_or_dying() {
            return;
        }
        let desired_pose = self.get_desired_pose();
        let actual_pose = if self.gamemode.load() == GameMode::Spectator
            || self.get_entity().has_vehicle()
            || self.can_fit_pose(desired_pose)
        {
            desired_pose
        } else if self.can_fit_pose(EntityPose::Crouching) {
            EntityPose::Crouching
        } else {
            EntityPose::Swimming
        };

        self.get_entity().set_pose(actual_pose);
    }

    pub fn wake_up(&self) {
        let world = self.world();
        let Some(bed_pos) = self.sleeping_bed_pos.load() else {
            self.living_entity.entity.set_pose(EntityPose::Standing);
            self.sleeping_since.store(None);
            return;
        };

        if let Some(server) = world.server.upgrade()
            && let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_bed::PlayerBedLeaveEvent::new(
                    player_arc, bed_pos,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }

        let (bed, bed_state) = world.get_block_and_state_id(&bed_pos);
        if bed == &Block::STRAW_BED {
            StrawBedBlock::destroy_after_use(&world, bed_pos);
        } else if bed.has_tag(&tag::Block::MINECRAFT_BEDS) {
            crate::block::blocks::bed::BedBlock::set_occupied(
                false, &world, bed, &bed_pos, bed_state,
            );
        }

        self.living_entity.entity.set_pose(EntityPose::Standing);
        self.living_entity.entity.set_pos(self.position());
        self.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::player::SLEEPING_POS_ID,
            None::<BlockPos>,
        );

        self.set_stat(
            statistics::StatisticCategory::Custom,
            statistics::CustomStatistic::TimeSinceRest as i32,
            0,
        );

        let chunk_pos = self.living_entity.entity.chunk_pos.load();
        world.broadcast_to_chunk(
            chunk_pos,
            &CEntityAnimation::new(self.entity_id().into(), Animation::LeaveBed),
        );

        self.sleeping_since.store(Some(Self::FULL_SLEEP_TICKS));
        self.sleeping_bed_pos.store(None);
    }

    #[must_use]
    pub fn get_sleep_timer(&self) -> u8 {
        self.sleeping_since.load().unwrap_or(0)
    }

    pub(crate) fn set_tps_action_bar(&self, enabled: bool) {
        self.tps_action_bar.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn shows_tps_action_bar(&self) -> bool {
        self.tps_action_bar.load(Ordering::Relaxed)
    }

    pub fn show_title(&self, text: &TextComponent, mode: &TitleMode) {
        if let Some(client) = self.client.bedrock() {
            let title_type = match mode {
                TitleMode::Title => BedrockTitleType::Title,
                TitleMode::SubTitle => BedrockTitleType::Subtitle,
                TitleMode::ActionBar => BedrockTitleType::Actionbar,
            };
            let locale = Locale::from_str(&self.config.load().locale).unwrap_or(Locale::EnUs);
            let packet = CSetTitle::new(title_type, text.0.to_bedrock_title_text(locale), 0, 0, 0);
            if let Ok(data) = client.serialize_packet(&packet) {
                client.try_enqueue_packet(data);
            }
            return;
        }

        match mode {
            TitleMode::Title => self.try_send_client_packet(&CTitleText::new(text)),
            TitleMode::SubTitle => self.try_send_client_packet(&CSubtitle::new(text)),
            TitleMode::ActionBar => self.try_send_client_packet(&CActionBar::new(text)),
        }
    }

    pub fn send_title_animation(&self, fade_in: i32, stay: i32, fade_out: i32) {
        self.try_enqueue_packet_editioned(
            &CTitleAnimation::new(fade_in, stay, fade_out),
            &CSetTitle::new(
                BedrockTitleType::Times,
                String::new(),
                fade_in,
                stay,
                fade_out,
            ),
        );
    }

    pub fn spawn_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
    ) {
        if !CParticle::supports_plain(particle) || particle_count < 0 {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            VarInt(particle as i32),
            &[],
        );
        send_particle(self, particle, &packet);
    }

    pub fn play_sound(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            if let Some(sound) = Sound::slice().get(usize::from(sound_id))
                && let Some(name) =
                    crate::resource_pack::sounds::bedrock_event(&self.world(), sound.to_name())
                && let Some(packet) = sculith_protocol::bedrock::client::CPlaySound::new(
                    name, position, volume, pitch,
                )
            {
                client.try_enqueue_client_packet(&packet);
            }
            return;
        }
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);
        self.try_send_client_packet(&packet);
    }

    pub fn play_sound_event(
        &self,
        mut sound: SoundEvent,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            let name =
                crate::resource_pack::sounds::bedrock_event(&self.world(), &sound.sound_name)
                    .unwrap_or(sound.sound_name);
            if let Some(packet) =
                sculith_protocol::bedrock::client::CPlaySound::new(name, position, volume, pitch)
            {
                client.try_enqueue_client_packet(&packet);
            }
            return;
        }
        sound.sound_name = crate::resource_pack::sounds::java_name(sound.sound_name);
        let packet = CSoundEffect::new(IdOr::Value(sound), category, position, volume, pitch, seed);
        self.try_send_client_packet(&packet);
    }

    /// Stops a sound playing on the client.
    ///
    /// # Arguments
    ///
    /// * `sound_id`: An optional [`ResourceLocation`] specifying the sound to stop. If [`None`], all sounds in the specified category (if any) will be stopped.
    /// * `category`: An optional [`SoundCategory`] specifying the sound category to stop. If [`None`], all sounds with the specified resource location (if any) will be stopped.
    pub fn stop_sound(&self, sound_id: Option<ResourceLocation>, category: Option<SoundCategory>) {
        match self.client.as_ref() {
            ClientPlatform::Java(_) => {
                let packet = CStopSound::new(
                    sound_id.map(crate::resource_pack::sounds::java_name),
                    category,
                );
                self.try_send_client_packet(&packet);
            }
            ClientPlatform::Bedrock(client) => {
                if sound_id.is_none() && category.is_some() {
                    // A category-only stop cannot be represented without stopping
                    // unrelated sounds on Bedrock. Leave those sounds alone.
                    tracing::debug!("Bedrock does not support a category-only sound stop");
                    return;
                }
                let stop_all = sound_id.is_none();
                let sound_name = sound_id.map_or_else(String::new, |name| {
                    crate::resource_pack::sounds::bedrock_event(&self.world(), &name)
                        .unwrap_or(name)
                });
                client.try_enqueue_client_packet(&sculith_protocol::bedrock::client::CStopSound {
                    sound_name,
                    stop_all,
                    stop_music_legacy: false,
                });
            }
        }
    }

    /// Plays a custom sound event by identifier for the player.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_event(
            sculith_protocol::SoundEvent {
                sound_name: sound_name.into(),
                range: None,
            },
            category,
            position,
            volume,
            pitch,
            rand::random::<i64>(),
        );
    }

    pub fn spawn_particles(
        &self,
        particle: Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        if let Ok(count) = i32::try_from(count) {
            self.spawn_particle(pos, offset, max_speed, count, particle);
        }
    }

    pub fn send_block_change(&self, location: BlockPos, state_id: u16) {
        let je_packet = CBlockUpdate::new(location, (state_id as i32).into());
        let be_packet = sculith_protocol::bedrock::client::update_block::CUpdateBlock::new(
            location,
            sculith_data::BlockState::to_be_network_id(sculith_data::BlockStateId::new_or_air(
                state_id,
            )),
        );
        self.try_enqueue_packet_editioned(&je_packet, &be_packet);
    }

    pub fn reset_block_change(&self, location: BlockPos) {
        let state_id = self.world().get_block_state_id(&location);
        self.send_block_change(location, state_id.as_u16());
    }

    pub fn send_hurt_animation(&self, yaw: f32) {
        let je_packet = CHurtAnimation::new(self.entity_id().into(), yaw);
        let be_packet = SActorEvent {
            target_runtime_id: VarULong(self.entity_id() as u64),
            event_id: ActorEventID::Hurt,
            data: VarInt(0),
            fire_at_position: None,
        };
        self.try_enqueue_packet_editioned(&je_packet, &be_packet);
    }

    pub fn open_book(&self, hand: Hand) {
        let hand_val = match hand {
            Hand::Right => 0,
            Hand::Left => 1,
        };
        let packet = COpenBook::new(hand_val.into());
        self.try_send_client_packet(&packet);
    }

    /// Native plugins may show a client-only sign. Opening it does not grant
    /// permission to write a real block entity at the same coordinates.
    pub fn open_sign_editor(&self, location: BlockPos, is_front_text: bool) {
        self.open_sign(location, is_front_text, true);
    }

    pub(crate) fn try_open_sign_editor(&self, location: BlockPos, is_front_text: bool) -> bool {
        self.open_sign(location, is_front_text, false)
    }

    pub(crate) fn allow_sign_editor(&self, world: &World, location: BlockPos, front: bool) -> bool {
        use crate::plugin::api::events::player::player_open_sign::PlayerOpenSignEvent;
        let actor = || {
            world.get_player_by_uuid(self.gameprofile.id).filter(|p| {
                std::ptr::eq(p.as_ref(), self) && std::ptr::eq(p.world().as_ref(), world)
            })
        };
        let (Some(server), Some(player)) = (world.server.upgrade(), actor()) else {
            return false;
        };
        let mut event = PlayerOpenSignEvent {
            player,
            block_pos: location,
            is_front: front,
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        !event.cancelled
            && event.block_pos == location
            && event.is_front == front
            && std::ptr::eq(event.player.as_ref(), self)
            && actor().is_some()
    }

    fn open_sign(&self, location: BlockPos, is_front_text: bool, allow_virtual: bool) -> bool {
        let world = self.world();
        // Before Java 1.20 the protocol has only the front face.
        let front = is_front_text
            || self
                .client
                .java()
                .is_some_and(|client| client.version.load() < JavaMinecraftVersion::V_1_20);
        if let Some(entity) = world.get_block_entity(&location) {
            let Some(sign) =
                crate::block::entities::sign::SignEntityRef::from_block_entity(&*entity)
            else {
                return false;
            };
            if !sign.begin_edit(&world, &entity, self, front) {
                return false;
            }
        } else if !allow_virtual
            || !self.allow_sign_editor(&world, location, front)
            || world.get_block_entity(&location).is_some()
        {
            return false;
        }
        self.try_enqueue_packet_editioned(
            &COpenSignEditor::new(location, front),
            &sculith_protocol::bedrock::client::open_sign::COpenSign::new(location, front),
        );
        true
    }

    pub fn set_velocity(&self, velocity: Vector3<f64>) {
        if let Some(velocity) = self.fire_velocity_event(velocity) {
            let entity = &self.living_entity.entity;
            entity.velocity.store(velocity);
            entity.send_velocity_to_watchers();
            self.send_own_velocity(velocity);
        }
    }

    /// Fires `PlayerVelocityEvent` -> `None` if cancelled, else the velocity to send
    pub fn fire_velocity_event(&self, velocity: Vector3<f64>) -> Option<Vector3<f64>> {
        let (Some(player), Some(server)) = (
            self.world().get_player_by_uuid(self.gameprofile.id),
            self.world().server.upgrade(),
        ) else {
            return Some(velocity);
        };
        let mut event = crate::plugin::api::events::player::player_velocity::PlayerVelocityEvent {
            player,
            velocity,
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        (!event.cancelled).then_some(event.velocity)
    }

    /// Vanilla `hurtMarked` send: `PlayerVelocityEvent`, then watchers and the own client.
    pub fn send_hurt_velocity(&self) {
        let entity = self.get_entity();
        let Some(velocity) = self.fire_velocity_event(entity.velocity.load()) else {
            // Cancelled -> back to the motion the client has, watchers get that instead
            entity.velocity.store(entity.known_movement());
            entity.velocity_dirty.store(true, Ordering::SeqCst);
            return;
        };
        entity.velocity.store(velocity);
        entity.send_velocity_to_watchers();
        self.send_own_velocity(velocity);
    }

    /// Server motion to the own client. For Bedrock -> tagged with the last processed input tick.
    pub fn send_own_velocity(&self, velocity: Vector3<f64>) {
        if let Some(client) = self.client.bedrock() {
            client.own_motion_age.store(self.world().get_world_age());
            client
                .own_motion_tick
                .store(client.input_tick.load(Ordering::Relaxed), Ordering::Relaxed);
            client
                .push_residual
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        self.try_enqueue_packet_editioned(
            &CEntityVelocity::new(self.entity_id().into(), velocity),
            &self.own_motion_packet(velocity),
        );
    }

    fn own_motion_packet(&self, velocity: Vector3<f64>) -> CSetActorMotion {
        let tick = self
            .client
            .bedrock()
            .map_or(0, |client| client.input_tick.load(Ordering::Relaxed));
        CSetActorMotion {
            target_runtime_id: VarULong(self.entity_id() as u64),
            motion: velocity.to_f32_lossy(),
            tick: VarULong(tick),
        }
    }

    /// Vanilla `LivingEntity.knockback`, sent to the player like a hit with `PlayerVelocityEvent`
    pub fn apply_knockback(&self, strength: f64, x: f64, z: f64) {
        let entity = &self.living_entity.entity;
        entity.apply_knockback(strength, x, z, None);
        entity.mark_hurt();
    }

    pub fn set_movement_locked(&self, locked: bool) {
        self.is_movement_locked.store(locked, Ordering::Relaxed);
    }

    pub fn is_movement_locked(&self) -> bool {
        self.is_movement_locked.load(Ordering::Relaxed)
    }

    pub fn set_freeze_ticks(&self, ticks: i32) {
        self.living_entity.entity.set_frozen_ticks(ticks);
    }

    pub fn get_freeze_ticks(&self) -> i32 {
        self.living_entity.entity.get_frozen_ticks()
    }

    pub fn send_game_event(
        &self,
        event: sculith_protocol::java::client::play::GameEvent,
        value: f32,
    ) {
        let packet = CGameEvent::new(event, value);
        self.try_send_client_packet(&packet);
    }

    /// Sends custom server links to the player (displayed in the client Esc pause menu).
    pub fn set_server_links(&self, links: &[sculith_protocol::Link<'_>]) {
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let link_strings = links.iter().map(|l| l.url.clone()).collect();
            let mut event =
                crate::plugin::api::events::player::player_links_send::PlayerLinksSendEvent::new(
                    player_arc,
                    link_strings,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        let packet = CPlayServerLinks::new(links);
        self.try_send_client_packet(&packet);
    }

    pub fn process_inbound_packets(&self) {
        self.process_inbound_packets_with_commands(None, None);
    }

    pub(crate) fn process_inbound_packets_with_commands(
        &self,
        commands: Option<PlayerCommandIngress<'_>>,
        world_owner: Option<&Arc<World>>,
    ) {
        const MAX_PACKETS_PER_TICK: usize = 64;

        let client = match self.client.as_ref() {
            ClientPlatform::Java(client) => client,
            ClientPlatform::Bedrock(client) => {
                client.drain_world_input(self, commands, world_owner, MAX_PACKETS_PER_TICK);
                return;
            }
        };
        // Player::tick runs after the world's block-update flush. Acknowledge the previous tick's
        // predictions here so Java clients receive the authoritative block states before resolving
        // those predictions. Sending the ACK from the packet loop would make doors and other
        // predicted blocks briefly revert because their updates are not flushed until the next tick.
        let seq = client.packet_sequence.swap(-1, Ordering::Relaxed);
        if seq != -1 {
            client.try_send_packet(&CAcknowledgeBlockChange::new(seq.into()));
        }

        if self.inbound_packets.is_empty() && !self.java_storage.waiting() {
            return;
        }

        let world = self.world();
        let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id) else {
            return;
        };
        let Some(server_arc) = world.server.upgrade() else {
            return;
        };
        if !std::ptr::eq(self, player_arc.as_ref())
            || world_owner.is_some_and(|owner| !Arc::ptr_eq(owner, &world))
            || client.is_closed()
        {
            return;
        }
        // An already authorized click owns the head of the stream, including
        // when the client sent no more packets while awaiting the slot update.
        if self.java_storage.waiting() && !player_arc.resume_storage_click(&server_arc) {
            return;
        }
        for _ in 0..MAX_PACKETS_PER_TICK {
            let Some(packet) = self.inbound_packets.pop() else {
                break;
            };
            if client.is_closed() {
                break;
            }
            if let Err(e) =
                client.handle_queued_play_packet(&player_arc, &server_arc, &packet, commands)
            {
                if e.is_kick() {
                    if let Some(kick_reason) = e.client_kick_reason() {
                        client.try_kick(&TextComponent::text(kick_reason));
                    } else {
                        client.try_kick(&TextComponent::text(format!(
                            "Error while handling incoming packet {e}"
                        )));
                    }
                }
                log_at_level!(
                    e.severity(),
                    "Failed to handle play packet id {} (payload {} bytes): {}",
                    packet.id,
                    packet.payload.len(),
                    e
                );
            }
            if self.java_storage.waiting() {
                break;
            }
        }
    }

    /// Inbound packets go first, for all players, so every tick sees this tick's moves.
    pub fn tick<'a>(&'a self, server: &'a Server) {
        self.tick_with_deadline(server, None);
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) fn tick_with_deadline(&self, server: &Server, deadline: Option<TickDeadline>) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            client.tick_network_latency(self);
        }
        self.tick_shoulders();

        if self.is_spectator() {
            self.living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        if let Some(camera_id) = self.camera_target_id.load() {
            if camera_id == self.entity_id() {
                self.camera_target_id.store(None);
            } else {
                let world = self.world();
                let target = world
                    .get_player_by_id(camera_id)
                    .map(|p| Arc::clone(&p) as Arc<dyn EntityBase>)
                    .or_else(|| world.get_entity_by_id(camera_id));
                if let Some(target) = target {
                    let target_pos = target.get_entity().pos.load();
                    let player_pos = self.living_entity.entity.pos.load();
                    if player_pos != target_pos {
                        self.living_entity.entity.set_pos(target_pos);
                        if let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
                            crate::world::chunker::update_position(&p);
                        }
                    }
                } else {
                    // Target no longer exists, reset camera back to player
                    self.camera_target_id.store(None);
                    self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
                }
            }
        }

        if let Ok(current_screen_handler_guard) = self.current_screen_handler.try_lock() {
            let current_screen_handler = current_screen_handler_guard.clone();
            drop(current_screen_handler_guard);
            let is_invalid = current_screen_handler
                .try_lock()
                .is_ok_and(|screen_handler| !self.can_use_screen(&*screen_handler));

            if is_invalid {
                if let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
                    p.close_handled_screen();
                }
            } else if let Ok(mut screen_handler) = current_screen_handler.try_lock() {
                screen_handler.send_content_updates();
            }
        }

        // Statistics updates
        if let Ok(mut stats) = self.stats.try_lock() {
            stats.increment_custom(statistics::CustomStatistic::PlayTime, 1);
            stats.increment_custom(statistics::CustomStatistic::TotalWorldTime, 1);
            if !self.living_entity.dead.load(Ordering::Relaxed)
                && self.living_entity.health.load() > 0.0
            {
                stats.increment_custom(statistics::CustomStatistic::TimeSinceDeath, 1);
            }
            if !self.is_sleeping() {
                stats.increment_custom(statistics::CustomStatistic::TimeSinceRest, 1);
            }
            if self.living_entity.entity.sneaking.load(Ordering::Relaxed) {
                stats.increment_custom(statistics::CustomStatistic::SneakTime, 1);
            }
        }

        self.tick_experience_pickup(server, deadline);
        self.warden_spawn_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tick();
        self.enqueue_loaded_chunks();
        self.tick_chunk_delivery(server, deadline);
        self.try_bedrock_spawn();
        self.tick_counter.fetch_add(1, Ordering::Relaxed);
        if let Some(client) = self.client.bedrock() {
            client.tick_item_cooldowns(server, self, deadline);
        }
        self.living_entity
            .entity
            .tick_count
            .fetch_add(1, Ordering::Relaxed);
        if let Some(sleeping_since) = self.sleeping_since.load() {
            if self.is_sleeping() {
                self.sleeping_since.store(Some(
                    sleeping_since.saturating_add(1).min(Self::FULL_SLEEP_TICKS),
                ));
            } else if sleeping_since > 0
                && sleeping_since.saturating_add(1) < Self::SLEEP_TIMER_RESET_TICKS
            {
                self.sleeping_since
                    .store(Some(sleeping_since.saturating_add(1)));
            } else {
                self.sleeping_since.store(None);
            }
        }

        if self.living_entity.health.load() <= 0.0 {
            self.reset_mining();
        }

        let delayed_destroy = self.has_delayed_destroy.load(Ordering::Relaxed);
        let mining = self.mining.load(Ordering::Relaxed);
        // Regional hotbar changes must wait through tool checks, drops and damage.
        let held_item = self
            .client
            .bedrock()
            .filter(|client| (delayed_destroy || mining) && client.is_current_protocol())
            .map(|_| self.living_entity.hold_effect_edit());
        if delayed_destroy && let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id) {
            p.tick_delayed_destroy();
        } else if mining
            // The region may have cancelled while the world acquired the tool guard.
            && self.mining.load(Ordering::Relaxed)
            && let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let pos = *p
                .mining_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let world = p.world();
            let state = world.get_block_state(&pos);
            // Is the block broken?
            if state.is_air() {
                p.stop_mining();
            } else {
                let baseline = p.mining_ticks_since(p.start_mining_time.load(Ordering::Relaxed));
                if let Some(client) = p.client.bedrock() {
                    if let Some(elapsed) =
                        client.tick_mining_clock(server, &p, &world, pos, state.id, deadline)
                    {
                        if p.continue_mining(pos, &world, state, elapsed) {
                            p.stop_mining();
                            if elapsed <= baseline
                                || p.is_current_mining_target(&world, pos, state.id)
                            {
                                p.break_block(&pos);
                            }
                        }
                    } else {
                        p.stop_mining();
                    }
                } else {
                    p.continue_mining(pos, &world, state, baseline);
                }
            }
        }
        drop(held_item);
        self.last_attacked_ticks.fetch_add(1, Ordering::Relaxed);

        self.living_entity
            .tick_with_deadline(self, server, deadline);
        self.update_bedrock_shield_sneaking();

        self.breath_manager.tick_with_deadline(self, deadline);

        let level_info = self.world().level_info.load_full();
        if level_info.difficulty == Difficulty::Peaceful {
            let tick_count = self.tick_counter.load(Ordering::Relaxed);
            let recovered_food = tick_count % 10 == 0 && {
                let _abilities = self.lock_abilities_and_hunger();
                let needs_food = self.hunger_manager.level.load() < 20;
                if needs_food {
                    self.hunger_manager.add_hunger(1);
                }
                needs_food
            };
            if level_info.game_rules.natural_health_regeneration
                && tick_count % 20 == 0
                && self.can_food_heal()
            {
                self.heal(1.0);
            } else if recovered_food {
                self.send_health();
            }
        }

        self.hunger_manager.tick_with_deadline(self, deadline);

        self.tick_flight_time(server);
        self.tick_fall_flying();
        // Vanilla updates pose in PlayerEntity#tick after super.tick().
        self.update_player_pose();
        self.check_inventory_advancements();
        if self.tick_counter.load(Ordering::Relaxed) % 20 == 0 {
            self.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::Location,
            );
            self.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::Tick,
            );
        }
        if let Ok(mut adv) = self.advancements.try_lock() {
            adv.flush_dirty(self, true);
        }

        // experience handling
        self.tick_experience();
        self.tick_health();
        self.tick_raid_omen();
        self.tick_maps(server);

        // Anti-spam counter decay
        let anti_spam = &server.advanced_config.chat.anti_spam;
        if anti_spam.enabled && anti_spam.decay_per_tick > 0 {
            let _ = self.chat_spam_tick_count.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |count| Some(count.saturating_sub(anti_spam.decay_per_tick)),
            );
        }

        // Timeout/keep alive handling
        self.tick_client_load_timeout();
        // Idle timeout handling
        let now = Instant::now();
        let idle_timeout_minutes = server.player_idle_timeout.load(Ordering::Relaxed);
        if idle_timeout_minutes > 0 {
            let idle_duration = now.duration_since(self.last_action_time.load());
            if idle_duration >= Duration::from_secs(idle_timeout_minutes as u64 * 60) {
                self.kick(
                    DisconnectReason::KickedForIdle,
                    &TextComponent::translate_cross(
                        translation::java::MULTIPLAYER_DISCONNECT_IDLING,
                        translation::java::MULTIPLAYER_DISCONNECT_IDLING,
                        [],
                    ),
                );
            }
        }
    }

    pub(crate) fn mining_ticks_since(&self, starting_time: i32) -> i32 {
        self.tick_counter.load(Ordering::Relaxed) - starting_time + 1
    }

    pub(crate) fn is_current_mining_target(
        &self,
        world: &World,
        position: BlockPos,
        state: BlockStateId,
    ) -> bool {
        std::ptr::eq(self.get_entity().world.load().as_ref(), world)
            && self.can_interact_with_block_at(&position, 1.0)
            && world.get_block_state_id(&position) == state
    }

    pub(crate) fn is_valid_mining_start(
        &self,
        world: &World,
        position: BlockPos,
        state: BlockStateId,
        gamemode: GameMode,
    ) -> bool {
        self.has_client_loaded()
            && !self.living_entity.is_dead_or_dying()
            && self.gamemode.load() == gamemode
            && self.is_current_mining_target(world, position, state)
    }

    pub(crate) fn block_damage_insta_break(
        self: &Arc<Self>,
        server: &Arc<Server>,
        world: &World,
        position: BlockPos,
        state: &BlockState,
        gamemode: GameMode,
    ) -> Option<bool> {
        let Some(event) = server.plugin_manager.fire_blocking_lazy(server, || {
            BlockDamageEvent::new(
                self.clone(),
                Block::from_state_id(state.id),
                position,
                false,
            )
        }) else {
            return Some(false);
        };

        // A plugin can move the player or replace the target while handling the start.
        (!event.cancelled && self.is_valid_mining_start(world, position, state.id, gamemode))
            .then_some(event.insta_break)
    }

    fn continue_mining(
        &self,
        location: BlockPos,
        world: &World,
        state: &BlockState,
        elapsed_ticks: i32,
    ) -> bool {
        let speed = block::calc_block_breaking(self, state, Block::from_state_id(state.id));
        let total_progress = speed * elapsed_ticks as f32;
        let stage = BlockBreakingProgress::stage_at(total_progress);
        let old_speed = self
            .current_block_breaking_speed
            .swap(speed.to_bits(), Ordering::Relaxed);
        let speed_changed = old_speed != speed.to_bits();
        if stage != self.current_block_destroy_stage.load(Ordering::Relaxed) || speed_changed {
            world.set_block_breaking(
                &self.living_entity.entity,
                location,
                BlockBreakingProgress::Update {
                    stage,
                    speed: speed_changed.then_some(speed),
                },
            );
            self.current_block_destroy_stage
                .store(stage, Ordering::Relaxed);
        }
        total_progress >= 1.0
    }

    /// Vanilla `hasDelayedDestroy`: keep a below-threshold finish alive until tick reaches 1.0.
    pub(crate) fn start_delayed_destroy(&self, position: BlockPos) {
        if !self.has_delayed_destroy.load(Ordering::Relaxed) {
            self.has_delayed_destroy.store(true, Ordering::Relaxed);
            *self
                .delayed_destroy_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = position;
            self.delayed_tick_start.store(
                self.start_mining_time.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            self.mining.store(false, Ordering::Relaxed);
        }
    }

    /// Advances vanilla's delayed destroy state and breaks the block at full progress.
    pub(crate) fn tick_delayed_destroy(self: &Arc<Self>) {
        let position = *self
            .delayed_destroy_pos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let world = self.world();
        let state = world.get_block_state(&position);
        if state.is_air() {
            self.has_delayed_destroy.store(false, Ordering::Relaxed);
            self.current_block_destroy_stage
                .store(-1, Ordering::Relaxed);
            self.current_block_breaking_speed
                .store(0, Ordering::Relaxed);
            return;
        }

        let starting_time = self.delayed_tick_start.load(Ordering::Relaxed);
        let speed = block::calc_block_breaking(self, state, Block::from_state_id(state.id));
        if speed <= 0.0 {
            self.has_delayed_destroy.store(false, Ordering::Relaxed);
            self.refuse_delayed_destroy(&world, position, state);
        } else if self.continue_mining(
            position,
            &world,
            state,
            self.mining_ticks_since(starting_time),
        ) {
            self.has_delayed_destroy.store(false, Ordering::Relaxed);
            if !self.break_block(&position) {
                self.refuse_delayed_destroy(&world, position, state);
            }
        } else {
            return;
        }
        self.current_block_destroy_stage
            .store(-1, Ordering::Relaxed);
        self.current_block_breaking_speed
            .store(0, Ordering::Relaxed);
    }

    /// Stops the delayed break animation and resynchronizes the target block.
    fn refuse_delayed_destroy(&self, world: &Arc<World>, position: BlockPos, state: &BlockState) {
        world.set_block_breaking(
            &self.living_entity.entity,
            position,
            BlockBreakingProgress::Stop,
        );
        self.try_send_client_packet(&CBlockUpdate::new(
            position,
            VarInt(i32::from(state.id.as_u16())),
        ));
    }

    /// Clears normal and delayed mining state without sending block updates.
    pub(crate) fn reset_mining(&self) {
        let _inventory_edit = self.hold_bedrock_inventory_edit();
        self.mining.store(false, Ordering::Relaxed);
        if let Some(client) = self.client.bedrock() {
            client.clear_mining_clock();
        }
        self.has_delayed_destroy.store(false, Ordering::Relaxed);
        self.current_block_destroy_stage
            .store(-1, Ordering::Relaxed);
        self.current_block_breaking_speed
            .store(0, Ordering::Relaxed);
    }

    pub(crate) fn stop_mining(&self) {
        let was_mining = self.mining.swap(false, Ordering::Relaxed);
        if let Some(client) = self.client.bedrock() {
            client.clear_mining_clock();
        }
        let stage = self.current_block_destroy_stage.swap(-1, Ordering::Relaxed);
        self.current_block_breaking_speed
            .store(0, Ordering::Relaxed);

        if was_mining || stage >= 0 {
            let pos = *self
                .mining_pos
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.world().set_block_breaking(
                &self.living_entity.entity,
                pos,
                BlockBreakingProgress::Stop,
            );
        }
    }

    pub fn jump(&self) {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .increment_custom(statistics::CustomStatistic::Jump, 1);
        if self.living_entity.entity.is_sprinting() {
            self.add_exhaustion(0.2);
        } else {
            self.add_exhaustion(0.05);
        }
    }

    /// Equipment slots with a glider that can still take damage, vanilla `canGlideUsing`
    fn glider_slots(&self) -> Vec<EquipmentSlot> {
        std::iter::once(EquipmentSlot::MAIN_HAND)
            .chain(self.inventory.equipment_slots.values().cloned())
            .filter(|slot| {
                self.inventory
                    .equipment_slot_index(slot)
                    .is_some_and(|index| {
                        let stack = self.inventory.get_slot(index);
                        stack.get_data_component::<GliderImpl>().is_some()
                            && stack
                                .get_data_component::<EquippableImpl>()
                                .is_some_and(|equippable| equippable.slot == slot)
                            && !stack.next_damage_will_break()
                    })
            })
            .collect()
    }

    /// Vanilla `Player.canGlide`
    pub fn can_glide(&self) -> bool {
        let entity = &self.living_entity.entity;
        !self.is_flying()
            && !entity.on_ground.load(Ordering::Relaxed)
            && !entity.has_vehicle()
            && !self.living_entity.has_effect(&StatusEffect::LEVITATION)
            && !self.glider_slots().is_empty()
    }

    /// Vanilla `tryToStartFallFlying`, for the glide request of both editions
    pub fn try_to_start_fall_flying(&self, server: &Arc<Server>) -> bool {
        let entity = &self.living_entity.entity;
        if entity.is_fall_flying() || !self.can_glide() || entity.is_in_liquid() {
            return false;
        }
        let mut event =
            crate::plugin::api::events::entity::entity_toggle_glide::EntityToggleGlideEvent::new(
                entity.entity_id,
                true,
            );
        server.plugin_manager.fire_blocking(server, &mut event);
        if event.cancelled || !event.is_gliding {
            return false;
        }
        entity.set_fall_flying(true);
        true
    }

    /// Fires `EntityToggleGlideEvent` for a stop -> `false` if a plugin keeps the glide
    pub fn glide_stop_allowed(&self) -> bool {
        let Some(server) = self.world().server.upgrade() else {
            return true;
        };
        let mut event =
            crate::plugin::api::events::entity::entity_toggle_glide::EntityToggleGlideEvent::new(
                self.entity_id(),
                false,
            );
        server.plugin_manager.fire_blocking(&server, &mut event);
        !event.cancelled && !event.is_gliding
    }

    fn try_to_stop_fall_flying(&self) -> bool {
        let entity = self.get_entity();
        if !entity.is_fall_flying() || !self.glide_stop_allowed() {
            return false;
        }
        entity.set_fall_flying(false);
        self.fall_fly_ticks.store(0, Ordering::Relaxed);
        true
    }

    /// Vanilla `updateFallFlying`: ends the glide once it isn't possible, wears the glider every second
    fn tick_fall_flying(&self) {
        let entity = &self.living_entity.entity;
        if !entity.is_fall_flying() {
            self.fall_fly_ticks.store(0, Ordering::Relaxed);
            return;
        }
        // Vanilla `checkFallDistanceAccumulation`: only a steep dive builds it up. In the tick,
        // so a landing move has already taken its damage.
        if entity.movement.load().y > -0.5 && self.living_entity.fall_distance.load() > 1.0 {
            self.living_entity.fall_distance.store(1.0);
        }
        if !self.can_glide() {
            self.try_to_stop_fall_flying();
            return;
        }
        let ticks = self.fall_fly_ticks.fetch_add(1, Ordering::Relaxed) + 1;
        if ticks % 10 == 0 {
            if ticks % 20 == 0 {
                let slots = self.glider_slots();
                if !slots.is_empty() {
                    self.damage_item_in_slot(&slots[rand::random_range(0..slots.len())], 1);
                }
            }
            self.world().emit_game_event(
                sculith_data::game_event::GameEvent::ElytraGlide.name(),
                entity.pos.load(),
            );
        }
    }

    /// Vanilla `handleFallFlyingCollisions`: the speed lost into a wall is taken as damage
    fn handle_fall_flying_collision(&self, last_speed: f64, new_speed: f64) {
        let damage = (last_speed - new_speed).mul_add(10.0, -3.0) as f32;
        if damage > 0.0 {
            self.play_entity_sound(
                LivingEntity::get_fall_damage_sound(self, damage as i32),
                1.0,
                1.0,
            );
            // Through the player checks (creative, loading in, shoulders)
            self.damage(self, damage, DamageType::FLY_INTO_WALL);
        }
    }

    /// Vanilla `doCheckFallDamage` from the move handlers of both editions, plus the
    /// glide wall check vanilla runs in its server travel.
    pub fn do_check_fall_damage(
        &self,
        movement: Vector3<f64>,
        on_ground: bool,
        horizontal_collision: bool,
    ) {
        // Vanilla `handlePlayerKnownMovement`
        let last_move = self.living_entity.entity.movement.swap(movement);
        if self.is_flying()
            || self.living_entity.health.load() <= 0.0
            || self.living_entity.dead.load(Ordering::Relaxed)
        {
            return;
        }
        let fall_distance = self.living_entity.fall_distance.load();
        if self.spawn_extra_particles_on_fall.load(Ordering::Relaxed)
            && on_ground
            && fall_distance > 0.0
        {
            let pos = self.living_entity.entity.get_pos_with_y_offset(0.2).0;
            let on_state = self.world().get_block_state(&pos);
            let centered = Vector3::new(
                f64::from(pos.0.x) + 0.5,
                f64::from(pos.0.y) + 1.0,
                f64::from(pos.0.z) + 0.5,
            );
            let particles = (50.0 * fall_distance).clamp(0.0, 200.0) as i32;
            self.world().spawn_block_particle(
                centered,
                Vector3::new(0.3, 0.3, 0.3),
                0.15,
                particles,
                on_state.id.as_u16(),
            );
            self.spawn_extra_particles_on_fall
                .store(false, Ordering::Relaxed);
        }
        // Fall damage comes with the move packet, the glide wall damage with the tick after it
        self.living_entity.fall(self, movement.y, on_ground);
        if horizontal_collision && self.living_entity.entity.is_fall_flying() {
            self.handle_fall_flying_collision(
                last_move.horizontal_length(),
                movement.horizontal_length(),
            );
        }
    }

    /// Vanilla `playMuffledStepSound`: the block under a carpet or under water, quieter and lower.
    fn play_muffled_step_sound(&self, state: &BlockState) {
        super::block_sound::step(self, state, 0.05, 0.8);
    }

    pub fn progress_motion(&self, delta_pos: Vector3<f64>) {
        // TODO: gliding...
        let entity = &self.living_entity.entity;
        let exhaustion = if self.is_swimming() || entity.is_submerged_in_water() {
            Self::movement_exhaustion(delta_pos.length(), 0.01)
        } else if entity.is_in_water() {
            Self::movement_exhaustion(delta_pos.horizontal_length(), 0.01)
        } else if self.living_entity.climbing.load(Ordering::Relaxed) {
            None
        } else if entity.on_ground.load(Ordering::Relaxed) {
            Self::grounded_movement_exhaustion(delta_pos, entity.is_sprinting())
        } else {
            None
        };
        if let Some(exhaustion) = exhaustion {
            self.add_exhaustion(exhaustion);
        }
    }

    fn grounded_movement_exhaustion(movement: Vector3<f64>, sprinting: bool) -> Option<f32> {
        let rate = if sprinting { 0.1 } else { 0.0 };
        Self::movement_exhaustion(movement.horizontal_length(), rate)
    }

    fn movement_exhaustion(distance: f64, rate: f32) -> Option<f32> {
        let cm = (distance * 100.0).round() as f32;
        (cm > 0.0).then_some(rate * cm * 0.01)
    }

    #[must_use]
    pub fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    #[must_use]
    pub fn supports_player_loaded(&self) -> bool {
        match self.client.as_ref() {
            ClientPlatform::Java(client) => client.version.load() >= JavaMinecraftVersion::V_1_21_4,
            ClientPlatform::Bedrock(_) => true,
        }
    }

    #[must_use]
    pub fn has_client_loaded(&self) -> bool {
        if !self.supports_player_loaded() {
            return true;
        }
        self.client_loaded.load(Ordering::Relaxed)
            || self.client_loaded_timeout.load(Ordering::Relaxed) == 0
    }

    pub fn set_client_loaded(&self, loaded: bool) {
        if !self.supports_player_loaded() {
            self.client_loaded.store(true, Ordering::Relaxed);
            self.client_loaded_timeout.store(0, Ordering::Relaxed);
            return;
        }
        if !loaded {
            self.client_loaded_timeout.store(60, Ordering::Relaxed);
        }
        self.client_loaded.store(loaded, Ordering::Relaxed);
    }

    /// Spawns a Bedrock player once five chunks are queued ahead of `PlayerSpawn`.
    fn try_bedrock_spawn(&self) {
        let ClientPlatform::Bedrock(bedrock_client) = self.client.as_ref() else {
            return;
        };
        if !bedrock_client.try_queue_player_spawn(self) {
            return;
        }
        let world = self.world();
        world.sync_bedrock_game_rules(bedrock_client);
        world.sync_bedrock_weather(bedrock_client);
        self.send_time(&world);
        world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_command_completions(&world, bedrock_client);
        self.send_scoreboard();
        self.send_health();
        if self.living_entity.health.load() <= 0.0
            && self.send_bedrock_respawn_state(RespawnState::SearchingForSpawn)
        {
            rejoin_respawn::note(bedrock_client, self, RejoinPhase::SearchingQueued);
        } else {
            rejoin_respawn::abort(bedrock_client, self);
        }
    }

    pub fn get_attack_cooldown_progress(&self, tps: f64, base_time: f64, attack_speed: f64) -> f64 {
        let x = f64::from(self.last_attacked_ticks.load(Ordering::Acquire)) + base_time;

        let progress_per_tick = tps / attack_speed;
        let progress = x / progress_per_tick;
        progress.clamp(0.0, 1.0)
    }

    pub async fn fire_packet_sent<P: Send + Sync + std::any::Any>(
        self: &Arc<Self>,
        packet: P,
        packet_id: i32,
        payload: Bytes,
    ) -> bool {
        let server = self.world().server.upgrade();
        if let Some(server) = server {
            let mut event =
                PacketSentEvent::new(self.clone(), packet_id, payload, Arc::new(packet));
            server.plugin_manager.fire(&server, &mut event).await;
            return event.cancelled;
        }
        false
    }

    pub(crate) async fn fire_packet_sent_event_no_obj(
        self: &Arc<Self>,
        packet_id: i32,
        payload: Bytes,
    ) -> PacketSentEvent {
        let mut event = PacketSentEvent::new_raw(self.clone(), packet_id, payload);
        if let Some(server) = self.world().server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;
        }
        event
    }

    pub async fn fire_packet_sent_no_obj(self: &Arc<Self>, packet_id: i32, payload: Bytes) -> bool {
        self.fire_packet_sent_event_no_obj(packet_id, payload)
            .await
            .cancelled
    }

    pub const fn entity_id(&self) -> i32 {
        self.living_entity.entity.entity_id
    }

    /// Sets the player's camera target entity ID.
    /// If `target_id` matches the player's own entity ID, resets the camera back to the player.
    pub fn set_camera_entity_id(&self, target_id: i32) {
        if target_id == self.entity_id() {
            self.camera_target_id.store(None);
            self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
        } else {
            self.camera_target_id.store(Some(target_id));
            self.try_send_client_packet(&CSetCamera::new(target_id.into()));
        }
    }

    /// Resets the player's camera back to their own perspective.
    pub fn reset_camera(&self) {
        self.camera_target_id.store(None);
        self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
    }

    pub(crate) fn attach_bedrock_camera(&self, target: &Entity) -> bool {
        self.client
            .bedrock()
            .is_some_and(|client| client.attach_camera(self, target))
    }

    pub(crate) fn detach_bedrock_camera(&self) -> bool {
        self.client
            .bedrock()
            .is_some_and(|client| client.detach_camera(self))
    }

    pub(crate) fn clear_bedrock_camera(&self) -> bool {
        self.client
            .bedrock()
            .is_some_and(|client| client.clear_camera(self))
    }

    /// Gets the entity ID of the entity that the player's camera is currently attached to,
    /// or the player's own entity ID if not overridden.
    pub fn get_camera_entity_id(&self) -> i32 {
        self.camera_target_id
            .load()
            .unwrap_or_else(|| self.entity_id())
    }

    pub fn world(&self) -> Arc<World> {
        self.living_entity.entity.world.load_full()
    }

    pub fn position(&self) -> Vector3<f64> {
        self.living_entity.entity.pos.load()
    }

    pub fn eye_position(&self) -> Vector3<f64> {
        self.living_entity.entity.get_eye_pos()
    }

    /// Returns the player's rotation.
    /// Yaw then Pitch
    pub fn rotation(&self) -> (f32, f32) {
        (
            self.living_entity.entity.yaw.load(),
            self.living_entity.entity.pitch.load(),
        )
    }

    /// Keep the local player's `StartGame` role consistent with later `UpdateAbilities` packets.
    pub(crate) fn bedrock_permission_level(&self) -> PlayerPermissionLevel {
        if self.permission_lvl.load() == PermissionLvl::Four {
            PlayerPermissionLevel::Operator
        } else {
            PlayerPermissionLevel::Member
        }
    }

    /// Updates the current abilities the player has.
    pub fn send_abilities_update(&self) {
        let abilities = *self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                let mut b = 0;

                if abilities.invulnerable {
                    b |= 1;
                }
                if abilities.flying {
                    b |= 2;
                }
                if abilities.allow_flying {
                    b |= 4;
                }
                if abilities.creative {
                    b |= 8;
                }
                let packet = CPlayerAbilities::new(b, abilities.fly_speed, abilities.walk_speed);
                if let Ok(data) = java.serialize_packet(&packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                let player_perm = self.bedrock_permission_level();
                let is_op = player_perm == PlayerPermissionLevel::Operator;
                let is_spectator = self.gamemode.load() == GameMode::Spectator;
                let command_perm = if is_op {
                    CommandPermissionLevel::GameDirectors
                } else {
                    CommandPermissionLevel::Any
                };

                // 2. Build the Ability Bitmask
                let mut ability_value: u32 = 0;

                // Helper closure to set bits using your enum
                let mut set_ability = |ability: Ability, enabled: bool| {
                    if enabled {
                        ability_value |= 1 << (ability as u32);
                    }
                };

                // Base Permissions
                set_ability(Ability::MayFly, abilities.allow_flying);
                set_ability(Ability::Flying, abilities.flying);
                set_ability(
                    Ability::Invulnerable,
                    abilities.invulnerable || abilities.creative,
                );

                // Operator Specifics
                set_ability(Ability::OperatorCommands, is_op);
                set_ability(Ability::Teleport, is_op);

                // Interaction Permissions (Disabled for Spectators)
                let can_interact = !is_spectator;
                set_ability(Ability::Build, can_interact);
                set_ability(Ability::Mine, can_interact);
                set_ability(Ability::DoorsAndSwitches, can_interact);
                set_ability(Ability::OpenContainers, can_interact);
                set_ability(Ability::AttackPlayers, can_interact);
                set_ability(Ability::AttackMobs, can_interact);

                // Creative/Spectator Extras
                set_ability(Ability::Instabuild, abilities.creative);
                set_ability(Ability::NoClip, is_spectator);

                // 3. Construct the Layers
                let mut layers = vec![SerializedAbilitiesDataSerializedLayer {
                    serialized_layer: SerializedAbilitiesDataSerializedLayer::BASE,
                    abilities_set: (1 << Ability::AbilityCount as u32) - 1,
                    ability_value,
                    fly_speed: 0.05,
                    vertical_fly_speed: 1.0,
                    walk_speed: 0.1,
                }];

                if is_spectator {
                    layers.push(SerializedAbilitiesDataSerializedLayer {
                        serialized_layer: SerializedAbilitiesDataSerializedLayer::SPECTATOR,
                        abilities_set: 1 << (Ability::Flying as u32),
                        ability_value: 1 << (Ability::Flying as u32),
                        fly_speed: 0.05,
                        vertical_fly_speed: 1.0,
                        walk_speed: 0.1,
                    });
                }

                let packet = CUpdateAbilities {
                    data: SerializedAbilitiesData {
                        target_player_raw_id: self.entity_id().into(),
                        player_permissions: player_perm,
                        command_permissions: command_perm,
                        layers,
                    },
                };

                if let Ok(data) = bedrock.serialize_packet(&packet) {
                    bedrock.try_enqueue_packet(data);
                }
            }
        }
    }

    pub fn send_stats(&self) {
        if let ClientPlatform::Java(java) = self.client.as_ref() {
            let packet_stats: Vec<Statistic> = {
                let stats_guard = self
                    .stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                stats_guard
                    .stats
                    .iter()
                    .map(|((category, stat), value)| Statistic {
                        category_id: VarInt(*category),
                        statistic_id: VarInt(*stat),
                        value: VarInt(*value),
                    })
                    .collect()
            };

            let packet = CAwardStats {
                stats: &packet_stats,
            };
            if let Ok(data) = java.serialize_packet(&packet) {
                java.try_enqueue_packet(data);
            }
        }
    }

    pub fn increment_stat(&self, category: statistics::StatisticCategory, stat: i32, amount: i32) {
        let final_amount = if let Some(server) = self.world().server.upgrade()
            && server
                .plugin_manager
                .has_handlers::<crate::plugin::api::events::player::player_statistic_increment::PlayerStatisticIncrementEvent>()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_statistic_increment::PlayerStatisticIncrementEvent {
                player: player_arc,
                statistic_id: format!("{category:?}:{stat}"),
                amount,
                cancelled: false,
            };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
            event.amount
        } else {
            amount
        };
        if let Ok(mut stats) = self.stats.try_lock() {
            stats.increment(category, stat, final_amount);
        }
    }

    pub fn set_stat(&self, category: statistics::StatisticCategory, stat: i32, value: i32) {
        if let Ok(mut stats) = self.stats.try_lock() {
            stats.set(category, stat, value);
        }
    }

    pub fn get_stat(&self, category: statistics::StatisticCategory, stat: i32) -> i32 {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(category, stat)
    }

    pub fn get_custom_stat(&self, stat: statistics::CustomStatistic) -> i32 {
        self.get_stat(statistics::StatisticCategory::Custom, stat as i32)
    }

    pub fn set_custom_stat(&self, stat: statistics::CustomStatistic, value: i32) {
        self.set_stat(statistics::StatisticCategory::Custom, stat as i32, value);
    }

    pub fn increment_custom_stat(&self, stat: statistics::CustomStatistic, amount: i32) {
        self.increment_stat(statistics::StatisticCategory::Custom, stat as i32, amount);
    }

    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn get_movement_statistic(&self) -> statistics::CustomStatistic {
        let entity = self.get_entity();
        if let Some(vehicle) = entity.get_vehicle() {
            let entity_type = vehicle.get_entity().entity_type;
            if entity_type.has_tag(&sculith_data::tag::EntityType::MINECRAFT_BOAT)
                || entity_type.has_tag(&sculith_data::tag::EntityType::C_BOATS)
                || entity_type == &EntityType::OAK_BOAT
                || entity_type == &EntityType::SPRUCE_BOAT
                || entity_type == &EntityType::BIRCH_BOAT
                || entity_type == &EntityType::JUNGLE_BOAT
                || entity_type == &EntityType::ACACIA_BOAT
                || entity_type == &EntityType::DARK_OAK_BOAT
                || entity_type == &EntityType::MANGROVE_BOAT
                || entity_type == &EntityType::CHERRY_BOAT
                || entity_type == &EntityType::PALE_OAK_BOAT
                || entity_type == &EntityType::BAMBOO_RAFT
                || entity_type == &EntityType::OAK_CHEST_BOAT
                || entity_type == &EntityType::SPRUCE_CHEST_BOAT
                || entity_type == &EntityType::BIRCH_CHEST_BOAT
                || entity_type == &EntityType::JUNGLE_CHEST_BOAT
                || entity_type == &EntityType::ACACIA_CHEST_BOAT
                || entity_type == &EntityType::DARK_OAK_CHEST_BOAT
                || entity_type == &EntityType::MANGROVE_CHEST_BOAT
                || entity_type == &EntityType::CHERRY_CHEST_BOAT
                || entity_type == &EntityType::PALE_OAK_CHEST_BOAT
                || entity_type == &EntityType::BAMBOO_CHEST_RAFT
            {
                return statistics::CustomStatistic::BoatOneCm;
            }
            if entity_type.has_tag(&sculith_data::tag::EntityType::C_MINECARTS)
                || entity_type == &EntityType::MINECART
                || entity_type == &EntityType::CHEST_MINECART
                || entity_type == &EntityType::FURNACE_MINECART
                || entity_type == &EntityType::TNT_MINECART
                || entity_type == &EntityType::HOPPER_MINECART
                || entity_type == &EntityType::COMMAND_BLOCK_MINECART
                || entity_type == &EntityType::SPAWNER_MINECART
            {
                return statistics::CustomStatistic::MinecartOneCm;
            }
            if entity_type == &EntityType::HORSE
                || entity_type == &EntityType::DONKEY
                || entity_type == &EntityType::MULE
                || entity_type == &EntityType::SKELETON_HORSE
                || entity_type == &EntityType::ZOMBIE_HORSE
                || entity_type == &EntityType::CAMEL
                || entity_type == &EntityType::LLAMA
                || entity_type == &EntityType::TRADER_LLAMA
            {
                return statistics::CustomStatistic::HorseOneCm;
            }
            if entity_type == &EntityType::PIG {
                return statistics::CustomStatistic::PigOneCm;
            }
            if entity_type == &EntityType::STRIDER {
                return statistics::CustomStatistic::StriderOneCm;
            }
            if entity_type == &EntityType::HAPPY_GHAST {
                return statistics::CustomStatistic::HappyGhastOneCm;
            }
            if entity_type == &EntityType::NAUTILUS || entity_type == &EntityType::ZOMBIE_NAUTILUS {
                return statistics::CustomStatistic::NautilusOneCm;
            }
        }

        if self.is_flying() {
            return statistics::CustomStatistic::FlyOneCm;
        }

        if entity.fall_flying.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::AviateOneCm;
        }

        if entity.swimming.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::SwimOneCm;
        }

        let pos = entity.block_pos.load();
        let world = entity.world.load_full();
        let block = world.get_block(&pos);
        if block.has_tag(&sculith_data::tag::Block::MINECRAFT_CLIMBABLE) {
            return statistics::CustomStatistic::ClimbOneCm;
        }

        if entity.touching_water.load(Ordering::Relaxed) {
            if entity.is_submerged_in_water() {
                return statistics::CustomStatistic::WalkUnderWaterOneCm;
            }
            return statistics::CustomStatistic::WalkOnWaterOneCm;
        }

        if entity.sneaking.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::CrouchOneCm;
        }

        if entity.sprinting.load(Ordering::Relaxed) {
            return statistics::CustomStatistic::SprintOneCm;
        }

        if !entity.on_ground.load(Ordering::Relaxed) && entity.velocity.load().y < -0.005 {
            return statistics::CustomStatistic::FallOneCm;
        }

        statistics::CustomStatistic::WalkOneCm
    }

    /// Updates the client of the player's current permission level.
    pub fn send_permission_lvl_update(&self) {
        let status = match self.permission_lvl.load() {
            PermissionLvl::Zero => EntityStatus::PermissionLevelAll,
            PermissionLvl::One => EntityStatus::PermissionLevelModerators,
            PermissionLvl::Two => EntityStatus::PermissionLevelGamemasters,
            PermissionLvl::Three => EntityStatus::PermissionLevelAdmins,
            PermissionLvl::Four => EntityStatus::PermissionLevelOwners,
        };
        // The player may not have a tracking entry yet after changing dimensions.
        // Permission levels belong to this connection, not to tracking clients.
        if let ClientPlatform::Java(java) = self.client.as_ref() {
            let packet = sculith_protocol::java::client::play::CEntityStatus::new(
                self.living_entity.entity.entity_id,
                status as i8,
            );
            if let Ok(data) = java.serialize_packet(&packet) {
                java.try_enqueue_packet(data);
            }
        }
    }

    /// Sets the player's difficulty level.
    pub fn send_difficulty_update(&self) {
        let world = self.world();
        let level_info = world.level_info.load();
        self.client.try_enqueue_packet_editioned(
            &CChangeDifficulty::new(level_info.difficulty as u8, level_info.difficulty_locked),
            &sculith_protocol::bedrock::client::CSetDifficulty {
                difficulty: (level_info.difficulty as u32).into(),
            },
        );
    }

    /// Sets the player's permission level and notifies the client.
    pub fn set_permission_lvl(
        self: &Arc<Self>,
        server: &Arc<Server>,
        lvl: PermissionLvl,
        command_dispatcher: &CommandDispatcher,
    ) {
        self.permission_lvl.store(lvl);
        self.publish_permission_lvl(server, command_dispatcher);
    }

    pub(crate) fn publish_permission_lvl(
        self: &Arc<Self>,
        server: &Arc<Server>,
        command_dispatcher: &CommandDispatcher,
    ) {
        // If an attachment refresh already captured the old permission level,
        // make its worker send the updated catalog again after that pass.
        let _ = self.command_catalog_refresh.compare_exchange(
            CommandCatalogRefresh::Sending,
            CommandCatalogRefresh::Requested,
        );
        if let ClientPlatform::Bedrock(_) = self.client.as_ref() {
            client_suggestions::send_bedrock_commands_packet(self, server, command_dispatcher);
            // Bedrock refreshes the command catalog before the ability update
            // that exposes newly unlocked commands to the client.
            self.send_abilities_update();
        } else {
            self.send_permission_lvl_update();
            client_suggestions::send_c_commands_packet(self, server, command_dispatcher);
        }
    }

    pub fn can_use_game_master_blocks(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
            && self.permission_lvl.load() >= PermissionLvl::Two
    }

    /// Sends the world time to only this player.
    pub fn send_time(&self, world: &World) {
        let advance_time = {
            let lock = world.level_info.load();
            lock.game_rules.advance_time
        };

        let (clock_packet, time_packet) = {
            let l_world = world
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((custom_time, relative)) = self.per_player_time.load() {
                let time_of_day = if relative {
                    (l_world.time_of_day as u64 + custom_time) as i64
                } else {
                    custom_time as i64
                };
                let paused = l_world.paused || !advance_time;
                let rate = if paused { 0.0 } else { l_world.rate };
                (
                    CUpdateTime::new_clock(
                        l_world.world_age,
                        0,
                        time_of_day,
                        l_world.partial_tick,
                        rate,
                    ),
                    CSetTime::new(time_of_day as _),
                )
            } else {
                let (total_ticks, partial_tick, rate) = l_world.pack_network_state(advance_time);
                (
                    CUpdateTime::new_clock(l_world.world_age, 0, total_ticks, partial_tick, rate),
                    CSetTime::new(l_world.query_daytime() as _),
                )
            }
        };

        self.client
            .try_enqueue_packet_editioned(&clock_packet, &time_packet);
    }

    /// Day time for this client, from its own world's `time_of_day`. Bedrock has
    /// no game-time clock packet, so `CSetTime` carries this instead.
    #[must_use]
    pub fn client_time_of_day(&self, world_time_of_day: i64) -> i64 {
        match self.per_player_time.load() {
            Some((custom_time, true)) => (world_time_of_day as u64 + custom_time) as i64,
            Some((custom_time, false)) => custom_time as i64,
            None => world_time_of_day % 24000,
        }
    }

    pub fn set_player_time(&self, time: u64, relative: bool) {
        let world = self.world();
        self.per_player_time.store(Some((time, relative)));
        self.send_time(&world);
    }

    pub fn reset_player_time(&self) {
        let world = self.world();
        self.per_player_time.store(None);
        self.send_time(&world);
    }

    pub fn get_player_time(&self) -> Option<u64> {
        self.per_player_time.load().map(|(t, _)| t)
    }

    pub fn is_player_time_relative(&self) -> bool {
        self.per_player_time.load().is_none_or(|(_, r)| r)
    }

    pub fn set_player_weather(&self, weather: PlayerWeather) {
        self.per_player_weather.store(Some(weather));
    }

    pub fn reset_player_weather(&self) {
        self.per_player_weather.store(None);
    }

    pub fn get_player_weather(&self) -> Option<PlayerWeather> {
        self.per_player_weather.load()
    }

    pub async fn send_editioned<
        J: sculith_protocol::ClientPacket + Sync,
        B: sculith_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .enqueue_packet_editioned(je_packet, be_packet)
            .await;
    }

    pub async fn enqueue_packet_editioned<
        J: sculith_protocol::ClientPacket + Sync,
        B: sculith_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .enqueue_packet_editioned(je_packet, be_packet)
            .await;
    }

    pub fn try_enqueue_packet_editioned<
        J: sculith_protocol::ClientPacket + Sync,
        B: sculith_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .try_enqueue_packet_editioned(je_packet, be_packet);
    }

    pub async fn send_packet_now_editioned<
        J: sculith_protocol::ClientPacket + Sync,
        B: sculith_protocol::BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.client
            .send_packet_now_editioned(je_packet, be_packet)
            .await;
    }

    pub fn try_send_client_packet<C: sculith_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.try_enqueue_packet(data);
        }
    }

    pub async fn send_client_packet<C: sculith_protocol::ClientPacket + Sync>(&self, packet: &C) {
        if let ClientPlatform::Java(client) = self.client.as_ref()
            && let Ok(data) = client.serialize_packet(packet)
        {
            client.enqueue_packet(data).await;
        }
    }

    #[must_use]
    pub fn as_java(&self) -> Option<JavaPlayer<'_>> {
        matches!(self.client.as_ref(), ClientPlatform::Java(_)).then(|| JavaPlayer(self))
    }

    #[must_use]
    pub fn as_bedrock(&self) -> Option<BedrockPlayer<'_>> {
        matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)).then(|| BedrockPlayer(self))
    }

    pub fn reset_scoreboard(&self) {
        *self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.send_scoreboard();
    }

    pub fn send_scoreboard(&self) {
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (self.client.as_ref(), guard.as_ref()) {
            (ClientPlatform::Java(_), Some(CustomScoreboard::Java(custom))) => {
                custom.send_to_player(self);
            }
            (ClientPlatform::Bedrock(_), Some(CustomScoreboard::Bedrock(custom))) => {
                custom.send_to_player(self);
            }
            (ClientPlatform::Bedrock(_), _) => {
                drop(guard);
                let world = self.world();
                let board = world
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // The overlay can change while waiting for the world scoreboard.
                let guard = self
                    .custom_scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(CustomScoreboard::Bedrock(custom)) = guard.as_ref() {
                    custom.send_to_player(self);
                } else {
                    bedrock_hud::mount_shared(self, &world, &board);
                }
            }
            (ClientPlatform::Java(_), _) => {
                drop(guard);
                self.world()
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_to_player(self);
            }
        }
    }

    pub fn get_team(&self) -> Option<crate::world::scoreboard::Team> {
        if !crate::world::scoreboard::Scoreboard::any_teams_exist() {
            return None;
        }
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref()
            && !sb.get_teams().is_empty()
            && let Some(team) = sb.get_entity_team(&self.gameprofile.name)
        {
            return Some(team.clone());
        }
        drop(guard);
        let world = self.world();
        let sb = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sb.get_teams().is_empty() {
            return None;
        }
        sb.get_entity_team(&self.gameprofile.name).cloned()
    }

    pub fn get_team_name(&self) -> Option<String> {
        if !crate::world::scoreboard::Scoreboard::any_teams_exist() {
            return None;
        }
        let guard = self
            .custom_scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(CustomScoreboard::Java(sb)) = guard.as_ref()
            && !sb.get_teams().is_empty()
            && let Some(team) = sb.get_entity_team(&self.gameprofile.name)
        {
            return Some(team.name.clone());
        }
        drop(guard);
        let world = self.world();
        let sb = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sb.get_teams().is_empty() {
            return None;
        }
        sb.get_entity_team(&self.gameprofile.name)
            .map(|team| team.name.clone())
    }

    pub fn set_compass_target(&self, pos: sculith_util::math::position::BlockPos) {
        use sculith_protocol::java::client::play::CPlayerSpawnPosition;
        self.compass_target.store(Some(pos));
        self.try_send_client_packet(&CPlayerSpawnPosition::new(pos, 0.0, 0.0, String::new()));
    }

    pub fn get_compass_target(&self) -> Option<sculith_util::math::position::BlockPos> {
        self.compass_target.load()
    }

    /// Sets a forced personal spawn in the player's current world.
    pub fn set_respawn_location(&self, pos: BlockPos) {
        let world = self.world();
        if !world.is_in_build_limit(pos) || pos.0.y >= world.get_top_y() {
            return;
        }

        let point = RespawnPoint::new(&world, world.dimension.clone(), pos, 0.0, true);
        // A Wasm guest can call this while it owns the plugin store. Spawn and packet
        // hooks could synchronously call back into that same store.
        let mut saved = self
            .respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.forget_respawn_pitch();
        *saved = Some(point);
        self.respawn_location.store(Some(pos));
    }

    /// Returns the block of the saved personal spawn.
    pub fn get_respawn_location(&self) -> Option<BlockPos> {
        self.respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|point| point.position)
    }

    pub fn hide_player(&self, other_id: uuid::Uuid) {
        self.hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(other_id);
    }

    pub fn show_player(&self, other_id: uuid::Uuid) {
        self.hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&other_id);
    }

    pub fn can_see(&self, other_id: &uuid::Uuid) -> bool {
        !self
            .hidden_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(other_id)
    }

    pub fn can_see_player(&self, other_id: &uuid::Uuid) -> bool {
        self.can_see(other_id)
    }

    // --- Item Cooldown System ---
    pub fn set_item_cooldown(&self, item_id: &str, ticks: i32) {
        self.start_cooldown(item_id.to_string(), ticks);
    }

    pub fn get_item_cooldown(&self, item_id: &str) -> Option<i32> {
        let cooldowns = self
            .item_cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cooldowns
            .get(item_id)?
            .remaining_at(self.item_cooldown_tick())
    }

    pub fn has_item_cooldown(&self, item_id: &str) -> bool {
        self.is_on_cooldown(item_id)
    }

    // --- Tab List & Display Names ---
    pub fn set_tab_list_ping(&self, latency_ms: i32) {
        self.set_tab_list_latency(latency_ms);
    }

    // --- Hunger & Saturation Aliases ---
    pub fn get_food_saturation(&self) -> f32 {
        self.get_saturation()
    }

    pub fn set_food_saturation(&self, saturation: f32) {
        self.set_saturation(saturation);
    }

    pub fn get_food_exhaustion(&self) -> f32 {
        self.get_exhaustion()
    }

    pub fn set_food_exhaustion(&self, exhaustion: f32) {
        self.set_exhaustion(exhaustion);
    }

    pub fn get_target_block(
        &self,
        world: &Arc<World>,
        max_distance: f64,
    ) -> Option<sculith_util::math::position::BlockPos> {
        let (yaw, pitch) = (
            self.living_entity.entity.yaw.load(),
            self.living_entity.entity.pitch.load(),
        );
        let eye_pos = self.living_entity.entity.get_eye_pos();
        let yaw_rad = f64::from(yaw + 90.0).to_radians();
        let pitch_rad = f64::from(-pitch).to_radians();
        let dir = sculith_util::math::vector3::Vector3::new(
            pitch_rad.cos() * yaw_rad.cos(),
            pitch_rad.sin(),
            pitch_rad.cos() * yaw_rad.sin(),
        );
        let end_pos = eye_pos + dir * max_distance;
        let hit = world.clip(&sculith_world::clip::ClipContext::new(
            eye_pos,
            end_pos,
            sculith_world::clip::ClipBlock::Outline,
            sculith_world::clip::ClipFluid::None,
        ));
        if hit.is_miss {
            None
        } else {
            Some(hit.block_pos)
        }
    }

    pub fn get_target_entity(
        &self,
        world: &Arc<World>,
        max_distance: f64,
    ) -> Option<Arc<dyn EntityBase>> {
        let (yaw, pitch) = (
            self.living_entity.entity.yaw.load(),
            self.living_entity.entity.pitch.load(),
        );
        let eye_pos = self.living_entity.entity.get_eye_pos();
        let yaw_rad = f64::from(yaw + 90.0).to_radians();
        let pitch_rad = f64::from(-pitch).to_radians();
        let dir = sculith_util::math::vector3::Vector3::new(
            pitch_rad.cos() * yaw_rad.cos(),
            pitch_rad.sin(),
            pitch_rad.cos() * yaw_rad.sin(),
        );
        let ray = dir * max_distance;
        let end_pos = eye_pos + ray;
        let search_box = sculith_util::math::boundingbox::BoundingBox::new(
            sculith_util::math::vector3::Vector3::new(
                eye_pos.x.min(end_pos.x),
                eye_pos.y.min(end_pos.y),
                eye_pos.z.min(end_pos.z),
            ),
            sculith_util::math::vector3::Vector3::new(
                eye_pos.x.max(end_pos.x),
                eye_pos.y.max(end_pos.y),
                eye_pos.z.max(end_pos.z),
            ),
        )
        .expand(1.0, 1.0, 1.0);

        let entities = world.get_entities_at_box(&search_box);
        let mut closest_t = 1.0f64;
        let mut closest_entity = None;

        for entity in entities {
            if entity.get_entity().entity_id == self.entity_id() {
                continue;
            }
            let ebb = entity.get_entity().bounding_box.load();
            if let Some(t) = ebb.ray_intersection(eye_pos, ray)
                && t < closest_t
            {
                closest_t = t;
                closest_entity = Some(entity);
            }
        }
        closest_entity
    }

    pub async fn unload_watched_chunks(&self, world: &World) {
        let chunks = self.release_world_watchers(world);
        self.finish_world_departure(world, chunks).await;
    }

    fn release_world_watchers(&self, world: &World) -> Vec<Vector2<i32>> {
        let mut registered = self
            .registered_chunk_view
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.chunk_view_publication.store(ViewPublication::Ready);
        let Some(watched) = registered.take() else {
            return Vec::new();
        };
        self.watched_section
            .store(Cylindrical::new(Vector2::new(0, 0), NonZero::<u8>::MIN));
        world
            .level
            .mark_chunks_as_not_watched(watched.all_chunks_within())
    }

    async fn finish_world_departure(&self, world: &World, chunks_to_clean: Vec<Vector2<i32>>) {
        world.queue_entity_chunk_changes(chunks_to_clean.iter().copied());
        for chunk in &chunks_to_clean {
            self.send_client_packet(&CUnloadChunk::new(chunk.x, chunk.y))
                .await;
        }
    }

    async fn finish_world_teleport(
        self: &Arc<Self>,
        server: Arc<Server>,
        change: world_transfer::PendingWorldChange,
        new_world: Arc<World>,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) {
        let current_world = change.source.clone();
        let yaw = yaw.unwrap_or(new_world.level_info.load().spawn_yaw);
        let pitch = pitch.unwrap_or(new_world.level_info.load().spawn_pitch);

        send_cancellable! {{
            server;
            PlayerChangeWorldEvent {
                player: self.clone(),
                previous_world: current_world.clone(),
                new_world: new_world.clone(),
                position,
                yaw,
                pitch,
                cancelled: false,
            };

            'after: {
                let position = event.position;
                let yaw = event.yaw;
                let pitch = event.pitch;
                let new_world = event.new_world;

                if !self.teleport_destination_allowed(&server, position).await {
                    return;
                }
                let destination = world_transfer::WorldPosition {
                    world: new_world.clone(),
                    position,
                    yaw,
                    pitch,
                };
                if !self.apply_world_change(&server, &change, &destination, None).await {
                    return;
                }

                if new_world.dimension == sculith_data::dimension::Dimension::THE_NETHER {
                    self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::EnterDimension {
                        dimension: "the_nether".to_string(),
                    });
                } else if new_world.dimension == sculith_data::dimension::Dimension::THE_END {
                    self.trigger_advancement(crate::entity::player::advancement::trigger::AdvancementTrigger::EnterDimension {
                        dimension: "the_end".to_string(),
                    });
                }

                let last_death_location = self
                    .last_death_location
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                match self.client.as_ref() {
                    ClientPlatform::Java(java) => {
                        let packet = CRespawn::new(
                            PlayerSpawnData::new(
                                new_world.dimension.clone(),
                                biome::hash_seed(new_world.level.seed.0), // seed
                                self.gamemode.load() as u8,
                                self.previous_gamemode.load().unwrap_or(self.gamemode.load()) as i8,
                                false,
                                new_world.is_flat(),
                                last_death_location,
                                VarInt(self.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                                new_world.sea_level.into(),
                            ),
                            CRespawn::KEEP_ALL_DATA,
                        );
                        if let Ok(data) = java.serialize_packet(&packet) {
                            java.send_packet_now(data).await;
                        }
                    }
                    ClientPlatform::Bedrock(_) => {
                        self.send_bedrock_dimension_change(&current_world, &new_world, position, false).await;
                    }
                }

                if !server.run_player_arrival(&new_world, self, world_transfer::ArrivalPhase::PrepareTeleport).await {
                    return;
                }
                new_world.send_center_chunk(self).await;
                if !server.run_player_arrival(&new_world, self, world_transfer::ArrivalPhase::FinishTeleport).await
                    || self.client.closed()
                {
                    return;
                }

                drop(change);
                let mut changed_world_event = crate::plugin::api::events::player::player_changed_world::PlayerChangedWorldEvent {
                    player: self.clone(),
                    from_world: current_world,
                    to_world: new_world,
                    cancelled: false,
                };
                server.plugin_manager.fire(&server, &mut changed_world_event).await;
            }
        }}
    }

    async fn send_bedrock_dimension_change(
        &self,
        source: &World,
        world: &World,
        position: Vector3<f64>,
        respawn: bool,
    ) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            let dimension_id = respawn::bedrock_dimension_id(&world.dimension);
            if respawn::bedrock_dimension_id(&source.dimension) == dimension_id {
                return;
            }
            let packet = sculith_protocol::bedrock::client::CChangeDimension {
                dimension_id: dimension_id.into(),
                position: position.to_f32_lossy(),
                respawn,
                loading_screen_id: None,
            };
            if let Ok(data) = client.serialize_packet(&packet) {
                client.expect_dimension_ack();
                client.send_game_packet(data).await;
            }
        }
    }

    async fn teleport_destination_allowed(
        self: &Arc<Self>,
        server: &Arc<Server>,
        position: Vector3<f64>,
    ) -> bool {
        let mut event =
            PlayerTeleportEvent::new(self.clone(), self.get_entity().pos.load(), position);
        server.plugin_manager.fire(server, &mut event).await;
        !event.cancelled
    }

    /// `yaw` and `pitch` are in degrees.
    /// Rarly used, for example when waking up the player from a bed or their first time spawn. Otherwise, the `teleport` method should be used.
    /// The player should respond with the `SConfirmTeleport` packet.
    pub fn request_teleport(&self, position: Vector3<f64>, yaw: f32, pitch: f32) {
        let Some(server) = self.world().server.upgrade() else {
            return;
        };
        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) {
            let mut event =
                PlayerTeleportEvent::new(player_arc, self.get_entity().pos.load(), position);
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }

        self.commit_teleport_position(position, yaw, pitch);
    }

    /// Applies a server-side displacement without re-entering a plugin
    /// teleport event after the supporting block has already changed.
    pub(crate) fn commit_teleport_position(&self, position: Vector3<f64>, yaw: f32, pitch: f32) {
        let teleport_id = self.begin_teleport(position);
        self.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        let entity = self.get_entity();
        let previous_chunk = entity.chunk_pos.load();
        entity.set_pos(position);
        entity.set_rotation(yaw, pitch);
        self.send_teleport_position(teleport_id, position, yaw, pitch);
        // An outbound packet hook may have committed a newer destination.
        if self.teleport_id_count.load(Ordering::Acquire) != teleport_id.0
            || entity.pos.load() != position
        {
            return;
        }
        // A pair that teleports together can stay visible without either
        // client having the destination chunks yet. Give all current viewers
        // the new origin before the next relative movement.
        self.publish_player_teleport(position);
        let world = entity.world.load();
        if previous_chunk != entity.chunk_pos.load()
            && let Some(player) = world.get_player_by_uuid(self.gameprofile.id)
            && std::ptr::eq(player.as_ref(), self)
        {
            crate::world::chunker::update_position(&player);
        }
    }

    /// Synchronizes a position already applied at the simulation boundary.
    fn send_committed_world_position(&self, position: Vector3<f64>, yaw: f32, pitch: f32) {
        let teleport_id = self.begin_teleport(position);
        self.chunk_send_epoch.fetch_add(1, Ordering::Relaxed);
        self.send_teleport_position(teleport_id, position, yaw, pitch);
    }

    pub(crate) async fn send_initial_java_position(self: &Arc<Self>, server: &Arc<Server>) {
        if self
            .teleport_destination_allowed(server, self.position())
            .await
            && !self.client.closed()
        {
            let entity = self.get_entity();
            self.send_committed_world_position(
                entity.pos.load(),
                entity.yaw.load(),
                entity.pitch.load(),
            );
        }
    }

    fn begin_teleport(&self, position: Vector3<f64>) -> VarInt {
        self.flight_time
            .reset(self.tick_counter.load(Ordering::Relaxed));
        let teleport_id = VarInt(
            self.teleport_id_count
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1),
        );
        // Reserve the teleport before changing position so a region cannot
        // replace the destination between the commit and its wire publication.
        if !matches!(
            self.client.as_ref(),
            ClientPlatform::Java(c) if c.version.load() < JavaMinecraftVersion::V_1_9
        ) {
            *self
                .awaiting_teleport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((teleport_id, position));
        }
        teleport_id
    }

    fn send_teleport_position(
        &self,
        teleport_id: VarInt,
        position: Vector3<f64>,
        yaw: f32,
        pitch: f32,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(client) => {
                let packet = CPlayerPosition::new(
                    teleport_id,
                    position,
                    Vector3::new(0.0, 0.0, 0.0),
                    yaw,
                    pitch,
                    // TODO
                    Vec::new(),
                );
                if let Ok(data) = client.serialize_packet(&packet) {
                    client.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(client) => {
                self.send_bedrock_teleport(client);
            }
        }
    }

    /// `MovePlayer` at the current position and rotation, for the own client and watchers
    pub fn bedrock_move_packet(&self, mode: u8, on_ground: bool, tick: u64) -> CBedrockMovePlayer {
        let entity = &self.living_entity.entity;
        CBedrockMovePlayer::new(
            VarULong(entity.entity_id as u64),
            self.bedrock_pos().to_f32_lossy(),
            entity.pitch.load(),
            entity.yaw.load(),
            entity.head_yaw.load(),
            mode,
            on_ground,
            VarULong(0),
            0,
            0,
            VarULong(tick),
        )
    }

    /// Teleports the Bedrock client to the current position. It has no teleport id and
    /// confirms by reaching the position.
    pub fn send_bedrock_teleport(&self, client: &crate::net::bedrock::BedrockClient) {
        client.send_teleport(self);
    }

    pub fn block_interaction_range(&self) -> f64 {
        if self.gamemode.load() == GameMode::Creative {
            5.0
        } else {
            self.living_entity
                .get_attribute_value(&Attributes::BLOCK_INTERACTION_RANGE)
        }
    }

    pub fn entity_interaction_range(&self) -> f64 {
        if self.gamemode.load() == GameMode::Creative {
            5.0
        } else {
            self.living_entity
                .get_attribute_value(&Attributes::ENTITY_INTERACTION_RANGE)
        }
    }

    pub fn can_interact_with_entity(&self, target: &dyn EntityBase, additional_range: f64) -> bool {
        let d = self.entity_interaction_range() + additional_range;
        if target.get_entity().entity_type == &EntityType::ENDER_DRAGON
            && let Some(dragon) = target.cast_any().downcast_ref::<EnderDragonEntity>()
        {
            return dragon.melee_part(self, d).is_some();
        }
        target
            .get_entity()
            .bounding_box
            .load()
            .squared_magnitude(self.eye_position())
            < d * d
    }

    pub(crate) fn can_pick_entity(&self, target: &dyn EntityBase) -> bool {
        self.can_interact_with_entity(target, 3.0)
    }

    pub fn update_bedrock_shield_sneaking(&self) {
        if !matches!(self.client.as_ref(), ClientPlatform::Bedrock(_)) {
            return;
        }
        let living = &self.living_entity;
        let may_block = living.entity.is_sneaking()
            && self.has_client_loaded()
            && !living.is_dead_or_dying()
            && !self.is_spectator();
        let shield = if may_block {
            [Hand::Left, Hand::Right].into_iter().find_map(|hand| {
                let stack = self.inventory.get_stack_in_hand(hand);
                (!stack.is_empty()
                    && stack.get_data_component::<BlocksAttacksImpl>().is_some()
                    && !self.is_on_cooldown(stack.item.registry_key))
                .then_some((hand, stack))
            })
        } else {
            None
        };

        let current_hand = shield.as_ref().and_then(|_| {
            *living
                .active_hand
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let active = living
            .item_in_use
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_blocking = active
            .as_ref()
            .and_then(|stack| stack.get_data_component::<BlocksAttacksImpl>());

        if let Some((hand, stack)) = shield {
            let active_id = active.as_ref().map(|item| item.uid);
            if current_hand == Some(hand)
                && active_id == Some(stack.uid)
                && active_blocking == stack.get_data_component::<BlocksAttacksImpl>()
                && living.item_use_time.load(Ordering::Relaxed) > 0
            {
                return;
            }
            let using_other_item = active_blocking.is_none() && active_id.is_some();
            drop(active);
            if using_other_item
                && current_hand
                    .zip(active_id)
                    .is_some_and(|(hand, uid)| self.inventory.get_stack_in_hand(hand).uid == uid)
            {
                return;
            }
            let duration = stack.get_max_use_time();
            living.set_active_hand(hand, stack, duration);
        } else if active_blocking.is_some() {
            drop(active);
            living.clear_active_hand();
        }
    }

    pub fn can_interact_with_block_at(&self, position: &BlockPos, additional_range: f64) -> bool {
        self.is_within_block_range(position, self.block_interaction_range() + additional_range)
    }

    pub(crate) fn try_bedrock_block_reach(
        &self,
        position: &BlockPos,
        mode: GameMode,
        additional_range: f64,
    ) -> Option<bool> {
        let reach = if mode == GameMode::Creative {
            5.0
        } else {
            let attributes = self.living_entity.attributes.try_read().ok()?;
            LivingEntity::attribute_value_from(&attributes, &Attributes::BLOCK_INTERACTION_RANGE)
        };
        Some(self.is_within_block_range(position, reach + additional_range))
    }

    fn is_within_block_range(&self, position: &BlockPos, distance: f64) -> bool {
        BoundingBox::from_block(position).squared_magnitude(self.eye_position())
            < distance * distance
    }

    #[must_use]
    pub fn may_build(&self) -> bool {
        self.abilities.lock().is_ok_and(|a| a.allow_modify_world)
    }

    pub fn kick(&self, reason: DisconnectReason, message: &TextComponent) {
        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_kick::PlayerKickEvent::new(
                player_arc,
                message.clone().to_pretty_console(),
            );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        self.client.try_kick(reason, message);
    }

    /// Updates the last action time to now. Call this on player actions like movement, chat, etc.
    pub fn update_last_action_time(&self) {
        self.last_action_time.store(std::time::Instant::now());
    }

    /// Checks whether sending a chat message or command constitutes spam.
    pub fn check_chat_spam(&self, server: &Server, spam_type: SpamType) -> bool {
        let anti_spam = &server.advanced_config.chat.anti_spam;
        if !anti_spam.enabled {
            return false;
        }

        if anti_spam.ops_bypass && self.permission_lvl.load() > PermissionLvl::Zero {
            return false;
        }

        let threshold = match spam_type {
            SpamType::Chat => anti_spam.chat_threshold_ticks(),
            SpamType::Command => anti_spam.command_threshold_ticks(),
        };

        let new_count = self
            .chat_spam_tick_count
            .fetch_add(anti_spam.message_cost, Ordering::SeqCst)
            + anti_spam.message_cost;

        if new_count > threshold {
            warn!(
                "Player {} kicked for spamming (spam score: {}/{})",
                self.gameprofile.name, new_count, threshold
            );
            self.kick(
                DisconnectReason::Kicked,
                &TextComponent::translate_cross(
                    translation::java::DISCONNECT_SPAM,
                    translation::bedrock::DISCONNECT_SPAM,
                    [],
                ),
            );
            return true;
        }

        false
    }

    #[must_use]
    pub fn can_eat(&self, can_always_eat: bool) -> bool {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            || can_always_eat
            || self.hunger_manager.level.load() < 20
    }

    pub fn can_food_heal(&self) -> bool {
        let health = self.living_entity.health.load();
        let max_health = self.living_entity.get_max_health();
        health > 0.0 && health < max_health
    }

    pub fn add_exhaustion(&self, exhaustion: f32) {
        if self.lock_abilities_and_hunger().invulnerable {
            return;
        }
        let mut exhaustion_event =
            crate::plugin::api::events::entity::entity_exhaustion::EntityExhaustionEvent::new(
                self.entity_id(),
                exhaustion,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut exhaustion_event);
        }
        if exhaustion_event.cancelled {
            return;
        }
        self.add_exhaustion_unobserved(exhaustion_event.exhaustion);
    }

    /// Serializes exhaustion accounting with movement, food ticks and respawn.
    /// Callers release the guard before sending packets or invoking plugins.
    pub(super) fn lock_abilities_and_hunger(&self) -> std::sync::MutexGuard<'_, Abilities> {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn add_exhaustion_unobserved(&self, exhaustion: f32) {
        let _abilities = self.lock_abilities_and_hunger();
        self.hunger_manager.add_exhaustion(exhaustion);
    }

    pub(super) fn restart_hunger(&self) {
        let _abilities = self.lock_abilities_and_hunger();
        self.hunger_manager.restart();
    }

    pub fn heal(&self, additional_health: f32) {
        self.living_entity.heal(additional_health);
        self.send_health();
    }

    pub fn damage(
        &self,
        caller: &dyn crate::entity::EntityBase,
        amount: f32,
        damage_type: sculith_data::damage::DamageType,
    ) -> bool {
        self.damage_with_context(caller, amount, damage_type, None, None, None)
    }

    pub fn damage_with_context(
        &self,
        caller: &dyn crate::entity::EntityBase,
        amount: f32,
        damage_type: sculith_data::damage::DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn crate::entity::EntityBase>,
        cause: Option<&dyn crate::entity::EntityBase>,
    ) -> bool {
        // Vanilla `ServerPlayer.isInvulnerableTo`: nothing hurts a player still loading in
        if !self.has_client_loaded() {
            return false;
        }
        if self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            && !damage_type
                .has_tag(&sculith_data::tag::DamageType::MINECRAFT_BYPASSES_INVULNERABILITY)
        {
            return false;
        }
        let attacking_player = cause.or(source).and_then(EntityBase::get_player);
        let projectile_owner = source.and_then(EntityBase::get_projectile_owner);
        if attacking_player.is_some() || projectile_owner.is_some() {
            let world = self.world();
            if let Some(server) = world.server.upgrade()
                && self
                    .pvp_restriction(&world, &server.advanced_config.pvp)
                    .is_some()
                && attacking_player.map_or_else(
                    || {
                        projectile_owner
                            .is_some_and(|owner| owner.has_other_player_profile(&server, self))
                    },
                    |player| player.gameprofile.id != self.gameprofile.id,
                )
            {
                return false;
            }
        }
        if !self.get_entity().is_invulnerable_to(&damage_type, cause)
            && !self.living_entity.is_dead_or_dying()
        {
            self.release_shoulders();
        }
        let scales_with_difficulty = match damage_type.scaling {
            DamageScaling::Never => false,
            DamageScaling::Always => true,
            DamageScaling::WhenCausedByLivingNonPlayer => cause.is_some_and(|cause| {
                cause.get_living_entity().is_some() && cause.get_player().is_none()
            }),
        };
        let mut amount = amount;
        if scales_with_difficulty {
            amount = match self.world().level_info.load().difficulty {
                Difficulty::Peaceful => 0.0,
                Difficulty::Easy => (amount / 2.0 + 1.0).min(amount),
                Difficulty::Normal => amount,
                Difficulty::Hard => amount * 3.0 / 2.0,
            };
        }
        if amount == 0.0 {
            // Java 26.4 consults the projectile's item tag. A snowball is the
            // only supported entry. Never infer the item from the shooter's hand.
            if damage_type != DamageType::THROWN
                || source.is_none_or(|hit| hit.get_entity().entity_type != &EntityType::SNOWBALL)
                || self
                    .world()
                    .server
                    .upgrade()
                    .is_none_or(|server| !server.content.snowball_knockback)
            {
                return false;
            }
        }
        self.living_entity
            .damage_with_context(caller, amount, damage_type, position, source, cause)
    }

    pub fn damage_generic(&self, amount: f32) -> bool {
        use sculith_data::damage::DamageType;
        self.living_entity.damage(self, amount, DamageType::GENERIC)
    }

    pub fn kill(&self) {
        use sculith_data::damage::DamageType;
        self.reset_mining();
        let health = self.living_entity.health.load();
        self.living_entity
            .damage(self, health + 10.0, DamageType::OUT_OF_WORLD);
    }

    pub fn send_health(&self) {
        let _effect_edit = self.living_entity.hold_effect_edit();
        self.send_health_inner();
    }

    fn send_health_inner(&self) {
        if self.has_client_loaded() {
            self.send_current_health();
        }
    }

    fn send_arrival_health(&self) {
        let _effect_edit = self.living_entity.hold_effect_edit();
        // The arrival owner has already sent the client's new world header.
        self.send_current_health();
    }

    fn send_current_health(&self) {
        let max_health = self.living_entity.get_max_health();
        let (food, saturation) = {
            let _abilities = self.lock_abilities_and_hunger();
            (
                self.hunger_manager.level.load(),
                self.hunger_manager.saturation.load(),
            )
        };
        let health = self.living_entity.health.load();
        self.try_enqueue_packet_editioned(
            &CSetHealth::new(health, food.into(), saturation),
            &self.bedrock_health_packet(health, food, saturation, max_health),
        );
    }

    pub(crate) fn bedrock_health_packet(
        &self,
        health: f32,
        food: u8,
        saturation: f32,
        max_health: f32,
    ) -> CBedrockAttributes {
        let attribute = |name: &str, current_value, max_value, default_value| BedrockAttribute {
            min_value: 0.0,
            max_value,
            current_value,
            default_min_value: 0.0,
            default_max_value: max_value,
            default_value,
            name: name.to_string(),
            modifiers: Vec::new(),
        };

        CBedrockAttributes {
            target_runtime_id: VarULong(self.entity_id() as u64),
            attribute_list: vec![
                attribute("minecraft:health", health, max_health, max_health),
                attribute("minecraft:player.hunger", food.into(), 20.0, 20.0),
                attribute("minecraft:player.saturation", saturation, 20.0, 5.0),
            ],
            // This is a client input tick, not our independent server tick counter.
            // Zero applies the authoritative values without prediction-history matching.
            tick: VarULong(0),
        }
    }

    pub(crate) fn bedrock_respawn_packet(&self, state: RespawnState) -> SBedrockRespawn {
        SBedrockRespawn {
            position: self.bedrock_pos().to_f32_lossy(),
            state,
            player_runtime_id: VarULong(self.entity_id() as u64),
        }
    }

    fn send_bedrock_respawn_state(&self, state: RespawnState) -> bool {
        let Some(client) = self.client.bedrock() else {
            return false;
        };
        match client.serialize_packet(&self.bedrock_respawn_packet(state)) {
            Ok(data) => client.try_enqueue_packet_data(data),
            Err(error) => {
                tracing::error!(%error, "Failed to serialize Bedrock respawn packet");
                false
            }
        }
    }

    pub fn tick_health(&self) {
        if !self.has_client_loaded() {
            return;
        }

        let _effect_edit = self.living_entity.hold_effect_edit();
        let regional = self
            .client
            .bedrock()
            .is_some_and(|client| client.take_regional_food_dirty());
        let health = self.living_entity.health.load() as i32;
        let food = self.hunger_manager.level.load();
        let saturation = self.hunger_manager.saturation.load();

        let last_health = self.last_sent_health.load(Ordering::Relaxed);
        let last_food = self.last_sent_food.load(Ordering::Relaxed);
        let last_saturation = self.last_food_saturation.load(Ordering::Relaxed);

        if regional
            || health != last_health
            || food != last_food
            || (saturation == 0.0) != last_saturation
        {
            self.last_sent_health.store(health, Ordering::Relaxed);
            self.last_sent_food.store(food, Ordering::Relaxed);
            self.last_food_saturation
                .store(saturation == 0.0, Ordering::Relaxed);
            self.send_health_inner();
        }
    }

    pub fn tick_raid_omen(&self) {
        if self.get_raid_omen_position().is_some() && !self.has_effect(&StatusEffect::RAID_OMEN) {
            // A bucket of milk or an effect command can cancel the countdown.
            self.clear_raid_omen_position();
        }
        if self.is_spectator() {
            return;
        }
        let Some(bad_omen) = self.get_effect(&StatusEffect::BAD_OMEN) else {
            return;
        };
        let world = self.world();
        let pos = self.get_entity().block_pos.load();
        if self.has_effect(&StatusEffect::RAID_OMEN)
            || !crate::world::raid::Raids::enabled(&world)
            || !world.is_village(&pos)
            || !world
                .raids
                .try_lock()
                .is_ok_and(|raids| raids.accepts_omen(&pos))
        {
            return;
        }
        self.add_effect(Effect {
            effect_type: &StatusEffect::RAID_OMEN,
            duration: 600,
            amplifier: bad_omen.amplifier,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: true,
        });
        // A vetoed transition must leave Bad Omen available for a trial spawner.
        if !self.has_effect(&StatusEffect::RAID_OMEN) || !Arc::ptr_eq(&world, &self.world()) {
            return;
        }
        self.set_raid_omen_position(pos);
        self.living_entity.remove_effect(&StatusEffect::BAD_OMEN);
        world.play_sound(
            Sound::BlockBellResonate,
            SoundCategory::Neutral,
            &self.position(),
        );
    }

    pub fn set_health(&self, health: f32) {
        self.living_entity.set_health(health);
        self.send_health();
    }

    pub fn set_max_health(&self, max_health: f32) {
        self.living_entity.set_max_health(max_health);
        self.send_health();
    }

    pub fn get_food_level(&self) -> u8 {
        self.hunger_manager.level.load()
    }

    pub fn set_food_level(&self, food_level: u8) {
        let mut food_event =
            crate::plugin::api::events::entity::food_level_change::FoodLevelChangeEvent::new(
                self.living_entity.entity.entity_id,
                food_level,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut food_event);
        }
        if food_event.cancelled {
            return;
        }
        let abilities = self.lock_abilities_and_hunger();
        self.hunger_manager.set_level(food_event.food_level);
        drop(abilities);
        self.send_health();
    }

    pub fn get_saturation(&self) -> f32 {
        self.hunger_manager.saturation.load()
    }

    pub fn set_saturation(&self, saturation: f32) {
        self.record_saturation(saturation);
        self.send_health();
    }

    /// Records saturation before a synchronous Wasm import is ready to send packets.
    pub fn record_saturation(&self, saturation: f32) {
        let _abilities = self.lock_abilities_and_hunger();
        self.hunger_manager.set_saturation(saturation);
    }

    pub fn set_allow_flight(&self, allow: bool) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .allow_flying = allow;
        self.send_abilities_update();
    }

    pub fn set_flying(&self, flying: bool) {
        if flying {
            self.living_entity.fall_distance.store(0.0);
        }
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying = flying;
        self.send_abilities_update();
    }

    pub fn set_fly_speed(&self, speed: f32) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fly_speed = speed;
        self.send_abilities_update();
    }

    pub fn set_walk_speed(&self, speed: f32) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .walk_speed = speed;
        self.send_abilities_update();
    }

    pub fn set_invulnerable(&self, invulnerable: bool) {
        self.abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable = invulnerable;
        self.send_abilities_update();
    }

    pub fn get_exhaustion(&self) -> f32 {
        self.hunger_manager.get_exhaustion()
    }

    pub fn set_exhaustion(&self, exhaustion: f32) {
        self.record_exhaustion(exhaustion);
        self.send_health();
    }

    /// Records exhaustion and wakes its owner before a Wasm import publishes health.
    pub fn record_exhaustion(&self, exhaustion: f32) {
        let abilities = self.lock_abilities_and_hunger();
        self.hunger_manager.set_exhaustion(exhaustion);
        drop(abilities);
        self.hunger_manager.offer_regional_drain(self);
    }

    pub fn get_absorption(&self) -> f32 {
        self.living_entity.get_absorption()
    }

    pub fn set_absorption(&self, absorption: f32) {
        self.living_entity.set_absorption(absorption);
    }

    pub fn get_ip(&self) -> String {
        self.client.address().to_string()
    }

    pub fn ban(&self, server: &Server, reason: Option<TextComponent>) {
        self.ban_explicit(server, reason, None, None, true, true);
    }

    pub fn ban_explicit(
        &self,
        server: &Server,
        reason: Option<TextComponent>,
        source: Option<String>,
        expires: Option<time::OffsetDateTime>,
        kick_if_online: bool,
        log_to_console: bool,
    ) {
        let string_reason = reason.clone().map_or_else(
            || "Banned by an operator.".to_string(),
            sculith_util::text::TextComponent::get_text,
        );
        let source_str = source.unwrap_or_else(|| "Plugin".to_string());

        if log_to_console {
            tracing::info!(
                "Banning player {} ({}) by {}: {}",
                self.gameprofile.name,
                self.gameprofile.id,
                source_str,
                string_reason
            );
        }

        {
            let mut banned_players = server
                .data
                .banned_player_list
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            banned_players
                .banned_players
                .retain(|entry| entry.uuid != self.gameprofile.id);

            banned_players.banned_players.push(
                crate::data::banlist_serializer::BannedPlayerEntry::new(
                    &self.gameprofile,
                    source_str,
                    expires,
                    string_reason,
                ),
            );

            banned_players.save();
        };

        if kick_if_online {
            let kick_reason = reason.unwrap_or_else(|| {
                TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_DISCONNECT_BANNED,
                    translation::bedrock::DISCONNECTIONSCREEN_TITLE_BANNEDBYHOST,
                    [],
                )
            });

            self.kick(DisconnectReason::Kicked, &kick_reason);
        }
    }

    pub fn ban_ip(&self, server: &Server, reason: Option<TextComponent>) {
        self.ban_ip_explicit(server, reason, None, None, true, true);
    }

    pub fn ban_ip_explicit(
        &self,
        server: &Server,
        reason: Option<TextComponent>,
        source: Option<String>,
        expires: Option<time::OffsetDateTime>,
        kick_matching_players: bool,
        log_to_console: bool,
    ) {
        let string_reason = reason.clone().map_or_else(
            || "Banned by an operator.".to_string(),
            sculith_util::text::TextComponent::get_text,
        );
        let source_str = source.unwrap_or_else(|| "Plugin".to_string());
        let target_ip = self.client.address().ip();

        if log_to_console {
            tracing::info!(
                "Banning IP {} by {}: {}",
                target_ip,
                source_str,
                string_reason
            );
        }

        {
            let mut banned_ips = server
                .data
                .banned_ip_list
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            banned_ips.banned_ips.retain(|entry| entry.ip != target_ip);

            banned_ips
                .banned_ips
                .push(crate::data::banlist_serializer::BannedIpEntry::new(
                    target_ip,
                    source_str,
                    expires,
                    string_reason,
                ));

            banned_ips.save();
        };

        if kick_matching_players {
            let kick_reason = reason.unwrap_or_else(|| {
                TextComponent::translate_cross(
                    translation::java::MULTIPLAYER_DISCONNECT_IP_BANNED,
                    translation::java::MULTIPLAYER_DISCONNECT_IP_BANNED,
                    [],
                )
            });

            let affected = server.get_players_by_ip(target_ip);
            for target in affected {
                target.kick(DisconnectReason::Kicked, &kick_reason);
            }
        }
    }

    pub fn tick_client_load_timeout(&self) {
        if !self.supports_player_loaded() {
            return;
        }
        if !self.client_loaded.load(Ordering::Relaxed) {
            let _ = self.client_loaded_timeout.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |timeout| timeout.checked_sub(1),
            );
        }
    }

    pub fn send_combat_death(&self, death_msg: &TextComponent) {
        self.try_enqueue_packet_editioned(
            &CCombatDeath::new(self.entity_id().into(), death_msg),
            &SActorEvent {
                target_runtime_id: VarULong(self.entity_id() as u64),
                event_id: ActorEventID::Death,
                data: VarInt(0),
                fire_at_position: None,
            },
        );
    }

    pub fn handle_killed(&self, death_msg: &TextComponent) {
        let world = self.world();
        self.release_shoulders();
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::PlayerKilled,
        );
        crate::entity::mob::neutral::tell_neutral_mobs_player_died(self, &world);
        let position = self.position();
        // Vanilla `ServerPlayer` records the containing (floored) block
        // position on death for the recovery compass.
        *self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((
            ResourceLocation::from(world.dimension.minecraft_name),
            BlockPos::floored_v(position),
        ));

        let keep_inventory = world.level_info.load().game_rules.keep_inventory;

        if !keep_inventory {
            let stacks = self.inventory.take_death_stacks();
            let experience = self.get_experience_reward(None);
            self.set_experience(0, 0.0, 0);

            let block_pos = position.to_block_pos();
            for stack in stacks {
                if super::living::prevents_equipment_drop(&stack) {
                    continue;
                }
                self.increment_stat(
                    statistics::StatisticCategory::Dropped,
                    stack.item.id as i32,
                    stack.item_count as i32,
                );
                self.increment_custom_stat(
                    statistics::CustomStatistic::Drop,
                    stack.item_count as i32,
                );
                world.drop_stack(&block_pos, stack);
            }
            if experience > 0 {
                super::experience_orb::ExperienceOrbEntity::spawn(&world, position, experience);
            }
        }

        // Reset air supply & drowning ticks on death
        self.breath_manager.reset(self);

        if matches!(self.client.as_ref(), ClientPlatform::Java(_)) {
            self.set_client_loaded(false);
        }
        self.send_combat_death(death_msg);
        self.send_health();
        self.send_bedrock_respawn_state(RespawnState::SearchingForSpawn);
    }

    pub fn set_gamemode(self: &Arc<Self>, gamemode: GameMode) -> bool {
        // We could send the same gamemode without any problems. But why waste bandwidth?
        // assert_ne!(
        //    self.gamemode.load(),
        //    gamemode,
        //    "Attempt to set the gamemode to the already current gamemode"
        // );
        // Why are we panicking if the gamemodes are the same? Vanilla just exits early.
        if self.gamemode.load() == gamemode {
            return false;
        }
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };

        let mut event = PlayerGamemodeChangeEvent {
            player: self.clone(),
            new_gamemode: gamemode,
            previous_gamemode: self.gamemode.load(),
            cancelled: false,
        };
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return false;
        }

        let gamemode = event.new_gamemode;
        // TODO: Fix this when mojang fixes it
        // This is intentional to keep the pure vanilla mojang experience
        // self.previous_gamemode.store(self.previous_gamemode.load());
        {
            // Use another scope so that we instantly unlock `abilities`.
            let _food_edit = self
                .client
                .bedrock()
                .filter(|client| client.is_current_protocol())
                .map(|_| self.living_entity.hold_effect_edit());
            self.gamemode.store(gamemode);
            let mut abilities = self
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(gamemode);
        };
        self.send_abilities_update();

        if gamemode == GameMode::Creative {
            self.get_entity().extinguish();
            self.get_entity().set_on_fire(false);
            self.living_entity.reset_current_impulse_context();
        }

        // Stop elytra flight and reset sneaking when switching to spectator mode
        if gamemode == GameMode::Spectator {
            self.release_shoulders();
            let entity = self.get_entity();
            if entity.is_fall_flying() {
                entity.set_fall_flying(false);
            }
            if entity.is_sneaking() {
                entity.set_sneaking(false);
            }
            entity.on_ground.store(false, Ordering::Relaxed);
            self.living_entity.fall_distance.store(0.0);
        }

        if gamemode != GameMode::Spectator && self.camera_target_id.load().is_some() {
            self.camera_target_id.store(None);
            self.try_send_client_packet(&CSetCamera::new(self.entity_id().into()));
        }

        self.living_entity.entity.invulnerable.store(
            matches!(gamemode, GameMode::Creative | GameMode::Spectator),
            Ordering::Relaxed,
        );
        self.living_entity
            .entity
            .no_physics
            .store(gamemode == GameMode::Spectator, Ordering::Relaxed);
        self.living_entity
            .entity
            .world
            .load()
            .broadcast_packet_all(&CPlayerInfoUpdate::new(
                PlayerInfoFlags::UPDATE_GAME_MODE.bits(),
                &[sculith_protocol::java::client::play::Player {
                    uuid: self.gameprofile.id,
                    actions: &[PlayerAction::UpdateGameMode((gamemode as i32).into())],
                }],
            ));

        self.client.try_enqueue_packet_editioned(
            &CGameEvent::new(GameEvent::ChangeGameMode, gamemode as i32 as f32),
            &sculith_protocol::bedrock::client::set_player_gamemode::CSetPlayerGameType {
                player_game_type: gamemode.into(),
            },
        );

        true
    }

    /// Send the player's skin layers and used hand to all players.
    pub fn send_client_information(&self) {
        let config = self.config.load();
        self.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
            config.skin_parts,
        );
        self.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::player::PLAYER_MAIN_HAND,
            config.main_hand as u8,
        );
        self.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
            config.skin_parts,
        );
        self.living_entity.entity.set_synced_data(
            sculith_data::tracked_data::player::MAIN_ARM_ID,
            config.main_hand as u8,
        );
    }

    pub fn can_harvest(&self, state: &BlockState, block: &'static Block) -> bool {
        !state.tool_required() || self.inventory().held_item().is_correct_for_drops(block)
    }

    pub fn break_block(self: &Arc<Self>, position: &BlockPos) -> bool {
        let world = self.world();
        let (block, state) = world.get_block_and_state(position);
        let gamemode = self.gamemode.load();
        if state.is_air()
            || self.cannot_mine_block(world.server.upgrade().as_deref(), block, gamemode)
        {
            return false;
        }
        self.commit_block_break(&world, position, state, gamemode)
    }

    /// Commits a break after the caller checks the current player's mining permissions.
    pub(crate) fn commit_block_break(
        self: &Arc<Self>,
        world: &Arc<World>,
        position: &BlockPos,
        state: &BlockState,
        gamemode: GameMode,
    ) -> bool {
        if state.is_air() {
            return false;
        }

        let block = Block::from_state_id(state.id);
        let selected = self.inventory().get_selected_slot();
        let slot = usize::from(selected);
        let tool = (gamemode != GameMode::Creative).then(|| self.inventory().get_slot(slot));
        let harvest = tool
            .as_ref()
            .is_some_and(|tool| !state.tool_required() || tool.is_correct_for_drops(block));
        let mut flags = BlockFlags::NOTIFY_ALL;
        flags.set(BlockFlags::SKIP_DROPS, !harvest);
        let can_commit = |ran_hooks: bool| {
            if !ran_hooks {
                return true;
            }
            if self.gamemode.load() != gamemode
                || self.inventory().get_selected_slot() != selected
                || !self.can_tick_in(world)
                || !self.living_entity.is_alive()
                || !world
                    .get_player_by_uuid(self.gameprofile.id)
                    .is_some_and(|live| Arc::ptr_eq(&live, self))
            {
                return false;
            }
            let Some(expected) = &tool else {
                // Creative mining has no harvest tool, but a swapped sword can veto it.
                return !self.cannot_mine_block(world.server.upgrade().as_deref(), block, gamemode);
            };
            let current = self.inventory().get_slot(slot);
            current.uid == expected.uid && current.are_equal(expected)
        };
        if world
            .break_block_guarded(position, Some(self), flags, Some(state.id), can_commit)
            .is_none()
        {
            self.correct_pair_break(world, *position, state.id);
            return false;
        }

        if let Some(server) = world.server.upgrade() {
            server
                .block_registry
                .broken(world, block, self, position, &server, state);
        }
        if let Some(tool) = tool {
            // Drop publication and block callbacks can also change the held item.
            // Charge only the original stack, using the inventory's checked write.
            let damage = Self::mining_tool_damage(&tool, state);
            self.damage_inventory_slot(&EquipmentSlot::MAIN_HAND, slot, &tool, damage);
            if harvest {
                self.add_exhaustion(MINE_BLOCK_EXHAUSTION);
            }
            self.increment_stat(
                statistics::StatisticCategory::Used,
                i32::from(tool.item.id),
                1,
            );
            self.increment_stat(
                statistics::StatisticCategory::Mined,
                i32::from(block.id.as_u16()),
                1,
            );
        }
        true
    }

    /// Checks shared by both dig actions: the item behaviour hook and the vanilla
    /// spectator, creative tool and adventure `can_break` restrictions.
    pub(crate) fn cannot_mine_block(
        &self,
        server: Option<&Server>,
        block: &Block,
        gamemode: GameMode,
    ) -> bool {
        let held = self.inventory().held_item();
        let can_mine_item = server.is_none_or(|s| s.item_registry.can_mine(held.item, self));
        !can_mine_item
            || gamemode == GameMode::Spectator
            || (gamemode == GameMode::Creative
                && held
                    .get_data_component::<sculith_data::data_component_impl::ToolImpl>()
                    .is_some_and(|t| !t.can_destroy_blocks_in_creative))
            || (gamemode == GameMode::Adventure
                && !held
                    .get_data_component::<sculith_data::data_component_impl::CanBreakImpl>()
                    .is_some_and(|c| c.matches_block(block)))
    }

    /// Identifier for the `mining_efficiency` attribute modifier.
    const EFFICIENCY_ATTRIBUTE_MODIFIER_ID: &'static str = "minecraft:enchantment.efficiency";

    fn sync_mining_efficiency(&self) {
        let level = self
            .inventory()
            .held_item()
            .get_enchantment_level(&Enchantment::EFFICIENCY);
        if self
            .synced_mining_efficiency_level
            .swap(level, Ordering::Relaxed)
            == level
        {
            return;
        }
        self.living_entity
            .update_attribute(&Attributes::MINING_EFFICIENCY, |inst| {
                if level > 0 {
                    inst.add_or_replace_modifier(Modifier {
                        id: Self::EFFICIENCY_ATTRIBUTE_MODIFIER_ID.to_string(),
                        amount: f64::from(level * level + 1),
                        operation: ModifierOperation::Add,
                    });
                } else {
                    inst.remove_modifier(Self::EFFICIENCY_ATTRIBUTE_MODIFIER_ID);
                }
            });
        crate::entity::attributes::send_attribute_updates_for_living(
            &self.living_entity,
            vec![Attributes::MINING_EFFICIENCY],
        );
    }

    pub fn get_mining_speed(&self, block: &'static Block) -> f32 {
        self.sync_mining_efficiency();
        let held_item = self.inventory.held_item();
        let mut speed = held_item.get_speed(block);
        // Effi only gets applied if tool's break speed for block is alreadyabove 1 (meaning it's
        // the correct tool)
        if speed > 1.0 {
            speed += self
                .living_entity
                .get_attribute_value(&Attributes::MINING_EFFICIENCY) as f32;
        }
        // Haste
        if self.living_entity.has_effect(&StatusEffect::HASTE)
            || self.living_entity.has_effect(&StatusEffect::CONDUIT_POWER)
        {
            speed *= ((self.get_haste_amplifier() + 1) as f32).mul_add(0.2, 1.0);
        }
        // Fatigue
        if let Some(fatigue) = self.living_entity.get_effect(&StatusEffect::MINING_FATIGUE) {
            let fatigue_speed = match fatigue.amplifier {
                0 => 0.3,
                1 => 0.09,
                2 => 0.0027,
                _ => 8.1E-4,
            };
            speed *= fatigue_speed;
        }
        // TODO: Handle when in water
        if !self.living_entity.entity.on_ground.load(Ordering::Relaxed) {
            speed /= 5.0;
        }
        speed
    }

    /// Reads the speed of steady survival mining while the region holds the tool guard.
    pub(crate) fn try_bedrock_mining_progress(
        &self,
        server: &Server,
        position: &BlockPos,
        state: &BlockState,
        block: &'static Block,
    ) -> Option<(f32, BedrockMiningTool)> {
        let attributes = self.living_entity.attributes.try_read().ok()?;
        let reach =
            LivingEntity::attribute_value_from(&attributes, &Attributes::BLOCK_INTERACTION_RANGE);
        if !self.is_within_block_range(position, reach + 1.0) || state.hardness <= 0.0 {
            return None;
        }
        let effects = self.living_entity.active_effects.try_lock().ok()?;
        if [
            &StatusEffect::HASTE,
            &StatusEffect::CONDUIT_POWER,
            &StatusEffect::MINING_FATIGUE,
        ]
        .into_iter()
        .any(|effect| effects.contains_key(effect))
        {
            return None;
        }
        let inventory = self.inventory.main_inventory.try_read().ok()?;
        let slot = usize::from(self.inventory.get_selected_slot());
        let held = inventory.get(slot)?;
        let efficiency = held.get_enchantment_level(&Enchantment::EFFICIENCY);
        let synced_efficiency = self.synced_mining_efficiency_level.load(Ordering::Relaxed);
        // On a player's first dig the sync marker is -1. A plain tool already
        // has the right speed if there is no Efficiency modifier to remove.
        let initial_plain_tool = synced_efficiency == -1
            && efficiency == 0
            && attributes
                .get(&Attributes::MINING_EFFICIENCY.id)
                .is_none_or(|attribute| {
                    attribute
                        .modifiers
                        .iter()
                        .all(|modifier| modifier.id != Self::EFFICIENCY_ATTRIBUTE_MODIFIER_ID)
                });
        if server.item_registry.item_behaviour(held.item.id).is_some()
            || (synced_efficiency != efficiency && !initial_plain_tool)
        {
            return None;
        }
        let mut speed = held.get_speed(block);
        if speed > 1.0 {
            speed += LivingEntity::attribute_value_from(&attributes, &Attributes::MINING_EFFICIENCY)
                as f32;
        }
        if !self.get_entity().on_ground.load(Ordering::Relaxed) {
            speed /= 5.0;
        }
        let harvest = !state.tool_required() || held.is_correct_for_drops(block);
        let progress = block::block_breaking_progress(speed, state.hardness, harvest);
        (progress > 0.0 && progress < 1.0).then_some((
            progress,
            BedrockMiningTool {
                slot,
                stack_uid: held.uid,
            },
        ))
    }

    fn get_haste_amplifier(&self) -> u32 {
        let mut i = 0;
        let mut j = 0;
        if let Some(effect) = self.living_entity.get_effect(&StatusEffect::HASTE) {
            i = effect.amplifier;
        }
        if let Some(effect) = self.living_entity.get_effect(&StatusEffect::CONDUIT_POWER) {
            j = effect.amplifier;
        }
        u32::from(i.max(j))
    }

    pub fn send_message(
        &self,
        message: &TextComponent,
        chat_type: u8,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            let packet = match chat_type {
                sculith_data::world::MSG_COMMAND_INCOMING => SText {
                    r#type: TextPacketType::Whisper,
                    ..SText::new(
                        message.0.to_bedrock_string(),
                        sender_name.0.to_bedrock_string(),
                    )
                },
                sculith_data::world::MSG_COMMAND_OUTGOING => {
                    let Some(target) = target_name else { return };
                    SText::translation(
                        translation::bedrock::COMMANDS_MESSAGE_DISPLAY_OUTGOING.to_owned(),
                        vec![target.0.to_bedrock_string(), message.0.to_bedrock_string()],
                    )
                }
                _ => return,
            };
            client.try_enqueue_client_packet(&packet);
            return;
        }
        self.try_send_client_packet(&CDisguisedChatMessage::new(
            message,
            (chat_type + 1).into(),
            sender_name,
            target_name,
        ));
    }

    pub fn drop_item(&self, item_stack: ItemStack) {
        self.record_drop(&item_stack);
        let entity = self.prepare_drop(item_stack);
        self.world().spawn_entity(entity);
    }

    /// Publish a generated reward only after spawn approval and before its
    /// item entity becomes visible. No inventory lock crosses the spawn hook.
    pub(crate) fn try_drop_item(
        &self,
        item_stack: ItemStack,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let id = item_stack.item.id;
        let count = item_stack.item_count;
        let entity = self.prepare_drop(item_stack);
        let world = entity.get_entity().world.load_full();
        if !world.spawn_entity_with_init(entity, commit, EntityBase::init_data_tracker) {
            return false;
        }
        self.record_drop_stats(id, count);
        true
    }

    fn record_drop(&self, item_stack: &ItemStack) {
        self.record_drop_stats(item_stack.item.id, item_stack.item_count);
    }

    fn record_drop_stats(&self, item_id: u16, count: u8) {
        self.increment_stat(
            statistics::StatisticCategory::Dropped,
            i32::from(item_id),
            i32::from(count),
        );
        self.increment_custom_stat(statistics::CustomStatistic::Drop, i32::from(count));
    }

    fn prepare_drop(&self, item_stack: ItemStack) -> Arc<ItemEntity> {
        let item_pos = self.living_entity.entity.pos.load()
            + Vector3::new(0.0, self.living_entity.entity.get_eye_height() - 0.3, 0.0);
        let entity = Entity::new(self.world(), item_pos, &EntityType::ITEM);

        let pitch = f64::from(self.living_entity.entity.pitch.load()).to_radians();
        let yaw = f64::from(self.living_entity.entity.yaw.load()).to_radians();
        let pitch_sin = pitch.sin();
        let pitch_cos = pitch.cos();
        let yaw_sin = yaw.sin();
        let yaw_cos = yaw.cos();
        let horizontal_offset = rand::random::<f64>() * TAU;
        let l = 0.02 * rand::random::<f64>();

        let velocity = Vector3::new(
            (-yaw_sin * pitch_cos).mul_add(0.3, horizontal_offset.cos() * l),
            (rand::random::<f64>() - rand::random::<f64>())
                .mul_add(0.1, (-pitch_sin).mul_add(0.3, 0.1)),
            (yaw_cos * pitch_cos).mul_add(0.3, horizontal_offset.sin() * l),
        );

        Arc::new(ItemEntity::new_with_velocity(
            entity, item_stack, velocity, 40,
        ))
    }

    pub fn drop_held_item(&self, drop_stack: bool) {
        let mut item_stack = self.inventory().held_item();

        if item_stack.is_empty() {
            return;
        }

        let drop_amount = if drop_stack { item_stack.item_count } else { 1 };
        let dropped_stack = item_stack.copy_with_count(drop_amount);

        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::player_drop_item::PlayerDropItemEvent::new(
                    player_arc,
                    dropped_stack.item.registry_key.to_string(),
                    dropped_stack.item_count,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }

        item_stack.decrement(drop_amount);
        let updated_stack = item_stack.clone();
        self.inventory().set_held_item(updated_stack.clone());

        self.drop_item(dropped_stack);

        let inv: Arc<dyn Inventory> = self.inventory.clone();
        let screen_binding = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut screen_handler = screen_binding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected_slot = self.inventory.get_selected_slot();
        if let Some(slot_index) = screen_handler.get_slot_index(&inv, selected_slot as usize) {
            screen_handler.set_received_stack(slot_index, updated_stack);
            screen_handler.send_content_updates();
        }
    }

    pub fn swap_item(&self) {
        if let Some(server) = self.world().server.upgrade()
            && let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            let mut event = crate::plugin::api::events::player::player_swap_hands::PlayerSwapHandItemsEvent::new(player_arc);
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        if self.living_entity.drinking_hand().is_some() {
            self.living_entity.clear_active_hand();
        }
        let (main_hand_item, off_hand_item) = self.inventory.swap_item();
        let equipment = &[
            (EquipmentSlot::MAIN_HAND, main_hand_item),
            (EquipmentSlot::OFF_HAND, off_hand_item),
        ];
        self.living_entity.send_equipment_changes(equipment);
    }

    #[must_use]
    pub fn is_text_filtering_enabled(&self) -> bool {
        self.config.load().text_filtering
    }

    pub fn send_chat_message(
        self: &Arc<Self>,
        tracked: &crate::net::chat::OutgoingChatMessage,
        filtered: bool,
        chat_type: sculith_protocol::codec::var_int::VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        tracked.send_to_player(self, filtered, chat_type, sender_name, target_name);
    }

    pub fn send_system_message(&self, text: &TextComponent) {
        self.send_system_message_raw(text, false);
    }

    pub fn send_system_message_raw(&self, text: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(text, overlay);
        let locale = Locale::from_str(&self.config.load().locale).unwrap_or(Locale::EnUs);
        let be_packet = match &*text.0.content {
            sculith_util::text::TextContent::Translate {
                translate,
                bedrock_translate,
                with,
            } => {
                let key = bedrock_translate.as_deref().unwrap_or(translate.as_ref());
                let parameters = with
                    .iter()
                    .map(sculith_util::text::TextComponentBase::to_bedrock_string)
                    .collect();
                SText::translation(key.to_string(), parameters)
            }
            _ => SText::system_message(text.0.to_bedrock_legacy(locale)),
        };
        self.try_enqueue_packet_editioned(&je_packet, &be_packet);
    }

    fn tick_inventory_item_components(&self, server: &Server) {
        use sculith_data::data_component_impl::{LodestoneTrackerImpl, MapPostProcessingImpl};

        let needs_tick = |stack: &ItemStack| -> bool {
            !stack.is_empty()
                && !stack.patch.is_empty()
                && (stack
                    .get_data_component::<MapPostProcessingImpl>()
                    .is_some()
                    || stack.get_data_component::<LodestoneTrackerImpl>().is_some())
        };

        let mut candidates: Vec<(usize, ItemStack)> = Vec::new();
        {
            let main = self
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (slot_idx, stack) in main.iter().enumerate() {
                if needs_tick(stack) {
                    candidates.push((slot_idx, stack.clone()));
                }
            }
        }
        {
            let equipment = self
                .inventory
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (&slot_idx, eq_slot) in self.inventory.equipment_slots.iter() {
                if let Some(stack) = equipment.equipment.get(eq_slot)
                    && needs_tick(stack)
                {
                    candidates.push((slot_idx, stack.clone()));
                }
            }
        }
        if candidates.is_empty() {
            return;
        }

        let world = self.world();
        let mut any_changed = false;
        for (slot_idx, expected) in candidates {
            let mut stack = expected.clone();
            let mut changed = crate::world::map::resolve_map_post_processing(&mut stack, server);

            if let Some(tracker) = stack.get_data_component::<LodestoneTrackerImpl>()
                && tracker.tracked
                && let Some(target) = &tracker.target
                && target.dimension == world.dimension.minecraft_name
            {
                let pos = BlockPos::new(target.x, target.y, target.z);
                if world.level.is_chunk_loaded(&pos.chunk_position())
                    && world.get_block(&pos) != &Block::LODESTONE
                {
                    stack.set_data_component(LodestoneTrackerImpl {
                        target: None,
                        tracked: true,
                    });
                    changed = true;
                }
            }

            if changed {
                any_changed |= self
                    .inventory
                    .replace_slot_if_equal(slot_idx, &expected, stack);
            }
        }

        if any_changed {
            self.player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
        }
    }

    pub fn add_effect(&self, effect: Effect) {
        self.living_entity.add_effect(effect);
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::EffectsChanged,
        );
    }

    pub fn has_effect(&self, effect_type: &'static StatusEffect) -> bool {
        self.living_entity.has_effect(effect_type)
    }

    pub fn get_effect(&self, effect_type: &'static StatusEffect) -> Option<Effect> {
        self.living_entity.get_effect(effect_type)
    }

    pub fn get_active_effects(&self) -> Vec<Effect> {
        let effects = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        effects.values().cloned().collect()
    }

    #[must_use]
    pub fn get_raid_omen_position(&self) -> Option<BlockPos> {
        self.raid_omen_position.load()
    }

    pub fn set_raid_omen_position(&self, pos: BlockPos) {
        self.raid_omen_position.store(Some(pos));
    }

    pub fn clear_raid_omen_position(&self) {
        self.raid_omen_position.store(None);
    }

    pub fn send_active_effects(&self) {
        let effects: Vec<_> = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for effect in &effects {
            self.send_effect(effect);
        }
    }

    /**
     * Send a clientside only effect to the player.
     * It won't be tracked on the server.
     */
    pub fn send_effect(&self, effect: &Effect) {
        if !self.client.supports_effect(effect.effect_type) {
            return;
        }
        let mut flag: i8 = 0;

        if effect.ambient {
            flag |= 1;
        }
        if effect.show_particles {
            flag |= 2;
        }
        if effect.show_icon {
            flag |= 4;
        }
        if effect.blend {
            flag |= 8;
        }

        let effect_id = VarInt(i32::from(effect.effect_type.id));
        let je_packet = CUpdateMobEffect::new(
            self.entity_id().into(),
            effect_id,
            effect.amplifier.into(),
            effect.duration.into(),
            flag,
        );
        let Some(bedrock_effect_id) = effect.effect_type.to_bedrock_id() else {
            self.try_send_client_packet(&je_packet);
            return;
        };
        let tick = self.world().get_world_age().max(0) as u64;
        let be_packet = sculith_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(self.entity_id() as u64),
            event_id: sculith_protocol::bedrock::client::CMobEffect::EVENT_ADD,
            effect_id: VarInt(bedrock_effect_id),
            effect_amplifier: VarInt(i32::from(effect.amplifier)),
            show_particles: effect.show_particles,
            effect_duration_ticks: VarInt(effect.duration),
            tick: VarULong(tick),
            ambient: effect.ambient,
        };
        self.try_enqueue_packet_editioned(&je_packet, &be_packet);
    }

    pub fn remove_effect(&self, effect_type: &'static StatusEffect) -> bool {
        // The world routes removals to the affected player and to each viewer.
        self.living_entity.remove_effect(effect_type)
    }

    pub fn remove_all_effects(&self) -> bool {
        let effects: Vec<_> = self
            .living_entity
            .active_effects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        let mut removed = false;
        for effect in effects {
            removed |= self.remove_effect(effect);
        }
        removed
    }

    pub fn apply_mending_from_xp(&self, mut xp: i32) -> i32 {
        if xp <= 0 {
            return xp;
        }

        let _inventory_edit = self.hold_bedrock_inventory_edit();
        let mut candidates: Vec<(usize, EquipmentSlot, ItemStack)> = Vec::new();

        let selected_slot = self.inventory.get_selected_slot() as usize;
        let mut slot_pairs: Vec<(usize, EquipmentSlot)> = vec![
            (selected_slot, EquipmentSlot::MAIN_HAND),
            (PlayerInventory::OFF_HAND_SLOT, EquipmentSlot::OFF_HAND),
        ];
        for (slot_index, slot) in self.inventory.equipment_slots.iter() {
            if slot.is_armor_slot() {
                slot_pairs.push((*slot_index, slot.clone()));
            }
        }

        for (slot_index, equipment_slot) in slot_pairs {
            let stack = self.inventory.get_slot(slot_index);
            if Self::can_mend_with_experience(&stack) {
                candidates.push((slot_index, equipment_slot, stack));
            }
        }

        if candidates.is_empty() {
            return xp;
        }

        let idx = rand::random::<u32>() as usize % candidates.len();
        let (slot_index, equipment_slot, mut stack) = candidates.swap_remove(idx);

        let repaired = stack.repair_item(xp.saturating_mul(2));
        if repaired <= 0 {
            return xp;
        }

        let xp_used = (repaired + 1) / 2;

        if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id)
            && let Some(server) = self.world().server.upgrade()
        {
            let mut event =
                crate::plugin::api::events::player::player_item_mend::PlayerItemMendEvent {
                    player: player_arc,
                    item_name: stack.item.registry_key.to_string(),
                    repair_amount: repaired,
                    exp_consumed: xp_used,
                    cancelled: false,
                };
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return xp;
            }
        }

        let updated_stack = stack.clone();
        self.inventory.set_slot(slot_index, updated_stack.clone());

        xp = xp.saturating_sub(xp_used);

        self.try_send_slot_set_packet(&CSetPlayerInventory::new(
            (slot_index as i32).into(),
            &ItemStackSerializer::from(updated_stack.clone()),
        ));
        self.sync_inventory_to_client();

        self.living_entity
            .send_equipment_changes(&[(equipment_slot, updated_stack)]);

        xp
    }

    pub fn increment_screen_handler_sync_id(&self) {
        let current_id = self.screen_handler_sync_id.load(Ordering::Relaxed);
        self.screen_handler_sync_id
            .store(current_id % 100 + 1, Ordering::Relaxed);
    }

    /// Keeps world inventory and screen updates together against regional edits.
    pub(crate) fn hold_bedrock_inventory_edit(&self) -> Option<std::sync::RwLockReadGuard<'_, ()>> {
        self.client
            .bedrock()
            .filter(|client| client.is_current_protocol())
            .map(|_| self.living_entity.hold_effect_edit())
    }

    pub(crate) fn try_regional_inventory_edit(
        &self,
    ) -> Option<std::sync::RwLockWriteGuard<'_, ()>> {
        self.living_entity.try_hold_effect_edit()
    }

    pub(crate) fn can_use_screen(&self, handler: &dyn ScreenHandler) -> bool {
        if !handler.can_use(self) {
            return false;
        }
        if let Some(menu) = handler.as_any().downcast_ref::<BeaconScreenHandler>() {
            return BeaconBlockEntity::open_beacon(self, menu).is_some();
        }
        let Some(position) = self.open_container_pos.load() else {
            return true;
        };
        let required = if handler.as_any().is::<SmithingTableScreenHandler>() {
            Some(&Block::SMITHING_TABLE)
        } else if handler.as_any().is::<CartographyTableScreenHandler>() {
            Some(&Block::CARTOGRAPHY_TABLE)
        } else {
            None
        };
        if let Some(block) = required {
            return self.can_interact_with_block_at(&position, 4.0)
                && self
                    .world()
                    .get_block_state_if_loaded(&position)
                    .is_some_and(|state| Block::from_state_id(state.id) == block);
        }
        let Some(inventory) = handler
            .as_any()
            .downcast_ref::<GenericContainerScreenHandler>()
            .and_then(|screen| screen.inventory.as_any().downcast_ref::<DoubleInventory>())
        else {
            return true;
        };

        // An open double chest retains both Arc inventories even if a half
        // is replaced. Compare the live pair before using or syncing the screen.
        let world = self.world();
        world.get_block_entity(&position).is_some_and(|chest| {
            paired_chest_for_inventory(&world, &position, &chest, inventory).is_some()
        })
    }

    fn begin_screen_change(&self) -> Option<ScreenChange<'_>> {
        self.changing_screen
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| ScreenChange(&self.changing_screen))
    }

    pub fn close_handled_screen(&self) {
        let _screen_edit = self.hold_bedrock_inventory_edit();
        let Some(change) = self.begin_screen_change() else {
            return;
        };
        let (sync_id, bedrock_window_type) = {
            let current_handler_guard = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let handler = current_handler_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sync_id = handler.sync_id();
            let window_type = handler.window_type();
            let block = self
                .open_container_pos
                .load()
                .map(|pos| self.world().get_block(&pos));
            let bedrock_window_type = if self.bedrock_mount_equip_slot(u32::from(sync_id)).is_some()
            {
                HORSE_CONTAINER_TYPE
            } else {
                bedrock_container_type(window_type, block)
            };
            (sync_id, bedrock_window_type)
        };

        self.try_enqueue_packet_editioned(
            &CCloseContainer::new(sync_id.into()),
            &sculith_protocol::bedrock::server::container_close::SContainerClose {
                container_id: sync_id,
                container_type: bedrock_window_type,
                server_initiated_close: true,
            },
        );
        self.finish_screen_close(Some(sync_id), change);
    }

    pub fn on_handled_screen_closed(&self) {
        self.close_screen_if_current(None);
    }

    pub(crate) fn close_screen_if_current(&self, expected_id: Option<u8>) -> bool {
        let _screen_edit = self.hold_bedrock_inventory_edit();
        let Some(change) = self.begin_screen_change() else {
            return false;
        };
        self.finish_screen_close(expected_id, change)
    }

    fn finish_screen_close(&self, expected_id: Option<u8>, change: ScreenChange<'_>) -> bool {
        let current_screen_handler: Arc<std::sync::Mutex<dyn ScreenHandler>> = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let mut refund = None;
        let window_type = {
            let mut handler = current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A close reply may arrive after the next menu opened. Check
            // the menu that owns the cursor and any private payment first.
            if expected_id.is_some_and(|id| id != handler.sync_id()) {
                return false;
            }
            if let Some(client) = self.client.bedrock() {
                client.clear_cursor_drag();
            }
            let wt = handler.window_type();
            if let Some(menu) = handler.as_any_mut().downcast_mut::<MerchantScreenHandler>() {
                refund = self.close_merchant(menu);
            } else {
                handler.on_closed(self);
            }
            if let Some(menu) = handler.as_any().downcast_ref::<BeaconScreenHandler>() {
                self.beacon_payment.closed(menu);
            }
            wt
        };

        let player_screen_handler: Arc<std::sync::Mutex<dyn ScreenHandler>> =
            self.player_screen_handler.clone();

        if !Arc::ptr_eq(&player_screen_handler, &current_screen_handler) {
            player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .copy_shared_slots(current_screen_handler);
        }

        *self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            self.player_screen_handler.clone();
        self.open_container_pos.store(None);
        self.bedrock_mount_screen.store(None);

        // Refund and close listeners may now open a replacement menu.
        drop(change);
        if let Some(refund) = refund {
            refund.finish();
        }

        // A close listener can open another screen. Finish detaching the old
        // one first so it cannot be closed twice or replace the listener's menu.
        let world = self.living_entity.entity.world.load();
        let server = world.server.upgrade();
        if let Some(server) = server
            && let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id)
        {
            let mut event =
                crate::plugin::api::events::player::inventory_close::InventoryCloseEvent::new(
                    &player_arc,
                    window_type,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
        }

        true
    }

    pub fn on_screen_handler_opened<T: ScreenHandler + ?Sized>(
        &self,
        screen_handler: &std::sync::Mutex<T>,
    ) {
        if let Some(client) = self.client.bedrock() {
            client.clear_cursor_drag();
        }
        let mut screen_handler = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(menu) = screen_handler
            .as_any()
            .downcast_ref::<BeaconScreenHandler>()
        {
            self.beacon_payment.opened(menu);
        }
        if let Some(menu) = screen_handler
            .as_any_mut()
            .downcast_mut::<MerchantScreenHandler>()
        {
            self.merchant_inputs.opened(menu);
        }
        screen_handler.get_behaviour_mut().cursor_stack = self.inventory_cursor.clone();
        screen_handler.add_listener(self.screen_handler_listener.clone());
        screen_handler.update_sync_handler(self.screen_handler_sync_handler.clone());
    }

    pub fn on_rename_item(self: &Arc<Self>, packet: &SRenameItem<'_>) {
        self.update_last_action_time();

        let mut prepare_event =
            crate::plugin::api::events::inventory::prepare_anvil::PrepareAnvilEvent::new(
                self.clone(),
                packet.item_name.to_string(),
                1,
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut prepare_event);
        }

        let screen_handler_arc = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(anvil_handler) = screen_handler
            .as_any_mut()
            .downcast_mut::<sculith_inventory::anvil::AnvilScreenHandler>()
        {
            anvil_handler.set_item_name(packet.item_name, self.has_infinite_materials());
        }
    }

    fn player_screen_is_current(&self) -> bool {
        let current = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::ptr::addr_eq(
            Arc::as_ptr(&current),
            Arc::as_ptr(&self.player_screen_handler),
        )
    }

    // Both inventory events can synchronously open another menu. Leave that
    // menu and its private payment alone, before reserving a second merchant.
    fn prepare_screen_open(&self, notify: bool) -> Option<ScreenChange<'_>> {
        if self.changing_screen.load(Ordering::Acquire) {
            return None;
        }
        if !self.player_screen_is_current() {
            self.close_handled_screen();
            if !self.player_screen_is_current() {
                return None;
            }
        }
        if notify {
            let world = self.world();
            if let Some(server) = world.server.upgrade()
                && let Some(player_arc) = world.get_player_by_uuid(self.gameprofile.id)
            {
                let mut event =
                    crate::plugin::api::events::inventory::inventory_open::InventoryOpenEvent::new(
                        player_arc,
                    );
                server.plugin_manager.fire_blocking(&server, &mut event);
                if event.cancelled {
                    return None;
                }
            }
        }
        let change = self.begin_screen_change()?;
        self.player_screen_is_current().then_some(change)
    }

    pub fn open_handled_screen(
        &self,
        screen_handler_factory: &dyn ScreenHandlerFactory,
        block_pos: Option<BlockPos>,
    ) -> Option<u8> {
        let _screen_edit = self.hold_bedrock_inventory_edit();
        let custom_name = block_pos
            .and_then(|pos| self.world().get_block_entity(&pos))
            .and_then(|be| be.get_custom_name());
        let display_name = custom_name.unwrap_or_else(|| screen_handler_factory.get_display_name());

        if let Some(pos) = block_pos
            && let Some(be) = self.world().get_block_entity(&pos)
            && let Some(lock) = be.get_lock()
            && self.gamemode.load() != GameMode::Spectator
            && !lock.unlocks_with(&self.inventory.held_item())
        {
            self.send_system_message_raw(
                &TextComponent::translate("container.isLocked", [display_name]),
                true,
            );
            self.world().play_sound(
                sculith_data::sound::Sound::BlockChestLocked,
                sculith_data::sound::SoundCategory::Blocks,
                &pos.to_centered_f64(),
            );
            return None;
        }

        let _change = self.prepare_screen_open(true)?;

        self.increment_screen_handler_sync_id();

        if let Some(screen_handler) = screen_handler_factory.create_screen_handler(
            self.screen_handler_sync_id.load(Ordering::Relaxed),
            &self.inventory,
            self,
        ) {
            let screen_handler_temp = screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sync_id = screen_handler_temp.sync_id();
            let window_type = screen_handler_temp.window_type()?;

            let java_packet =
                COpenScreen::new(sync_id.into(), (window_type as i32).into(), &display_name);

            let block = block_pos.map(|pos| self.world().get_block(&pos));
            let bedrock_window_type = bedrock_container_type(Some(window_type), block);

            let bedrock_packet = CContainerOpen {
                container_id: sync_id,
                container_type: bedrock_window_type,
                position: block_pos.unwrap_or(BlockPos::ZERO),
                target_entity_id: VarLong(-1),
            };

            self.try_enqueue_packet_editioned(&java_packet, &bedrock_packet);

            drop(screen_handler_temp);
            self.on_screen_handler_opened(&screen_handler);
            *self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = screen_handler;
            self.open_container_pos.store(block_pos);
            Some(self.screen_handler_sync_id.load(Ordering::Relaxed))
        } else {
            if self.is_spectator() {
                self.send_system_message_raw(
                    &TextComponent::translate(translation::java::CONTAINER_SPECTATORCANTOPEN, [])
                        .color_named(NamedColor::Red),
                    true,
                );
            }
            None
        }
    }

    /// Opens the inventory of the vehicle this player rides (horses, chest boats, etc.).
    pub fn open_vehicle_inventory(self: &Arc<Self>) -> bool {
        let Some(vehicle) = self.get_entity().get_vehicle() else {
            return false;
        };
        if let Some(horse) = vehicle.get_mob().and_then(|mob| mob.as_abstract_horse()) {
            horse.open_custom_inventory_screen(self);
            return true;
        }
        if let Some(boat) = vehicle
            .cast_any()
            .downcast_ref::<crate::entity::vehicle::boat::BoatEntity>()
        {
            return boat.open_custom_inventory_screen(self);
        }
        false
    }

    pub(crate) fn on_started_riding(&self) {
        self.entered_lava_pos.store(None);
        if let ClientPlatform::Bedrock(client) = self.client.as_ref() {
            client.reset_horse_jump();
        }
    }

    /// Only rears and plays the sound; the rider's client simulates the jump itself.
    pub fn start_riding_jump(&self, server: &Arc<Server>, jump_scale: i32) {
        if let Some(vehicle) = self.get_entity().get_vehicle() {
            self.try_start_riding_jump(server, vehicle.as_ref(), jump_scale);
        }
    }

    pub(crate) fn try_start_riding_jump(
        &self,
        server: &Arc<Server>,
        vehicle: &dyn EntityBase,
        jump_scale: i32,
    ) -> bool {
        let Some(horse) = vehicle.get_mob().and_then(|mob| mob.as_abstract_horse()) else {
            return false;
        };
        let vehicle_id = vehicle.get_entity().entity_id;
        let still_controls_horse = || {
            horse.can_jump()
                && self.get_entity().get_vehicle().is_some_and(|ridden| {
                    ridden.get_entity().entity_id == vehicle_id
                        && vehicle
                            .get_controlling_passenger()
                            .is_some_and(|rider| rider.get_entity().entity_id == self.entity_id())
                })
        };
        if jump_scale <= 0 || !still_controls_horse() {
            return false;
        }
        let mut event = HorseJumpEvent::new(vehicle_id, player_jump_pending_scale(jump_scale));
        server.plugin_manager.fire_blocking(server, &mut event);
        if event.cancelled || !still_controls_horse() {
            return false;
        }
        horse.handle_start_jump(jump_scale);
        true
    }

    pub fn open_mount_screen(
        &self,
        inventory_columns: i32,
        mount_id: i32,
        bedrock_equip_slot: usize,
        bedrock_slots: NbtCompound,
        create_handler: impl FnOnce(u8, &Arc<PlayerInventory>) -> SharedScreenHandler,
    ) -> bool {
        let _screen_edit = self.hold_bedrock_inventory_edit();
        let Some(_change) = self.prepare_screen_open(true) else {
            return false;
        };

        self.increment_screen_handler_sync_id();
        let sync_id = self.screen_handler_sync_id.load(Ordering::Relaxed);
        let screen_handler = create_handler(sync_id, &self.inventory);
        self.bedrock_mount_screen
            .store(Some((sync_id, bedrock_equip_slot)));
        self.try_enqueue_packet_editioned(
            &COpenMountScreen::new(sync_id, inventory_columns.into(), mount_id),
            &CUpdateEquip {
                container_id: sync_id,
                container_type: HORSE_CONTAINER_TYPE,
                size: VarInt(0),
                entity_unique_id: VarLong(i64::from(mount_id)),
                data: bedrock_slots,
            },
        );
        self.on_screen_handler_opened(&screen_handler);
        *self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = screen_handler;
        self.open_container_pos.store(None);
        true
    }

    /// The Java slot shown in the single Bedrock equipment slot, if `window_id` is a mount screen.
    fn bedrock_mount_equip_slot(&self, window_id: u32) -> Option<usize> {
        self.bedrock_mount_screen
            .load()
            .filter(|(sync_id, _)| u32::from(*sync_id) == window_id)
            .map(|(_, equip_slot)| equip_slot)
    }

    pub fn open_handled_screen_direct(
        &self,
        screen_handler: Arc<std::sync::Mutex<dyn ScreenHandler>>,
        title: &TextComponent,
    ) {
        let _screen_edit = self.hold_bedrock_inventory_edit();
        let Some(_change) = self.prepare_screen_open(false) else {
            return;
        };

        let screen_handler_temp = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sync_id = screen_handler_temp.sync_id();
        let Some(window_type) = screen_handler_temp.window_type() else {
            return;
        };

        let java_packet = COpenScreen::new(sync_id.into(), (window_type as i32).into(), title);

        let bedrock_window_type = bedrock_container_type(Some(window_type), None);

        let bedrock_packet = CContainerOpen {
            container_id: sync_id,
            container_type: bedrock_window_type,
            position: BlockPos::ZERO,
            target_entity_id: VarLong(-1),
        };

        self.try_enqueue_packet_editioned(&java_packet, &bedrock_packet);

        drop(screen_handler_temp);
        self.on_screen_handler_opened(&screen_handler);
        *self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = screen_handler;
        self.open_container_pos.store(None);
    }

    #[allow(clippy::too_many_lines)]
    pub fn on_slot_click(self: &Arc<Self>, packet: SClickSlot, server: &Arc<Server>) {
        use sculith_inventory::crafting::recipe_provider::RecipeProvider;
        self.update_last_action_time();
        let recipe_revision = server.recipe_manager.recipe_revision();

        let clicked_screen = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (
            sync_id,
            can_use,
            is_slot_valid,
            available_slots,
            clicked_item,
            cursor_item,
            window_type,
            smithing_click,
            table_click,
            merchant_drop,
            storage_click,
        ) = {
            let screen_handler = clicked_screen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let b = screen_handler.get_behaviour();
            let sync_id = b.sync_id;
            let can_use = self.can_use_screen(&*screen_handler);
            let is_slot_valid = screen_handler.is_slot_valid(i32::from(packet.slot));
            let available_slots = b.slots.len();

            let clicked_item = (packet.slot >= 0 && (packet.slot as usize) < b.slots.len())
                .then(|| b.slots[packet.slot as usize].get_cloned_stack());

            let cursor_item = Some(
                b.cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );

            let window_type = screen_handler.window_type();
            let smithing_click = if packet.slot == 3 {
                smithing::OutputClick::capture(self, &clicked_screen, &*screen_handler)
            } else {
                None
            };

            (
                sync_id,
                can_use,
                is_slot_valid,
                available_slots,
                clicked_item,
                cursor_item,
                window_type,
                smithing_click,
                cartography::TableClick::capture(self, &clicked_screen, &*screen_handler),
                if packet.slot == 2
                    && packet.mode == SlotActionType::Throw
                    && matches!(packet.button, 0 | 1)
                {
                    MerchantDrop::capture(self, &clicked_screen, &*screen_handler)
                } else {
                    None
                },
                storage_click::Snapshot::before_hooks(
                    self,
                    server,
                    &clicked_screen,
                    &*screen_handler,
                    &packet,
                ),
            )
        };

        let slot = packet.slot;
        let raw_slot = slot; // For now raw_slot == slot, as we don't have separate view/inventory indexing yet
        let hotbar_button = if matches!(packet.mode, SlotActionType::Swap) {
            packet.button
        } else {
            -1
        };

        let click_type = match packet.mode {
            SlotActionType::Pickup => {
                if packet.button == SClickSlot::BUTTON_LEFT {
                    ClickType::Left
                } else {
                    ClickType::Right
                }
            }
            SlotActionType::QuickMove => {
                if packet.button == SClickSlot::BUTTON_LEFT {
                    ClickType::ShiftLeft
                } else {
                    ClickType::ShiftRight
                }
            }
            SlotActionType::Swap => ClickType::NumberKey(packet.button as u8),
            SlotActionType::Clone => ClickType::Middle,
            SlotActionType::Throw => {
                if packet.button == SClickSlot::BUTTON_DROP_SINGLE {
                    ClickType::Drop
                } else {
                    ClickType::ControlDrop
                }
            }
            SlotActionType::QuickCraft => {
                if [0, 4, 8].contains(&packet.button) {
                    ClickType::Left
                } else if [1, 5, 9].contains(&packet.button) {
                    ClickType::Right
                } else {
                    ClickType::Middle
                }
            }
            SlotActionType::PickupAll => ClickType::DoubleClick,
        };

        if i32::from(sync_id) != packet.sync_id.0 {
            send_cancellable_blocking! {{
                server;
                InventoryClickEvent::new(
                    self,
                    window_type,
                    click_type,
                    slot,
                    raw_slot,
                    None,
                    cursor_item,
                    i32::from(hotbar_button),
                );
                'after: {}
                'cancelled: {}
            }}
            return;
        }

        if self.gamemode.load() == GameMode::Spectator {
            let screen_handler_arc = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sync_state();
            return;
        }

        if !can_use {
            warn!(
                "Player {} interacted with invalid menu {:?}",
                self.gameprofile.name, window_type
            );
            return;
        }

        if !is_slot_valid {
            warn!(
                "Player {} clicked invalid slot index: {}, available slots: {}",
                self.gameprofile.name, slot, available_slots
            );
            return;
        }

        let cancel_screen = || {
            let screen_handler_arc = self
                .current_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            screen_handler_arc
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancel();
        };

        send_cancellable_blocking! {{
            server;
            InventoryClickEvent::new(
                self,
                window_type,
                click_type,
                slot,
                raw_slot,
                clicked_item.clone(),
                cursor_item,
                i32::from(hotbar_button),
            );
            'after: {}
            'cancelled: {
                cancel_screen();
                return;
            }
        }}

        let mut interact_event =
            crate::plugin::api::events::inventory::inventory_interact::InventoryInteractEvent::new(
                self.clone(),
            );
        if let Some(server) = self.world().server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut interact_event);
        }
        if interact_event.cancelled {
            cancel_screen();
            return;
        }

        let craft_result = match window_type {
            Some(WindowType::Beacon | WindowType::Smithing) => false,
            Some(WindowType::CartographyTable) => {
                slot == 2
                    && matches!(
                        packet.mode,
                        SlotActionType::Pickup
                            | SlotActionType::QuickMove
                            | SlotActionType::Swap
                            | SlotActionType::Throw
                    )
            }
            _ => slot == 0,
        };
        if craft_result
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
        {
            let mut craft_event =
                crate::plugin::api::events::inventory::craft_item::CraftItemEvent::new(
                    self.clone(),
                    stack.item.registry_key.to_string(),
                );
            let mut prep_craft =
                crate::plugin::api::events::inventory::prepare_item_craft::PrepareItemCraftEvent::new(
                    self.clone(),
                    stack.item.registry_key.to_string(),
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut craft_event);
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_craft);
            }
            if craft_event.cancelled || prep_craft.cancelled {
                cancel_screen();
                return;
            }
        }

        if window_type == Some(WindowType::Smithing)
            && slot == 3
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
            && !self.allow_smithing(server, stack)
        {
            cancel_screen();
            return;
        }

        if (window_type == Some(WindowType::Furnace)
            || window_type == Some(WindowType::BlastFurnace)
            || window_type == Some(WindowType::Smoker))
            && slot == 2
            && let Some(ref stack) = clicked_item
            && !stack.is_empty()
        {
            let mut extract_event =
                crate::plugin::api::events::inventory::furnace_extract::FurnaceExtractEvent::new(
                    self.clone(),
                    sculith_util::math::position::BlockPos::new(0, 0, 0),
                    stack.item.registry_key.to_string(),
                    stack.item_count as u32,
                    0.0,
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut extract_event);
            }
        }

        if window_type == Some(WindowType::Grindstone)
            && let Some(ref stack) = clicked_item
        {
            let mut prep_grindstone =
                crate::plugin::api::events::inventory::prepare_grindstone::PrepareGrindstoneEvent::new(
                    self.clone(),
                    if stack.is_empty() { None } else { Some(stack.item.registry_key.to_string()) },
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_grindstone);
            }
        }

        if let Some(ref stack) = clicked_item {
            let mut prep_result =
                crate::plugin::api::events::inventory::prepare_inventory_result::PrepareInventoryResultEvent::new(
                    self.clone(),
                    if stack.is_empty() { None } else { Some(stack.item.registry_key.to_string()) },
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut prep_result);
            }
        }

        if packet.mode == SlotActionType::QuickCraft {
            let mut drag_event =
                crate::plugin::api::events::inventory::inventory_drag::InventoryDragEvent::new(
                    self.clone(),
                );
            if let Some(server) = self.world().server.upgrade() {
                server
                    .plugin_manager
                    .fire_blocking(&server, &mut drag_event);
            }
            if drag_event.cancelled {
                cancel_screen();
                return;
            }
        }

        if slot == 2
            && let Some(click) = &table_click
        {
            click.take(self, server, &packet);
            cancel_screen();
            return;
        }

        if window_type == Some(WindowType::Merchant)
            && slot == 2
            && packet.mode == SlotActionType::Throw
        {
            let rewards = merchant_drop
                .filter(|drop| drop.drop_result(self))
                .map(|_| {
                    let mut menu = clicked_screen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    TradeRewards::take_from(&mut *menu)
                });
            cancel_screen();
            if let Some(rewards) = rewards {
                rewards.grant();
            }
            return;
        }

        if packet.mode == SlotActionType::Throw
            && let Some(click) = &smithing_click
            && click.single_output()
        {
            click.drop_result(self, server);
            cancel_screen();
            return;
        }

        let screen_handler_arc = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler_arc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if (!Arc::ptr_eq(&clicked_screen, &screen_handler_arc)
            && screen_handler
                .as_any()
                .is::<GenericContainerScreenHandler>())
            || storage_click.as_ref().is_some_and(|before| {
                !before.current(self, server, &screen_handler_arc, &*screen_handler, &packet)
            })
        {
            screen_handler.sync_state();
            return;
        }

        // A click listener may have reloaded the recipe registry or opened
        // a new grid with a different result in the same slot.
        if slot == 0
            && (matches!(window_type, None | Some(WindowType::Crafting))
                || matches!(
                    screen_handler.window_type(),
                    None | Some(WindowType::Crafting)
                ))
            && (!Arc::ptr_eq(&clicked_screen, &screen_handler_arc)
                || recipe_revision != server.recipe_manager.recipe_revision()
                || i32::from(screen_handler.sync_id()) != packet.sync_id.0
                || !self.can_use_screen(&*screen_handler))
        {
            screen_handler.sync_state();
            return;
        }

        // Reopening a beacon or merchant replaces the payment screen. A click
        // callback must not redirect a previously unrelated click to a trade.
        if (matches!(window_type, Some(WindowType::Beacon | WindowType::Merchant))
            || matches!(
                screen_handler.window_type(),
                Some(WindowType::Beacon | WindowType::Merchant)
            ))
            && (!Arc::ptr_eq(&clicked_screen, &screen_handler_arc)
                || i32::from(screen_handler.sync_id()) != packet.sync_id.0
                || self.is_spectator()
                || !self.can_use_screen(&*screen_handler))
        {
            screen_handler.sync_state();
            return;
        }

        // A click on another menu must not turn into a map craft after a plugin reopens the UI.
        if table_click.as_ref().map_or_else(
            || {
                screen_handler
                    .as_any()
                    .is::<CartographyTableScreenHandler>()
            },
            |snapshot| !snapshot.current(self, &screen_handler_arc, &*screen_handler),
        ) {
            if let Some(table) = screen_handler
                .as_any()
                .downcast_ref::<CartographyTableScreenHandler>()
            {
                table.refresh(self.as_ref());
            }
            screen_handler.sync_state();
            return;
        }

        if smithing_click
            .is_some_and(|snapshot| !snapshot.current(self, &screen_handler_arc, &*screen_handler))
        {
            if let Some(table) = screen_handler
                .as_any()
                .downcast_ref::<SmithingTableScreenHandler>()
            {
                table.update_output();
            }
            screen_handler.sync_state();
            return;
        }

        let not_in_sync = packet.revision.0
            != (screen_handler
                .get_behaviour()
                .revision
                .load(Ordering::Relaxed) as i32);

        let transfer = if let Some(target) = storage_click_target(&*screen_handler, &packet) {
            if i32::from(screen_handler.sync_id()) != packet.sync_id.0
                || !self.can_use_screen(&*screen_handler)
            {
                screen_handler.sync_state();
                return;
            }
            let transfer = match server.prepare_storage_transfer(self, &*screen_handler) {
                Ok(transfer) => transfer,
                Err(StorageTransferError::Busy) => {
                    if packet.mode == SlotActionType::QuickCraft {
                        screen_handler.get_behaviour_mut().drag_slots.clear();
                    } else if !not_in_sync
                        && self.defer_storage_click(
                            server,
                            &screen_handler_arc,
                            &*screen_handler,
                            packet,
                            storage_click,
                        )
                    {
                        return;
                    }
                    screen_handler.sync_state();
                    return;
                }
                Err(StorageTransferError::StaleContainer) => {
                    drop(screen_handler);
                    self.close_handled_screen();
                    return;
                }
            };
            transfer.map(|transfer| {
                let before = target.stack();
                (transfer, target, before)
            })
        } else {
            None
        };

        self.apply_slot_click(&mut *screen_handler, packet, not_in_sync, || {
            if let Some((transfer, target, before)) = transfer
                && !before.are_equal(&target.stack())
            {
                transfer.record();
            }
        });
        let rewards = TradeRewards::take_from(&mut *screen_handler);
        drop(screen_handler);
        rewards.grant();
    }

    /// Handles when the player clicks a button in a container (e.g. Enchantment Table)
    pub fn on_container_button_click(&self, packet: &SContainerButtonClick) {
        let screen_handler = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut screen_handler = screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if i32::from(screen_handler.sync_id()) != packet.window_id.0 {
            return;
        }

        screen_handler.on_button_click(self, packet.button_id.0);
    }

    pub fn has_permission(self: &Arc<Self>, server: &Server, node: &str) -> bool {
        self.has_permission_at_level(server, node, self.permission_lvl.load())
    }

    /// Like [`Self::has_permission`], but node defaults compare against `level`
    /// instead of the player's own permission level.
    pub fn has_permission_at_level(
        self: &Arc<Self>,
        server: &Server,
        node: &str,
        level: PermissionLvl,
    ) -> bool {
        let result = server.login_permission(&self.gameprofile.id, node, level);

        if !server
            .plugin_manager
            .has_handlers::<PlayerPermissionCheckEvent>()
        {
            return result;
        }
        let Some(server_arc) = self.world().server.upgrade() else {
            return result;
        };
        server_arc
            .plugin_manager
            .fire_blocking_lazy(&server_arc, || {
                PlayerPermissionCheckEvent::new(self.clone(), node.to_string(), result)
            })
            .map_or(result, |event| event.result)
    }

    pub fn is_creative(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    /// Vanilla `NeutralMob.isValidPlayerTarget`: not creative or spectator, and the world is
    /// not Peaceful. `abilities.invulnerable` is left out like vanilla, `can_attack` checks it.
    #[must_use]
    pub fn is_valid_mob_target(&self) -> bool {
        !self.is_creative()
            && !self.is_spectator()
            && self.world().level_info.load().difficulty != Difficulty::Peaceful
    }

    /// Swing the hand of the player
    pub fn swing_hand(&self, hand: Hand, all: bool) {
        let world = self.world();
        let entity_id = self.entity_id();

        let je_packet = sculith_protocol::java::client::play::CSwingArm::new(
            VarInt(entity_id),
            hand == Hand::Left,
        );

        let be_packet = sculith_protocol::bedrock::server::animate::SAnimate {
            action: sculith_protocol::bedrock::server::animate::AnimateAction::SwingArm,
            target_actor_runtime_id: sculith_protocol::codec::var_ulong::VarULong(entity_id as u64),
            data: 0.0,
            swing_source: None,
            hand: u8::from(hand == Hand::Left),
        };

        if all {
            world.broadcast_editioned(&je_packet, &be_packet);
        } else {
            world.broadcast_packet_except_editioned(&[self.gameprofile.id], &je_packet, &be_packet);
        }
    }

    /// Start using an item (e.g. drawing a bow)
    pub fn start_using_item(&self, hand: Hand) {
        self.using_item.store(true, Ordering::Relaxed);
        self.item_use_start_time
            .store(self.tick_counter.load(Ordering::Relaxed), Ordering::Relaxed);
        self.using_hand.store(Some(hand));
    }

    /// Stop using an item
    pub fn stop_using_item(&self) {
        self.using_item.store(false, Ordering::Relaxed);
        self.using_hand.store(None);
    }

    /// Get the number of ticks the item has been in use
    pub fn get_item_use_ticks(&self) -> i32 {
        if !self.using_item.load(Ordering::Relaxed) {
            return 0;
        }
        self.tick_counter.load(Ordering::Relaxed) - self.item_use_start_time.load(Ordering::Relaxed)
    }

    /// Find arrow in inventory (main hand, offhand, or inventory slots)
    pub fn find_arrow(&self) -> Option<usize> {
        let inventory = &self.inventory;

        // Check offhand first
        let stack = inventory.get_slot(PlayerInventory::OFF_HAND_SLOT);
        if crate::item::items::projectile_weapon::ProjectileWeaponItem::is_arrow(stack.item)
            && stack.item_count > 0
        {
            return Some(PlayerInventory::OFF_HAND_SLOT);
        }

        // Check hotbar and main inventory
        for slot in 0..PlayerInventory::MAIN_SIZE {
            let stack = inventory.get_slot(slot);
            if crate::item::items::projectile_weapon::ProjectileWeaponItem::is_arrow(stack.item)
                && stack.item_count > 0
            {
                return Some(slot);
            }
        }

        None
    }

    /// Find crossbow projectile in inventory (offhand/mainhand arrow or firework rocket, then inventory arrows)
    pub fn find_crossbow_projectile(&self) -> Option<usize> {
        let inventory = &self.inventory;

        let off_hand = inventory.get_slot(PlayerInventory::OFF_HAND_SLOT);
        if crate::item::items::projectile_weapon::ProjectileWeaponItem::is_arrow_or_firework(
            off_hand.item,
        ) && off_hand.item_count > 0
        {
            return Some(PlayerInventory::OFF_HAND_SLOT);
        }

        let selected = inventory.get_selected_slot() as usize;
        let main_hand = inventory.get_slot(selected);
        if crate::item::items::projectile_weapon::ProjectileWeaponItem::is_arrow_or_firework(
            main_hand.item,
        ) && main_hand.item_count > 0
        {
            return Some(selected);
        }

        self.find_arrow()
    }

    /// Consume one arrow from the specified slot
    pub fn consume_arrow(&self, slot: usize) -> bool {
        let gamemode = self.gamemode.load();
        if gamemode == GameMode::Creative {
            return true; // Don't consume in creative
        }

        let inventory = &self.inventory;
        let mut stack = inventory.get_slot(slot);
        match stack.item_count {
            2.. => {
                stack.item_count -= 1;
                inventory.set_slot(slot, stack);
                true
            }
            1 => {
                inventory.set_slot(slot, ItemStack::EMPTY.clone());
                true
            }
            _ => false,
        }
    }

    /// Returns the main non-air `BlockPos` underneath the player.
    pub fn get_supporting_block_pos(&self) -> Option<BlockPos> {
        let entity = self.get_entity();
        let entity_pos = entity.pos.load();
        let aabb = entity.bounding_box.load();
        let world = self.world();

        // Create the thin bounding box directly underneath the entity's feet
        let footprint = BoundingBox::new(
            Vector3::new(aabb.min.x, aabb.min.y - 1.0e-6, aabb.min.z),
            Vector3::new(aabb.max.x, aabb.min.y, aabb.max.z),
        );

        let min_pos = footprint.min_block_pos();
        let max_pos = footprint.max_block_pos();

        let mut closest_candidate = None;
        let mut min_dist_sq = f64::MAX;

        // Iterate through candidates
        let _ = world.for_each_non_air_block_in_box(min_pos, max_pos, |pos, _id| {
            // Calculate distance squared from the block's center to the entity's position
            let block_center_x = f64::from(pos.0.x) + 0.5;
            let block_center_y = f64::from(pos.0.y) + 0.5;
            let block_center_z = f64::from(pos.0.z) + 0.5;

            let dx = block_center_x - entity_pos.x;
            let dy = block_center_y - entity_pos.y;
            let dz = block_center_z - entity_pos.z;
            let dist_sq = dx * dx + dy * dy + dz * dz;

            // Pick the block with the smallest distance
            if dist_sq < min_dist_sq {
                min_dist_sq = dist_sq;
                closest_candidate = Some(pos);
            } else if (dist_sq - min_dist_sq).abs() < f64::EPSILON {
                // If the distance is the same, pick the block with the smallest y, then z, then x
                if let Some(best_pos) = closest_candidate {
                    let is_smaller = pos.0.y < best_pos.0.y
                        || (pos.0.y == best_pos.0.y && pos.0.z < best_pos.0.z)
                        || (pos.0.y == best_pos.0.y
                            && pos.0.z == best_pos.0.z
                            && pos.0.x < best_pos.0.x);

                    if is_smaller {
                        closest_candidate = Some(pos);
                    }
                }
            }
            std::ops::ControlFlow::Continue(())
        });

        // Return the closest block if we found one
        if closest_candidate.is_some() {
            return closest_candidate;
        }

        // Fallback to the block directly underneath the player's position if no candidates were found
        let fallback_pos = BlockPos::new(
            entity_pos.x.floor() as i32,
            (entity_pos.y - 0.2).floor() as i32,
            entity_pos.z.floor() as i32,
        );

        let state = world.get_block_state(&fallback_pos);
        (!state.is_air()).then_some(fallback_pos)
    }

    pub fn get_command_source(self: &Arc<Self>, server: &Arc<Server>) -> CommandSource {
        CommandSender::Player(self.clone()).into_source(server)
    }

    pub fn has_advancement(
        &self,
        advancement: &'static sculith_data::advancement::Advancement,
    ) -> bool {
        self.advancements.try_lock().is_ok_and(|advancements| {
            advancements
                .progress
                .map
                .get(advancement)
                .is_some_and(crate::entity::player::advancement::AdvancementProgress::is_done)
        })
    }

    pub fn has_item_in_inventory(&self, item: &sculith_data::item::Item) -> bool {
        let main_inv = self
            .inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for stack in main_inv.iter() {
            if !stack.is_empty() && stack.item.id == item.id {
                return true;
            }
        }
        let equipment = self
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for stack in equipment.equipment.values() {
            if !stack.is_empty() && stack.item.id == item.id {
                return true;
            }
        }
        false
    }

    pub fn trigger_advancement_criterion(
        &self,
        advancement: &'static sculith_data::advancement::Advancement,
        criterion: &str,
    ) {
        let Some((player, result)) =
            self.advancements
                .try_lock()
                .ok()
                .and_then(|mut advancements| {
                    let player = advancements.player.upgrade()?;
                    let result = advancements.award(advancement, criterion);
                    Some((player, result))
                })
        else {
            return;
        };

        PlayerAdvancement::finish_award(&player, advancement, result);
    }

    const TRADE_AT_WORLD_HEIGHT: u8 = 2;

    /// Called inside a merchant screen lock, before any trade effects can move the buyer.
    /// Keep the highest qualifying purchase per session until it is safe to run callbacks.
    pub(crate) fn record_merchant_trade(&self) {
        let level = if self.position().y >= 319.0 {
            Self::TRADE_AT_WORLD_HEIGHT
        } else {
            1
        };
        self.pending_trade_advancement
            .fetch_max(level, Ordering::Relaxed);
    }

    fn finish_merchant_trades(&self) {
        use sculith_data::Advancement;
        if self.pending_trade_advancement.load(Ordering::Relaxed) == 0 {
            return;
        }
        let pending = self.pending_trade_advancement.swap(0, Ordering::Relaxed);
        if pending == 0 {
            return;
        }
        let mut progress = self
            .advancements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(player) = progress.player.upgrade() else {
            return;
        };
        let traded = progress.award(Advancement::ADVENTURE_TRADE, "traded");
        let high = (pending == Self::TRADE_AT_WORLD_HEIGHT).then(|| {
            progress.award(
                Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT,
                "trade_at_world_height",
            )
        });
        drop(progress);
        PlayerAdvancement::finish_award(&player, Advancement::ADVENTURE_TRADE, traded);
        if let Some(high) = high {
            PlayerAdvancement::finish_award(
                &player,
                Advancement::ADVENTURE_TRADE_AT_WORLD_HEIGHT,
                high,
            );
        }
    }

    pub fn check_inventory_advancements(&self) {
        self.finish_merchant_trades();
        if self.inventory_changed.swap(false, Ordering::Relaxed)
            && let Some(p) = self.world().get_player_by_uuid(self.gameprofile.id)
        {
            p.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::InventoryChanged,
            );
        }
    }
}

impl PartialEq for Player {
    fn eq(&self, other: &Self) -> bool {
        self.gameprofile.id == other.gameprofile.id
    }
}

impl NBTStorage for PlayerInventory {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Save the selected slot (hotbar)
        nbt.put_int("SelectedItemSlot", i32::from(self.get_selected_slot()));

        // Create inventory list with the correct capacity (inventory size)
        let mut items: Vec<NbtTag> = Vec::with_capacity(41);
        {
            let main_inv = self
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (i, stack) in main_inv.iter().enumerate() {
                if !stack.is_empty() {
                    let mut item_compound = NbtCompound::new();
                    item_compound.put_byte("Slot", i as i8);
                    stack.write_item_stack(&mut item_compound);
                    items.push(NbtTag::Compound(item_compound));
                }
            }
        }

        let mut equipment_compound = NbtCompound::new();
        {
            let equipment_guard = self
                .entity_equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (slot, stack) in &equipment_guard.equipment {
                if !stack.is_empty() {
                    let mut item_compound = NbtCompound::new();
                    stack.write_item_stack(&mut item_compound);
                    let vanilla_slot = match slot {
                        EquipmentSlot::Feet(_) => {
                            equipment_compound.put_compound("feet", item_compound.clone());
                            Some(100i8)
                        }
                        EquipmentSlot::Legs(_) => {
                            equipment_compound.put_compound("legs", item_compound.clone());
                            Some(101i8)
                        }
                        EquipmentSlot::Chest(_) => {
                            equipment_compound.put_compound("chest", item_compound.clone());
                            Some(102i8)
                        }
                        EquipmentSlot::Head(_) => {
                            equipment_compound.put_compound("head", item_compound.clone());
                            Some(103i8)
                        }
                        EquipmentSlot::OffHand(_) => {
                            equipment_compound.put_compound("offhand", item_compound.clone());
                            Some(-106i8)
                        }
                        _ => None,
                    };
                    if let Some(slot_byte) = vanilla_slot {
                        let mut inv_item_compound = NbtCompound::new();
                        inv_item_compound.put_byte("Slot", slot_byte);
                        stack.write_item_stack(&mut inv_item_compound);
                        items.push(NbtTag::Compound(inv_item_compound));
                    }
                }
            }
        }
        nbt.put_compound("equipment", equipment_compound);
        nbt.put("Inventory", NbtTag::List(items));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        // Read selected hotbar slot
        self.set_selected_slot(nbt.get_int("SelectedItemSlot").unwrap_or(0) as u8);
        // Process inventory list
        let set_stack_sync = |slot: usize, stack: ItemStack| {
            if slot < Self::MAIN_SIZE {
                let mut inv = self
                    .main_inventory
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                inv[slot] = stack;
            } else if let Some(slot) = self.equipment_slots.get(&slot) {
                self.entity_equipment
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .put(slot, stack);
            }
        };

        if let Some(inventory_list) = nbt.get_list("Inventory") {
            for tag in inventory_list {
                if let Some(item_compound) = tag.extract_compound()
                    && let Some(slot_byte) = item_compound.get_byte("Slot")
                {
                    let slot = match slot_byte {
                        100 => 36,  // feet
                        101 => 37,  // legs
                        102 => 38,  // chest
                        103 => 39,  // head
                        -106 => 40, // offhand
                        s if (0..=40).contains(&s) => s as usize,
                        _ => continue,
                    };
                    if let Some(item_stack) = ItemStack::read_item_stack(item_compound) {
                        set_stack_sync(slot, item_stack);
                    }
                }
            }
        }

        if let Some(equipment) = nbt.get_compound("equipment") {
            if let Some(offhand) = equipment.get_compound("offhand")
                && let Some(item_stack) = ItemStack::read_item_stack(offhand)
            {
                set_stack_sync(40, item_stack);
            }

            if let Some(head) = equipment.get_compound("head")
                && let Some(item_stack) = ItemStack::read_item_stack(head)
            {
                set_stack_sync(39, item_stack);
            }

            if let Some(chest) = equipment.get_compound("chest")
                && let Some(item_stack) = ItemStack::read_item_stack(chest)
            {
                set_stack_sync(38, item_stack);
            }

            if let Some(legs) = equipment.get_compound("legs")
                && let Some(item_stack) = ItemStack::read_item_stack(legs)
            {
                set_stack_sync(37, item_stack);
            }

            if let Some(feet) = equipment.get_compound("feet")
                && let Some(item_stack) = ItemStack::read_item_stack(feet)
            {
                set_stack_sync(36, item_stack);
            }
        }
    }
}

impl NBTStorageInit for PlayerInventory {}

impl NBTStorage for EnderChestInventory {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        // Create item list with the correct capacity (inventory size)
        let mut items: Vec<NbtTag> = Vec::with_capacity(Self::INVENTORY_SIZE);
        let ec_items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, stack) in ec_items.iter().enumerate() {
            if !stack.is_empty() {
                let mut item_compound = NbtCompound::new();
                item_compound.put_byte("Slot", i as i8);
                stack.write_item_stack(&mut item_compound);
                items.push(NbtTag::Compound(item_compound));
            }
        }

        nbt.put("EnderItems", NbtTag::List(items));
    }

    fn read_nbt_non_mut(&self, nbt: &NbtCompound) {
        // Process item list
        if let Some(item_list) = nbt.get_list("EnderItems") {
            let mut items = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for tag in item_list {
                if let Some(item_compound) = tag.extract_compound()
                    && let Some(slot_byte) = item_compound.get_byte("Slot")
                    && (0..Self::INVENTORY_SIZE as i8).contains(&slot_byte)
                {
                    let slot = slot_byte as usize;
                    if let Some(item_stack) = ItemStack::read_item_stack(item_compound) {
                        items[slot] = item_stack;
                    }
                }
            }
        }
    }
}

impl NBTStorageInit for EnderChestInventory {}

impl EntityBase for Player {
    fn can_hit(&self) -> bool {
        !self.is_spectator() && !self.get_entity().is_removed()
    }

    fn sound_source(&self) -> SoundCategory {
        SoundCategory::Players
    }

    /// Vanilla `Player.playSound`: everyone but this player, whose client plays it already.
    fn play_entity_sound(&self, sound: Sound, volume: f32, pitch: f32) {
        let entity = self.get_entity();
        if !entity.is_silent() {
            entity.world.load().play_sound_raw_expect(
                self,
                sound as u16,
                self.sound_source(),
                &entity.pos.load(),
                volume,
                pitch,
            );
        }
    }

    fn movement_emission(&self) -> MovementEmission {
        let entity = self.get_entity();
        let flying = self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flying;
        if flying || entity.on_ground.load(Ordering::Relaxed) && entity.is_sneaking() {
            MovementEmission::None
        } else {
            MovementEmission::All
        }
    }

    fn get_swim_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPlayerSwim)
    }

    fn get_swim_splash_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPlayerSplash)
    }

    fn get_swim_high_speed_splash_sound(&self) -> Option<Sound> {
        Some(Sound::EntityPlayerSplashHighSpeed)
    }

    fn do_water_splash_effect(&self, caller: &dyn EntityBase) {
        if !self.is_spectator() {
            self.get_entity().water_splash_effect(caller);
        }
    }

    fn get_fall_sounds(&self) -> (Sound, Sound) {
        (Sound::EntityPlayerSmallFall, Sound::EntityPlayerBigFall)
    }

    fn play_step_sound(&self, pos: &BlockPos, state: &BlockState) {
        let entity = self.get_entity();
        if entity.is_in_water() {
            entity.water_swim_sound(self);
            self.play_muffled_step_sound(state);
            return;
        }
        let primary_pos = entity.get_primary_step_sound_block_pos(pos);
        if primary_pos == *pos {
            self.play_block_step_sound(state);
            return;
        }
        let primary_state = entity.world.load().get_block_state(&primary_pos);
        self.play_block_step_sound(primary_state);
        // Vanilla `playCombinationStepSounds` adds the muffled block underneath.
        if primary_state
            .id
            .to_block()
            .has_tag(&tag::Block::MINECRAFT_COMBINATION_STEP_SOUND_BLOCKS)
        {
            self.play_muffled_step_sound(state);
        }
    }

    fn damage_with_context(
        &self,
        caller: &dyn EntityBase,
        amount: f32,
        damage_type: DamageType,
        position: Option<Vector3<f64>>,
        source: Option<&dyn EntityBase>,
        cause: Option<&dyn EntityBase>,
    ) -> bool {
        self.damage_with_context(caller, amount, damage_type, position, source, cause)
    }

    fn hurt_gear_slots(&self, gear: GearDamage) -> &'static [EquipmentSlot] {
        match gear {
            GearDamage::Armor => &[
                EquipmentSlot::FEET,
                EquipmentSlot::LEGS,
                EquipmentSlot::CHEST,
                EquipmentSlot::HEAD,
            ],
            GearDamage::Helmet => &[EquipmentSlot::HEAD],
        }
    }

    fn teleport(
        &self,
        position: Vector3<f64>,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Arc<World>,
    ) {
        if self.world_change.load() == world_transfer::WorldChange::Arriving {
            return;
        }
        if Arc::ptr_eq(&world, &self.world()) {
            let entity = self.get_entity();
            self.request_teleport(
                position,
                yaw.unwrap_or_else(|| entity.yaw.load()),
                pitch.unwrap_or_else(|| entity.pitch.load()),
            );
        } else if let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) {
            player_arc.request_world_teleport(world, position, yaw, pitch);
        }
    }

    fn get_entity(&self) -> &Entity {
        &self.living_entity.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(&self.living_entity)
    }

    fn get_player(&self) -> Option<&Player> {
        Some(self)
    }

    /// Bedrock renders remote players only from `AddPlayer`, never `AddActor`.
    /// Endstone `getBaseOffset`: a player's Bedrock position is at its eyes
    fn bedrock_y_offset(&self) -> f64 {
        f64::from(self.living_entity.entity.entity_type.eye_height)
    }

    fn feet_from_bedrock_pos(&self, wire: Vector3<f64>) -> Vector3<f64> {
        let offset = self.bedrock_y_offset();
        let mut feet = wire.add_raw(0.0, -offset, 0.0);
        // The f32 eye position can put the feet just above a landing or inside
        // a slab. Recover block faces on the 1/16 grid only if the original
        // wire value is exactly the one we would send for that height.
        let face_y = (feet.y * 16.0).round() / 16.0;
        if f64::from((face_y + offset) as f32) == wire.y {
            feet.y = face_y;
        }
        feet
    }

    fn send_bedrock_spawn_packet(&self, client: &crate::net::bedrock::BedrockClient) {
        client.ensure_listed(self);
        let mut add_player = self.bedrock_add_player(!client.uses_26_70_layout());
        let nameplate = bedrock_hud::player_nameplate(client, self.entity_id());
        let replay_nameplate = matches!(nameplate, Some(bedrock_hud::SpawnNameplate::AfterPair));
        if let Some(bedrock_hud::SpawnNameplate::Inline(score)) = nameplate {
            add_player
                .entity_data
                .set(entity_data_key::SCORE, MetadataValue::String(score));
        }
        if replay_nameplate {
            if client.try_enqueue_player_spawn(&add_player) {
                bedrock_hud::replay_player_nameplate(client, self);
            }
        } else if let Ok(data) = client.serialize_packet(&add_player) {
            client.try_enqueue_packet(data);
        }
        let main_hand = sculith_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (self.entity_id() as u64).into(),
            item: client.inventory_stack(&self.inventory.held_item()),
            slot: 0,
            selected_slot: 0,
            container_id: 0,
        };
        let off_hand = sculith_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (self.entity_id() as u64).into(),
            item: client.inventory_stack(&self.inventory.get_slot(PlayerInventory::OFF_HAND_SLOT)),
            slot: 0,
            selected_slot: 0,
            container_id: 119,
        };
        let armor = self
            .living_entity
            .bedrock_armor_packet(&[], !client.uses_26_70_layout());
        for data in [
            client.serialize_packet(&main_hand),
            client.serialize_packet(&off_hand),
            client.serialize_packet(&armor),
        ]
        .into_iter()
        .flatten()
        {
            client.try_enqueue_packet(data);
        }
    }

    fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    fn can_be_seen_as_enemy(&self) -> bool {
        !self
            .abilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invulnerable
            && !self.get_entity().invulnerable.load(Ordering::Relaxed)
            && self.can_be_seen_by_anyone()
    }

    fn set_on_fire_for_ticks(&self, ticks: u32) {
        let entity = self.get_entity();
        let ticks = if entity.invulnerable.load(Ordering::Relaxed) {
            1
        } else {
            ticks
        };
        if entity.fire_ticks.load(Ordering::Relaxed) < ticks as i32 {
            entity.fire_ticks.store(ticks as i32, Ordering::Relaxed);
        }
    }

    fn on_climbable(&self) -> bool {
        // Vanilla `Player.onClimbable`.
        !self.is_flying() && self.living_entity.on_climbable()
    }

    fn is_pushable(&self) -> bool {
        // Creative players get pushed too.
        !self.is_spectator() && self.living_entity.can_be_pushed(self.on_climbable())
    }

    fn get_name(&self) -> TextComponent {
        //TODO: team color
        TextComponent::text(self.gameprofile.name.clone())
    }

    fn get_display_name(&self) -> TextComponent {
        if let Some(display_name) = self
            .display_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return display_name.clone();
        }
        let name = self.get_name();
        let name_clone = name.clone();
        let mut name = name.click_event(ClickEvent::SuggestCommand {
            command: format!("/tell {} ", self.gameprofile.name.clone()).into(),
        });
        name = name.hover_event(HoverEvent::show_entity(
            self.living_entity.entity.entity_uuid.to_string(),
            self.living_entity.entity.entity_type.resource_name.into(),
            Some(name_clone),
        ));
        name.insertion(self.gameprofile.name.clone())
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    #[expect(clippy::too_many_lines)]
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.write_shoulders(nbt);
        if let Some(pos) = self.get_raid_omen_position()
            && self.has_effect(&StatusEffect::RAID_OMEN)
        {
            nbt.put(
                "raid_omen_position",
                NbtTag::IntArray(vec![pos.0.x, pos.0.y, pos.0.z]),
            );
        }
        nbt.put_int("DataVersion", DATA_VERSION);
        // Regional edits take these locks in the same order.
        let cursor = self
            .inventory_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inputs = self
            .personal_crafting_inventory
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inventory.write_nbt(nbt);
        write_personal_crafting_inputs(nbt, &inputs);
        if !cursor.is_empty() {
            let mut item = NbtCompound::new();
            cursor.write_item_stack(&mut item);
            nbt.put_compound("SculithCursor", item);
        }
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_nbt(nbt);
        drop(inputs);
        drop(cursor);
        let abilities = self.lock_abilities_and_hunger();
        abilities.write_nbt(nbt);
        self.hunger_manager.write_nbt(nbt);
        drop(abilities);
        self.ender_chest_inventory.write_nbt(nbt);

        self.write_experience_nbt(nbt);
        nbt.put_int("XpSeed", self.enchantment_seed.load(Ordering::Relaxed));
        nbt.put_int("Score", self.score.load(Ordering::Relaxed));
        nbt.put_short("SleepTimer", self.sleeping_since.load().unwrap_or(0) as i16);

        nbt.put_int("playerGameType", self.gamemode.load() as i32);
        if let Some(previous_gamemode) = self.previous_gamemode.load() {
            nbt.put_int("previousPlayerGameType", previous_gamemode as i32);
        }

        nbt.put_bool("seenCredits", self.seen_credits.load(Ordering::Relaxed));
        nbt.put_compound(
            "warden_spawn_tracker",
            self.warden_spawn_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_nbt(),
        );
        nbt.put_bool(
            "spawn_extra_particles_on_fall",
            self.spawn_extra_particles_on_fall.load(Ordering::Relaxed),
        );
        nbt.put_bool(
            "HasPlayedBefore",
            self.has_played_before.load(Ordering::Relaxed),
        );

        let (air_supply, drowning_tick) = {
            let _edit = self.living_entity.hold_effect_edit();
            (
                self.breath_manager
                    .air_supply
                    .load(Ordering::Relaxed)
                    .clamp(0, super::breath::MAX_AIR),
                self.breath_manager
                    .drowning_tick
                    .load(Ordering::Relaxed)
                    .clamp(0, super::breath::DROWNING_INTERVAL - 1),
            )
        };
        nbt.put_short("Air", air_supply as i16);
        nbt.put_int("AirSupply", air_supply);
        nbt.put_int("DrowningTick", drowning_tick);

        let world = self.world();
        nbt.put_string("Dimension", world.dimension.minecraft_name.to_string());
        let world_root_tag = crate::data::player_server::SAVED_WORLD_ROOT;
        let saved_world_root = world.server.upgrade().and_then(|server| {
            let root = server.world_storage_key(&world);
            if root.as_os_str().is_empty() {
                return None;
            }
            encode_saved_world_root(root)
        });
        if let Some(root) = saved_world_root {
            nbt.put_string(world_root_tag, root);
        } else {
            nbt.child_tags.remove(world_root_tag);
        }

        if let Some((respawn, pitch)) = self.saved_respawn() {
            let yaw = if respawn.yaw.is_finite() {
                respawn.yaw
            } else {
                0.0
            };
            nbt.put_int("SpawnX", respawn.position.0.x);
            nbt.put_int("SpawnY", respawn.position.0.y);
            nbt.put_int("SpawnZ", respawn.position.0.z);
            nbt.put_string(
                "SpawnDimension",
                respawn.dimension.minecraft_name.to_owned(),
            );
            nbt.put_bool("SpawnForced", respawn.force);
            nbt.put_float("SpawnAngle", yaw);

            let mut respawn_compound = NbtCompound::new();
            respawn_compound.put_string("dimension", respawn.dimension.minecraft_name.to_string());
            if let Some(root) = respawn
                .world_root
                .as_deref()
                .and_then(encode_saved_world_root)
            {
                respawn_compound.put_string(world_root_tag, root);
            }
            respawn_compound.put(
                "pos",
                NbtTag::IntArray(vec![
                    respawn.position.0.x,
                    respawn.position.0.y,
                    respawn.position.0.z,
                ]),
            );
            respawn_compound.put_float("yaw", sculith_util::math::wrap_degrees(yaw));
            respawn_compound.put_float("pitch", pitch);
            respawn_compound.put_float("angle", yaw);
            respawn_compound.put_bool("forced", respawn.force);
            nbt.put_compound("respawn", respawn_compound);
        }

        if let Some((dimension, pos)) = self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            write_last_death_location(nbt, dimension, pos);
        }

        let vehicle_uuid = self
            .living_entity
            .entity
            .get_vehicle()
            .map(|vehicle| vehicle.get_entity().entity_uuid)
            .or_else(|| self.root_vehicle_uuid.load());
        if let Some(vehicle_uuid) = vehicle_uuid {
            write_root_vehicle(nbt, vehicle_uuid);
        }
    }

    #[expect(clippy::too_many_lines)]
    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.read_shoulders(nbt);
        self.clear_raid_omen_position();
        if let Some(&[x, y, z]) = nbt.get_int_array("raid_omen_position")
            && self.has_effect(&StatusEffect::RAID_OMEN)
        {
            let pos = BlockPos::new(x, y, z);
            if self.world().is_in_build_limit(pos) {
                self.set_raid_omen_position(pos);
            }
        }
        self.inventory.read_nbt_non_mut(nbt);
        if let Some(mut cursor) = nbt
            .get_compound("SculithCursor")
            .and_then(ItemStack::read_item_stack)
        {
            self.inventory.insert_stack_anywhere(&mut cursor);
            *self
                .inventory_cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cursor;
        }
        self.beacon_payment.restore(self);
        self.merchant_inputs.restore(self);
        read_personal_crafting_inputs(
            nbt,
            &mut self
                .personal_crafting_inventory
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        self.ender_chest_inventory.read_nbt_non_mut(nbt);
        let held_item = self.inventory.held_item();
        self.living_entity
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&EquipmentSlot::MAIN_HAND, held_item);
        self.living_entity
            .apply_current_equipment_attribute_modifiers();

        self.read_experience_nbt(nbt);

        self.enchantment_seed.store(
            nbt.get_int("XpSeed").unwrap_or_else(rand::random),
            Ordering::Relaxed,
        );

        self.score
            .store(nbt.get_int("Score").unwrap_or(0), Ordering::Relaxed);
        if let Some(sleep_timer) = nbt.get_short("SleepTimer")
            && sleep_timer > 0
        {
            self.sleeping_since.store(Some(sleep_timer as u8));
        }

        self.seen_credits.store(
            nbt.get_bool("seenCredits").unwrap_or(false),
            Ordering::Relaxed,
        );
        *self
            .warden_spawn_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nbt
            .get_compound("warden_spawn_tracker")
            .map(WardenSpawnTracker::from_nbt)
            .unwrap_or_default();
        self.spawn_extra_particles_on_fall.store(
            nbt.get_bool("spawn_extra_particles_on_fall")
                .unwrap_or(false),
            Ordering::Relaxed,
        );

        let saved_gamemode = nbt
            .get_int("playerGameType")
            .or_else(|| nbt.get_byte("playerGameType").map(i32::from))
            .and_then(|val| GameMode::try_from(val).ok())
            .unwrap_or_else(|| self.gamemode.load());
        let gamemode = if self
            .world()
            .server
            .upgrade()
            .is_some_and(|server| server.basic_config.force_gamemode)
        {
            self.gamemode.load()
        } else {
            saved_gamemode
        };

        self.gamemode.store(gamemode);

        self.previous_gamemode.store(
            nbt.get_int("previousPlayerGameType")
                .or_else(|| nbt.get_byte("previousPlayerGameType").map(i32::from))
                .and_then(|val| GameMode::try_from(val).ok()),
        );

        let mut abilities = self.lock_abilities_and_hunger();
        abilities.set_for_gamemode(gamemode);
        abilities.read_nbt(nbt);
        if gamemode != saved_gamemode {
            abilities.set_for_gamemode(gamemode);
        }
        if gamemode == GameMode::Creative {
            abilities.allow_flying = true;
            abilities.creative = true;
            abilities.invulnerable = true;
        } else if gamemode == GameMode::Spectator {
            abilities.allow_flying = true;
            abilities.creative = false;
            abilities.invulnerable = true;
        }
        self.hunger_manager.read_nbt_non_mut(nbt);
        drop(abilities);

        self.living_entity.entity.invulnerable.store(
            matches!(gamemode, GameMode::Creative | GameMode::Spectator),
            Ordering::Relaxed,
        );
        self.living_entity
            .entity
            .no_physics
            .store(gamemode == GameMode::Spectator, Ordering::Relaxed);
        if gamemode == GameMode::Spectator {
            self.living_entity
                .entity
                .on_ground
                .store(false, Ordering::Relaxed);
        }

        self.has_played_before.store(
            nbt.get_bool("HasPlayedBefore").unwrap_or(false),
            Ordering::Relaxed,
        );

        if let Some(air) = nbt
            .get_short("Air")
            .map(i32::from)
            .or_else(|| nbt.get_int("AirSupply"))
        {
            self.breath_manager
                .air_supply
                .store(air.clamp(0, super::breath::MAX_AIR), Ordering::Relaxed);
        }
        if let Some(tick) = nbt.get_int("DrowningTick") {
            self.breath_manager.drowning_tick.store(
                tick.clamp(0, super::breath::DROWNING_INTERVAL - 1),
                Ordering::Relaxed,
            );
        }

        // Load any saved spawnpoint data (both vanilla "respawn" compound and legacy SpawnX/SpawnY/SpawnZ)
        if let Some(respawn_compound) = nbt.get_compound("respawn") {
            let dim = respawn_compound
                .get_string("dimension")
                .and_then(|s| Dimension::from_name(s).cloned())
                .unwrap_or_else(|| self.world().dimension.clone());
            let pos = if let Some(pos_array) = respawn_compound.get_int_array("pos")
                && pos_array.len() >= 3
            {
                BlockPos(Vector3::new(pos_array[0], pos_array[1], pos_array[2]))
            } else {
                BlockPos(Vector3::new(0, 0, 0))
            };
            let yaw = ["yaw", "angle"]
                .into_iter()
                .find_map(|key| {
                    respawn_compound
                        .get_numeric_float(key)
                        .filter(|yaw| yaw.is_finite())
                })
                .unwrap_or_default();
            let pitch = Self::clamp_respawn_pitch(
                respawn_compound
                    .get_numeric_float("pitch")
                    .unwrap_or_default(),
            );
            let force = respawn_compound.get_bool("forced").unwrap_or(false);
            let world_root = respawn_compound
                .get_string(crate::data::player_server::SAVED_WORLD_ROOT)
                .map(PathBuf::from);
            self.store_saved_respawn(
                RespawnPoint {
                    dimension: dim,
                    world_root,
                    position: pos,
                    yaw,
                    force,
                },
                pitch,
            );
        } else if let (Some(x), Some(y), Some(z)) = (
            nbt.get_int("SpawnX"),
            nbt.get_int("SpawnY"),
            nbt.get_int("SpawnZ"),
        ) {
            let dim = nbt
                .get_string("SpawnDimension")
                .and_then(|s| Dimension::from_name(s).cloned())
                .unwrap_or_else(|| self.world().dimension.clone());
            let force = nbt.get_bool("SpawnForced").unwrap_or(false);
            self.store_saved_respawn(
                RespawnPoint {
                    dimension: dim,
                    world_root: None,
                    position: BlockPos(Vector3::new(x, y, z)),
                    yaw: nbt
                        .get_numeric_float("SpawnAngle")
                        .filter(|yaw| yaw.is_finite())
                        .unwrap_or_default(),
                    force,
                },
                0.0,
            );
        }
        // Vanilla `LastDeathLocation` is `{dimension: string, pos: [i32; 3]}`.
        *self
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = read_last_death_location(nbt);
        self.root_vehicle_uuid.store(read_root_vehicle(nbt));
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_nbt(nbt);
    }

    fn get_experience_reward(&self, _killer: Option<&dyn EntityBase>) -> u32 {
        // vanilla: min(level * 7, 100)
        self.get_experience_level().saturating_mul(7).clamp(0, 100) as u32
    }

    fn tick_in_void(&self, dyn_self: &dyn EntityBase) {
        self.living_entity.tick_in_void(dyn_self);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum TitleMode {
    Title,
    SubTitle,
    ActionBar,
}

/// Represents a player's abilities and special powers.
///
/// This struct contains information about the player's current abilities, such as flight, invulnerability, and creative mode.
#[derive(Clone, Copy, Debug)]
pub struct Abilities {
    /// Indicates whether the player is invulnerable to damage.
    pub invulnerable: bool,
    /// Indicates whether the player is currently flying.
    pub flying: bool,
    /// Indicates whether the player is allowed to fly (if enabled).
    pub allow_flying: bool,
    /// Indicates whether the player is in creative mode.
    pub creative: bool,
    /// Indicates whether the player is allowed to modify the world.
    pub allow_modify_world: bool,
    /// The player's flying speed.
    pub fly_speed: f32,
    /// The field of view adjustment when the player is walking or sprinting.
    pub walk_speed: f32,
}

impl NBTStorage for Abilities {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut component = NbtCompound::new();
        component.put_bool("invulnerable", self.invulnerable);
        component.put_bool("flying", self.flying);
        component.put_bool("mayfly", self.allow_flying);
        component.put_bool("instabuild", self.creative);
        component.put_bool("mayBuild", self.allow_modify_world);
        component.put_float("flySpeed", self.fly_speed);
        component.put_float("walkSpeed", self.walk_speed);
        nbt.put_compound("abilities", component);
    }

    fn read_nbt(&mut self, nbt: &mut NbtCompound) {
        Self::read_nbt(self, nbt);
    }
}

impl NBTStorageInit for Abilities {}

impl Default for Abilities {
    fn default() -> Self {
        Self {
            invulnerable: false,
            flying: false,
            allow_flying: false,
            creative: false,
            allow_modify_world: true,
            fly_speed: 0.05,
            walk_speed: 0.1,
        }
    }
}

impl Abilities {
    pub fn read_nbt(&mut self, nbt: &NbtCompound) {
        if let Some(component) = nbt.get_compound("abilities") {
            self.invulnerable = component.get_bool("invulnerable").unwrap_or(false);
            self.flying = component.get_bool("flying").unwrap_or(false);
            self.allow_flying = component.get_bool("mayfly").unwrap_or(false);
            self.creative = component.get_bool("instabuild").unwrap_or(false);
            self.allow_modify_world = component.get_bool("mayBuild").unwrap_or(true);
            self.fly_speed = component.get_float("flySpeed").unwrap_or(0.05);
            self.walk_speed = component.get_float("walkSpeed").unwrap_or(0.1);
        }
    }

    pub const fn set_for_gamemode(&mut self, gamemode: GameMode) {
        match gamemode {
            GameMode::Creative => {
                // self.flying = false; // Start not flying
                self.allow_flying = true;
                self.creative = true;
                self.invulnerable = true;
                self.allow_modify_world = true;
            }
            GameMode::Spectator => {
                self.flying = true;
                self.allow_flying = true;
                self.creative = false;
                self.invulnerable = true;
                self.allow_modify_world = false;
            }
            GameMode::Adventure => {
                self.flying = false;
                self.allow_flying = false;
                self.creative = false;
                self.invulnerable = false;
                self.allow_modify_world = false;
            }
            GameMode::Survival => {
                self.flying = false;
                self.allow_flying = false;
                self.creative = false;
                self.invulnerable = false;
                self.allow_modify_world = true;
            }
        }
    }
}

/// Represents the player's stored respawn point (bed/anchor/forced).
#[derive(Debug, Clone, PartialEq)]
pub struct RespawnPoint {
    pub dimension: Dimension,
    /// An empty path identifies the main world, and absent paths use the current world family.
    pub world_root: Option<PathBuf>,
    pub position: BlockPos,
    pub yaw: f32,
    pub force: bool,
}

impl RespawnPoint {
    fn new(world: &World, dimension: Dimension, position: BlockPos, yaw: f32, force: bool) -> Self {
        let world_root = world
            .server
            .upgrade()
            .map(|server| server.world_storage_key(world).to_path_buf());
        Self {
            dimension,
            world_root,
            position,
            yaw,
            force,
        }
    }
}

pub struct CalculatedRespawnPoint {
    /// The exact position to spawn at (centered in block).
    pub position: Vector3<f64>,
    /// The yaw rotation.
    pub yaw: f32,
    /// The pitch rotation.
    pub pitch: f32,
    /// The dimension to spawn in.
    pub dimension: Dimension,
}

/// Represents the player's chat mode settings.
#[derive(Debug, Clone)]
pub enum ChatMode {
    /// Chat is enabled for the player.
    Enabled,
    /// The player should only see chat messages from commands.
    CommandsOnly,
    /// All messages should be hidden.
    Hidden,
}

pub struct InvalidChatMode;

impl TryFrom<i32> for ChatMode {
    type Error = InvalidChatMode;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Enabled),
            1 => Ok(Self::CommandsOnly),
            2 => Ok(Self::Hidden),
            _ => Err(InvalidChatMode),
        }
    }
}

/// Player's current chat session
pub struct ChatSession {
    pub session_id: uuid::Uuid,
    pub expires_at: i64,
    pub public_key: Box<[u8]>,
    pub signature: Box<[u8]>,
    /// Next index in this key's signed message chain, including signed command arguments.
    pub messages_sent: i32,
    pub(crate) last_signed_at: i64,
    pub messages_received: i32,
    pub signature_cache: Vec<Box<[u8]>>,
}

impl Default for ChatSession {
    fn default() -> Self {
        Self::new(Uuid::nil(), 0, Box::new([]), Box::new([]))
    }
}

impl ChatSession {
    #[must_use]
    pub const fn new(
        session_id: Uuid,
        expires_at: i64,
        public_key: Box<[u8]>,
        key_signature: Box<[u8]>,
    ) -> Self {
        Self {
            session_id,
            expires_at,
            public_key,
            signature: key_signature,
            messages_sent: 0,
            last_signed_at: 0,
            messages_received: 0,
            signature_cache: Vec::new(),
        }
    }
}

#[derive(Clone, Default)]
pub struct LastSeen(Vec<Box<[u8]>>);

impl From<LastSeen> for Vec<Box<[u8]>> {
    fn from(seen: LastSeen) -> Self {
        seen.0
    }
}

impl AsRef<[Box<[u8]>]> for LastSeen {
    fn as_ref(&self) -> &[Box<[u8]>] {
        &self.0
    }
}

impl LastSeen {
    /// The sender's `last_seen` signatures are sent as ID's if the recipient has them in their cache.
    /// Otherwise, the full signature is sent. (ID:0 indicates full signature is being sent)
    pub fn indexed_for(&self, recipient: &Arc<Player>) -> Box<[PreviousMessage]> {
        recipient
            .signature_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pack_previous(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastSeenTrackedEntry {
    pub signature: Box<[u8]>,
    pub pending: bool,
}

impl LastSeenTrackedEntry {
    #[must_use]
    pub fn acknowledge(&self) -> Self {
        Self {
            signature: self.signature.clone(),
            pending: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LastSeenMessagesValidator {
    pub last_seen_count: usize,
    pub tracked_messages: VecDeque<Option<LastSeenTrackedEntry>>,
    pub last_pending_message: Option<Box<[u8]>>,
}

impl Default for LastSeenMessagesValidator {
    fn default() -> Self {
        Self::new(MAX_PREVIOUS_MESSAGES as usize)
    }
}

impl LastSeenMessagesValidator {
    #[must_use]
    pub fn new(last_seen_count: usize) -> Self {
        let mut tracked = VecDeque::with_capacity(last_seen_count);
        for _ in 0..last_seen_count {
            tracked.push_back(None);
        }
        Self {
            last_seen_count,
            tracked_messages: tracked,
            last_pending_message: None,
        }
    }

    pub fn add_pending(&mut self, signature: &[u8]) {
        if self.last_pending_message.as_deref() != Some(signature) {
            let sig_box: Box<[u8]> = signature.into();
            self.tracked_messages.push_back(Some(LastSeenTrackedEntry {
                signature: sig_box.clone(),
                pending: true,
            }));
            self.last_pending_message = Some(sig_box);
        }
    }

    #[must_use]
    pub fn tracked_messages_count(&self) -> usize {
        self.tracked_messages.len()
    }

    pub fn apply_offset(&mut self, offset: usize) -> Result<(), &'static str> {
        let max_offset = self
            .tracked_messages
            .len()
            .saturating_sub(self.last_seen_count);
        if offset <= max_offset {
            self.tracked_messages.drain(0..offset);
            Ok(())
        } else {
            Err("Advanced last seen window by more messages than expected")
        }
    }

    /// Read only the 20 acknowledged positions while verification runs on the compute pool.
    /// Newly delivered messages may append to the queue in that time.
    pub(crate) fn preview_update(
        &self,
        offset: usize,
        acknowledged: &[u8],
    ) -> Result<Vec<Box<[u8]>>, &'static str> {
        let end = offset
            .checked_add(self.last_seen_count)
            .ok_or("Invalid acknowledgement offset")?;
        if end > self.tracked_messages.len()
            || acknowledged.len() != self.last_seen_count.div_ceil(8)
            || !self.last_seen_count.is_multiple_of(8)
                && acknowledged
                    .last()
                    .is_some_and(|byte| byte >> (self.last_seen_count % 8) != 0)
        {
            return Err("Invalid acknowledgement window");
        }
        let mut entries = Vec::new();
        for (index, entry) in self.tracked_messages.range(offset..end).enumerate() {
            let selected = (acknowledged[index / 8] & (1 << (index % 8))) != 0;
            match (selected, entry) {
                (true, Some(message)) => entries.push(message.signature.clone()),
                (false, Some(message)) if !message.pending => {
                    return Err("Lost previous acknowledgement");
                }
                (true, None) => return Err("Acknowledged an unknown message"),
                _ => {}
            }
        }
        Ok(entries)
    }

    pub fn apply_update(
        &mut self,
        offset: usize,
        acknowledged: &[u8],
    ) -> Result<Vec<Box<[u8]>>, &'static str> {
        let entries = self.preview_update(offset, acknowledged)?;
        self.apply_offset(offset)?;
        for (index, slot) in self
            .tracked_messages
            .iter_mut()
            .take(self.last_seen_count)
            .enumerate()
        {
            if (acknowledged[index / 8] & (1 << (index % 8))) == 0 {
                *slot = None;
            } else if let Some(entry) = slot {
                entry.pending = false;
            }
        }
        Ok(entries)
    }
}

pub struct MessageCache {
    /// max 128 cached message signatures. Most recent FIRST.
    /// Server should (when possible) reference indexes in this (recipient's) cache instead of sending full signatures in last seen.
    /// Must be 1:1 with client's signature cache.
    full_cache: VecDeque<Box<[u8]>>,
    /// max 20 last seen messages by the sender. Most Recent LAST
    pub last_seen: LastSeen,
    pub last_seen_validator: LastSeenMessagesValidator,
}

impl Default for MessageCache {
    fn default() -> Self {
        Self {
            full_cache: VecDeque::with_capacity(MAX_CACHED_SIGNATURES as usize),
            last_seen: LastSeen::default(),
            last_seen_validator: LastSeenMessagesValidator::default(),
        }
    }
}

impl MessageCache {
    pub(crate) fn pack_previous(&self, previous: &[Box<[u8]>]) -> Box<[PreviousMessage]> {
        previous
            .iter()
            .map(|signature| {
                self.full_cache
                    .iter()
                    .position(|s| s == signature)
                    .map_or_else(
                        || PreviousMessage {
                            id: VarInt(0),
                            signature: Some(signature.clone()),
                        },
                        |index| PreviousMessage {
                            id: VarInt(1 + index as i32),
                            signature: None,
                        },
                    )
            })
            .collect()
    }

    /// Java inserts the new signature, then the signed history newest-first,
    /// then previously cached entries absent from this group, in their old order.
    pub(crate) fn record_signed(&mut self, signature: &[u8], previous: &[Box<[u8]>]) {
        self.full_cache
            .retain(|sig| sig.as_ref() != signature && !previous.contains(sig));
        for prior in previous {
            if self.full_cache.len() >= MAX_CACHED_SIGNATURES as usize {
                self.full_cache.pop_back();
            }
            self.full_cache.push_front(prior.clone());
        }
        self.add_seen_signature(signature);
        self.last_seen_validator.add_pending(signature);
    }

    /// Not used for caching seen messages. Only for non-indexed signatures from senders.
    pub fn cache_signatures(&mut self, signatures: &[Box<[u8]>]) {
        for sig in signatures.iter().rev() {
            if self.full_cache.contains(sig) {
                continue;
            }
            // If the cache is maxed, and someone sends a signature older than the oldest in cache, ignore it
            if self.full_cache.len() < MAX_CACHED_SIGNATURES as usize {
                self.full_cache.push_back(sig.clone()); // Recipient never saw this message so it must be older than the oldest in cache
            }
        }
    }

    /// Adds a seen signature to `last_seen` and `full_cache`.
    pub fn add_seen_signature(&mut self, signature: &[u8]) {
        if self.last_seen.0.len() >= MAX_PREVIOUS_MESSAGES as usize {
            self.last_seen.0.remove(0);
        }
        self.last_seen.0.push(signature.into());
        // This probably doesn't need to be a loop, but better safe than sorry
        while self.full_cache.len() >= MAX_CACHED_SIGNATURES as usize {
            self.full_cache.pop_back();
        }
        self.full_cache.push_front(signature.into()); // Since recipient saw this message it will be most recent in cache
    }
}

impl InventoryPlayer for Player {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn drop_item(&self, item: ItemStack, _retain_ownership: bool) {
        self.drop_item(item);
    }

    fn has_infinite_materials(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    fn is_creative(&self) -> bool {
        self.gamemode.load() == GameMode::Creative
    }

    fn is_spectator(&self) -> bool {
        self.gamemode.load() == GameMode::Spectator
    }

    fn retain_cursor_on_close(&self) -> bool {
        self.merchant_inputs.returning() || self.saving_disconnected_inventory()
    }

    fn experience_level(&self) -> i32 {
        self.get_experience_level()
    }

    fn add_experience_levels(&self, levels: i32) {
        self.add_experience_levels(levels);
    }

    fn enchantment_seed(&self) -> i32 {
        self.enchantment_seed.load(Ordering::Relaxed)
    }

    fn set_enchantment_seed(&self, seed: i32) {
        self.enchantment_seed.store(seed, Ordering::Relaxed);
    }

    fn get_inventory(&self) -> Arc<PlayerInventory> {
        self.inventory.clone()
    }

    #[allow(clippy::too_many_lines)]
    fn enqueue_inventory_packet(
        &self,
        packet: &CSetContainerContent,
        window_type: Option<WindowType>,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use sculith_protocol::bedrock::{
                    client::{
                        inventory_content::CInventoryContent, inventory_slot::CInventorySlot,
                    },
                    network_item::{ContainerName, FullContainerName, NetworkItemStackDescriptor},
                };
                use sculith_protocol::codec::var_uint::VarUInt;

                let window_id = packet.window_id.0 as u32;
                if window_id == 0 {
                    // Java's player screen also contains crafting, armor, and off-hand
                    // slots. Bedrock synchronizes main inventory (container 0), armor
                    // (container 120), and offhand (container 119) as separate containers.
                    let slots = self
                        .inventory
                        .main_inventory
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                        .map(|stack| bedrock.inventory_stack(stack))
                        .collect();
                    let inv_packet = CInventoryContent {
                        container_id: VarUInt(0),
                        slots,
                        full_container_name: FullContainerName {
                            container_name: ContainerName::Inventory,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&inv_packet) {
                        bedrock.try_enqueue_packet(data);
                    }

                    let armor_slots = if packet.slot_data.len() >= 9 {
                        packet.slot_data[5..9]
                            .iter()
                            .map(|stack| bedrock.inventory_stack(&stack.0))
                            .collect()
                    } else {
                        (0..4)
                            .map(|i| bedrock.inventory_stack(&self.inventory.get_slot(39 - i)))
                            .collect()
                    };
                    let armor_packet = CInventoryContent {
                        container_id: VarUInt(120),
                        slots: armor_slots,
                        full_container_name: FullContainerName {
                            container_name: ContainerName::Armor,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&armor_packet) {
                        bedrock.try_enqueue_packet(data);
                    }

                    let offhand_desc = if packet.slot_data.len() > 45 {
                        bedrock.inventory_stack(&packet.slot_data[45].0)
                    } else {
                        bedrock.inventory_stack(
                            &self.inventory.get_slot(PlayerInventory::OFF_HAND_SLOT),
                        )
                    };
                    let offhand_packet = CInventoryContent {
                        container_id: VarUInt(119),
                        slots: vec![offhand_desc],
                        full_container_name: FullContainerName {
                            container_name: ContainerName::Offhand,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&offhand_packet) {
                        bedrock.try_enqueue_packet(data);
                    }
                    // Armor and off-hand are their own containers on Bedrock
                    for slot in (5..=8).chain([45]) {
                        if let (Some(target), Some(stack)) = (
                            bedrock_inventory_slot(slot),
                            packet.slot_data.get(slot as usize),
                        ) {
                            send_bedrock_inventory_slot(bedrock, target, &stack.0);
                        }
                    }
                } else if matches!(
                    window_type,
                    Some(
                        WindowType::Generic9x1
                            | WindowType::Generic9x2
                            | WindowType::Generic9x3
                            | WindowType::Jukebox
                            | WindowType::Generic9x4
                            | WindowType::Generic9x5
                            | WindowType::Generic9x6
                            | WindowType::Generic3x3
                            | WindowType::Crafter3x3
                            | WindowType::Hopper
                            | WindowType::ShulkerBox
                    )
                ) {
                    // Java container screens append the player's 36 inventory slots to
                    // the container slots (`CrafterMenu` also appends 1 preview slot).
                    // Bedrock synchronizes those two inventories separately and addresses
                    // generic block containers as LevelEntity.
                    let trailing_slots = if window_type == Some(WindowType::Crafter3x3) {
                        PlayerInventory::MAIN_SIZE + 1
                    } else {
                        PlayerInventory::MAIN_SIZE
                    };
                    let container_slot_count =
                        packet.slot_data.len().saturating_sub(trailing_slots);
                    let slots = packet.slot_data[..container_slot_count]
                        .iter()
                        .map(|stack| bedrock.inventory_stack(&stack.0))
                        .collect();
                    let bedrock_packet = CInventoryContent {
                        container_id: VarUInt(window_id),
                        slots,
                        full_container_name: FullContainerName {
                            container_name: ContainerName::LevelEntity,
                            dynamic_id: None,
                        },
                        storage_item: NetworkItemStackDescriptor::default(),
                    };
                    if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                        bedrock.try_enqueue_packet(data);
                    }
                } else {
                    let container_slot_count = packet
                        .slot_data
                        .len()
                        .saturating_sub(PlayerInventory::MAIN_SIZE);
                    let mount_equip_slot = self.bedrock_mount_equip_slot(window_id);
                    for (slot_idx, stack) in
                        packet.slot_data[..container_slot_count].iter().enumerate()
                    {
                        let bedrock_slot = mount_equip_slot.map_or_else(
                            || bedrock_container_slot(window_type, slot_idx),
                            |equip_slot| bedrock_mount_slot(equip_slot, slot_idx),
                        );
                        if let Some((container_name, slot_id)) = bedrock_slot {
                            let bedrock_packet = CInventorySlot {
                                container_id: VarUInt(bedrock_slot_window(window_id, window_type)),
                                slot: VarUInt(u32::from(slot_id)),
                                full_container_name: Some(FullContainerName {
                                    container_name,
                                    dynamic_id: None,
                                }),
                                storage_item: None,
                                item: bedrock.inventory_stack(&stack.0),
                            };
                            if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                                bedrock.try_enqueue_packet(data);
                            }
                        }
                    }
                }
                send_bedrock_cursor_stack(bedrock, &packet.carried_item.0);
            }
        }
    }

    fn enqueue_slot_packet(
        &self,
        packet: &CSetContainerSlot,
        window_type: Option<WindowType>,
        total_slots: usize,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use sculith_protocol::bedrock::{
                    client::inventory_slot::CInventorySlot,
                    network_item::{ContainerName, FullContainerName},
                };
                use sculith_protocol::codec::var_uint::VarUInt;

                let window_id = packet.window_id;
                if window_id == 0 {
                    if let Some(target) = bedrock_inventory_slot(packet.slot) {
                        send_bedrock_inventory_slot(bedrock, target, &packet.slot_data.0);
                    }
                } else {
                    let slot_idx = packet.slot as usize;
                    let item_desc = bedrock.inventory_stack(&packet.slot_data.0);

                    let trailing_slots = if window_type == Some(WindowType::Crafter3x3) {
                        PlayerInventory::MAIN_SIZE + 1
                    } else {
                        PlayerInventory::MAIN_SIZE
                    };
                    let bedrock_info = if total_slots >= trailing_slots {
                        let container_slots = total_slots - trailing_slots;
                        if slot_idx < container_slots {
                            self.bedrock_mount_equip_slot(u32::from(window_id as u8))
                                .map_or_else(
                                    || bedrock_container_slot(window_type, slot_idx),
                                    |equip_slot| bedrock_mount_slot(equip_slot, slot_idx),
                                )
                                .map(|(container_name, slot_id)| {
                                    (
                                        bedrock_slot_window(window_id as u32, window_type),
                                        container_name,
                                        slot_id,
                                    )
                                })
                        } else {
                            let inv_slot = slot_idx - container_slots;
                            if inv_slot < 27 {
                                Some((0, ContainerName::Inventory, (inv_slot + 9) as u8))
                            } else if inv_slot < PlayerInventory::MAIN_SIZE {
                                Some((0, ContainerName::Inventory, (inv_slot - 27) as u8))
                            } else {
                                None
                            }
                        }
                    } else {
                        None
                    };

                    if let Some((container_id, container_name, slot_id)) = bedrock_info {
                        let bedrock_packet = CInventorySlot {
                            container_id: VarUInt(container_id),
                            slot: VarUInt(u32::from(slot_id)),
                            full_container_name: Some(FullContainerName {
                                container_name,
                                dynamic_id: None,
                            }),
                            storage_item: None,
                            item: item_desc,
                        };
                        if let Ok(data) = bedrock.serialize_packet(&bedrock_packet) {
                            bedrock.try_enqueue_packet(data);
                        }
                    }
                }
            }
        }
    }

    fn enqueue_cursor_packet(&self, packet: &CSetCursorItem) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                send_bedrock_cursor_stack(bedrock, &packet.stack.0);
            }
        }
    }

    fn enqueue_property_packet(
        &self,
        packet: &CSetContainerProperty,
        window_type: Option<WindowType>,
    ) {
        match self.client.as_ref() {
            ClientPlatform::Java(java) => {
                if let Ok(data) = java.serialize_packet(packet) {
                    java.try_enqueue_packet(data);
                }
            }
            ClientPlatform::Bedrock(bedrock) => {
                use sculith_protocol::bedrock::client::container_set_data::CContainerSetData;

                let container_id = packet.window_id.0 as u8;
                let value = i32::from(packet.value);
                match window_type {
                    Some(WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker) => {
                        let mapped = match packet.property {
                            0 => Some((CContainerSetData::FURNACE_LIT_TIME, value)),
                            1 => Some((CContainerSetData::FURNACE_LIT_DURATION, value)),
                            2 => {
                                let scaled = if matches!(
                                    window_type,
                                    Some(WindowType::BlastFurnace | WindowType::Smoker)
                                ) {
                                    value.saturating_mul(2)
                                } else {
                                    value
                                };
                                Some((CContainerSetData::FURNACE_TICK_COUNT, scaled))
                            }
                            _ => None,
                        };
                        if let Some((id, val)) = mapped {
                            let be_packet = CContainerSetData::new(container_id, id, val);
                            if let Ok(data) = bedrock.serialize_packet(&be_packet) {
                                bedrock.try_enqueue_packet(data);
                            }
                        }
                    }
                    Some(WindowType::BrewingStand) => match packet.property {
                        0 => {
                            let be_packet = CContainerSetData::new(
                                container_id,
                                CContainerSetData::BREWING_STAND_BREW_TIME,
                                value,
                            );
                            if let Ok(data) = bedrock.serialize_packet(&be_packet) {
                                bedrock.try_enqueue_packet(data);
                            }
                        }
                        1 => {
                            for (id, val) in [
                                (CContainerSetData::BREWING_STAND_FUEL_AMOUNT, value),
                                (CContainerSetData::BREWING_STAND_FUEL_TOTAL, 20),
                            ] {
                                let be_packet = CContainerSetData::new(container_id, id, val);
                                if let Ok(data) = bedrock.serialize_packet(&be_packet) {
                                    bedrock.try_enqueue_packet(data);
                                }
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }

    fn enqueue_slot_set_packet(&self, packet: &CSetPlayerInventory) {
        self.try_send_slot_set_packet(packet);
        self.sync_inventory_to_client();
    }

    fn enqueue_set_held_item_packet(&self, packet: &CSetSelectedSlot) {
        self.try_enqueue_packet_editioned(
            packet,
            &sculith_protocol::bedrock::client::CPlayerHotbar {
                selected_slot: sculith_protocol::codec::var_uint::VarUInt(packet.slot as u32),
                container_id: 0,
                should_select_slot: true,
            },
        );
    }

    fn enqueue_equipment_change(&self, slot: &EquipmentSlot, stack: &ItemStack) {
        self.living_entity
            .send_equipment_changes(&[(slot.clone(), stack.clone())]);

        if let Some(equippable) = stack.get_data_component::<EquippableImpl>() {
            self.world().play_sound_event(
                &equippable.equip_sound,
                SoundCategory::Players,
                &self.position(),
            );
        }
    }

    fn award_experience(&self, amount: i32) {
        debug!("Player::award_experience called with amount={amount}");
        if amount > 0 {
            debug!("Player: adding {amount} experience points");
            let player = self.world().get_player_by_uuid(self.gameprofile.id);
            if let Some(player) = player {
                player.add_experience_points(amount);
            }
        }
    }

    fn increment_stat(&self, category: StatisticCategory, stat_id: i32, amount: i32) {
        self.increment_stat(category, stat_id, amount);
    }

    fn play_block_sound(&self, sound: Sound, pitch: f32) {
        if let Some(pos) = self.open_container_pos.load() {
            self.world().play_sound_fine(
                sound,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
                1.0,
                pitch,
            );
        }
    }

    fn fire_prepare_item_enchant_event(
        &self,
        item: &ItemStack,
        level_requirements: &mut [i32; 3],
        enchantment_id: &mut [i32; 3],
        enchantment_level: &mut [i32; 3],
        bookshelf_count: i32,
    ) -> bool {
        let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return false;
        };
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };
        let mut event = PrepareItemEnchantEvent::new(
            player_arc,
            item.clone(),
            *level_requirements,
            *enchantment_id,
            *enchantment_level,
            bookshelf_count,
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return true;
        }
        *level_requirements = event.level_requirements;
        *enchantment_id = event.enchantment_id;
        *enchantment_level = event.enchantment_level;
        false
    }

    fn fire_enchant_item_event(
        &self,
        item: &ItemStack,
        option: i32,
        exp_level_cost: i32,
        enchantments_to_add: &mut Vec<(&'static sculith_data::Enchantment, i32)>,
    ) -> bool {
        let Some(player_arc) = self.world().get_player_by_uuid(self.gameprofile.id) else {
            return false;
        };
        let Some(server) = self.world().server.upgrade() else {
            return false;
        };
        let mut event = EnchantItemEvent::new(
            player_arc,
            item.clone(),
            option,
            exp_level_cost,
            enchantments_to_add.clone(),
        );
        server.plugin_manager.fire_blocking(&server, &mut event);
        if event.cancelled {
            return true;
        }
        *enchantments_to_add = event.enchantments_to_add;
        false
    }

    fn close_screen_handler(&self) {
        self.close_handled_screen();
    }

    fn use_anvil(&self) {
        if let Some(pos) = self.open_container_pos.load() {
            let world = self.world();
            let state = world.get_block_state(&pos);
            let block = sculith_data::Block::from_state_id(state.id);
            if block.has_tag(&sculith_data::tag::Block::MINECRAFT_ANVIL) {
                if !self.has_infinite_materials() && rand::random::<f32>() < 0.12 {
                    if let Some(new_state) =
                        crate::block::blocks::anvil::AnvilBlock::damage(state.id)
                    {
                        world.set_block_state(
                            &pos,
                            new_state,
                            sculith_world::world::BlockFlags::NOTIFY_ALL,
                        );
                        world.sync_world_event(
                            sculith_data::world::WorldEvent::SoundAnvilUsed,
                            pos,
                            0,
                        );
                    } else {
                        world.set_block_state(
                            &pos,
                            sculith_data::BlockStateId::AIR,
                            sculith_world::world::BlockFlags::NOTIFY_ALL,
                        );
                        world.sync_world_event(
                            sculith_data::world::WorldEvent::SoundAnvilBroken,
                            pos,
                            0,
                        );
                    }
                } else {
                    world.sync_world_event(sculith_data::world::WorldEvent::SoundAnvilUsed, pos, 0);
                }
            } else {
                world.sync_world_event(sculith_data::world::WorldEvent::SoundAnvilUsed, pos, 0);
            }
        }
    }

    fn use_grindstone(&self, xp_amount: i32) {
        if let Some(pos) = self.open_container_pos.load() {
            let world = self.world();
            if xp_amount > 0 {
                crate::entity::experience_orb::ExperienceOrbEntity::spawn(
                    &world,
                    pos.to_centered_f64(),
                    xp_amount as u32,
                );
            }
            world.sync_world_event(sculith_data::world::WorldEvent::SoundGrindstoneUsed, pos, 0);
        }
    }

    fn on_enchanted_item(&self, levels: i32) {
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::EnchantedItem {
                levels,
            },
        );
    }

    fn can_cook(
        &self,
        stack: &sculith_data::item_stack::ItemStack,
        kind: sculith_data::recipes::CookingRecipeKind,
    ) -> bool {
        use crate::block::entities::furnace_like_block_entity::CookingPlan;

        CookingPlan::select(&self.world(), &kind, stack).is_some()
    }

    fn on_recipe_crafted(&self, item: &sculith_data::item_stack::ItemStack) {
        let key = item.item.registry_key.to_string();
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::RecipeCrafted {
                recipe_id: format!("minecraft:{key}"),
            },
        );
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::RecipeUnlocked {
                recipe_id: format!("minecraft:{key}"),
            },
        );
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::InventoryChanged,
        );
    }

    fn on_brewed_potion(&self) {
        self.trigger_advancement(
            crate::entity::player::advancement::trigger::AdvancementTrigger::BrewedPotion,
        );
    }

    fn game_time(&self) -> i64 {
        self.world().get_world_age()
    }

    fn sync_container_world_event(&self, event: sculith_data::world::WorldEvent) {
        if let Some(pos) = self.open_container_pos.load() {
            self.world().sync_world_event(event, pos, 0);
        }
    }

    fn on_crafted_post_process(&self, stack: &mut sculith_data::item_stack::ItemStack) {
        if let Some(server) = self.world().server.upgrade() {
            crate::world::map::resolve_map_post_processing(stack, &server);
        }
    }

    fn map_state(&self, map_id: i32) -> Option<(bool, i8)> {
        let server = self.world().server.upgrade()?;
        let map = server.map_manager.get_map(map_id)?;
        let data = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((data.locked, data.scale))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PERSONAL_CRAFTING_INPUTS_TAG, bedrock_container_slot, bedrock_container_type,
        read_last_death_location, read_personal_crafting_inputs, read_root_vehicle,
        write_last_death_location, write_personal_crafting_inputs, write_root_vehicle,
    };
    use sculith_data::{Block, item::Item, item_stack::ItemStack, screen::WindowType};
    use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
    use sculith_protocol::bedrock::network_item::ContainerName;
    use sculith_util::math::{position::BlockPos, vector3::Vector3};
    use uuid::Uuid;

    #[test]
    fn shears_pay_once_on_instant_wire_breaks_but_not_fire() {
        let shears = ItemStack::new(1, &Item::SHEARS);
        let pick = ItemStack::new(1, &Item::IRON_PICKAXE);
        let cost = super::Player::mining_tool_damage;
        assert_eq!(cost(&shears, Block::TRIPWIRE.default_state), 1);
        assert_eq!(cost(&shears, Block::FIRE.default_state), 0);
        assert_eq!(cost(&shears, Block::SOUL_FIRE.default_state), 0);
        assert_eq!(cost(&pick, Block::TRIPWIRE.default_state), 0);
        assert_eq!(cost(&pick, Block::STONE.default_state), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dimension_and_spawn_hooks_can_read_chunk_readiness()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            net::bedrock::play_input_session,
            plugin::{BoxFuture, EventHandler, EventPriority, server::packet::PacketSentEvent},
            server::Server,
        };
        use sculith_data::bedrock_packet::{PLAY_STATUS, PLAYER_ACTION};
        use sculith_util::math::vector2::Vector2;
        use std::sync::{Arc, PoisonError, mpsc};

        struct Probe(mpsc::Sender<(i32, bool)>);
        impl EventHandler<PacketSentEvent> for Probe {
            fn handle_blocking<'a>(
                &'a self,
                _: &'a Arc<Server>,
                event: &'a mut PacketSentEvent,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    if matches!(event.packet_id, PLAYER_ACTION | PLAY_STATUS) {
                        // A blocking read here would deadlock a caller that retained the guard.
                        let ready = event
                            .player
                            .chunk_sender
                            .try_lock()
                            .is_ok_and(|state| state.missing_spawn_columns() == 0);
                        let _ = self.0.send((event.packet_id, ready));
                    }
                })
            }
        }

        let root = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&root).await;
        client.set_player(player.clone());
        let (observed, results) = mpsc::channel();
        server.plugin_manager.register::<PacketSentEvent, _>(
            Arc::new(Probe(observed)),
            EventPriority::Normal,
            true,
        );
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (x, z) in [(0, 0), (1, 0), (0, 1), (-1, 0), (0, -1)] {
                sender.mark_sent_out_of_band(Vector2::new(x, z));
            }
        }
        client.expect_dimension_ack();
        player.try_bedrock_spawn();
        player.try_bedrock_spawn();
        client.clear_player();
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        assert_eq!(
            results.try_iter().collect::<Vec<_>>(),
            [(PLAYER_ACTION, true), (PLAY_STATUS, true)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn personal_spawn_facing_reads_modern_and_legacy_saves()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{entity::EntityBase, net::bedrock::play_input_session};

        let directory = tempfile::tempdir()?;
        let (_server, world, player, _client) = play_input_session(&directory).await;
        for ((modern_yaw, legacy_angle, input_pitch), (yaw, normalized_yaw, pitch)) in [
            ((Some(-146.5), None, Some(-22.5)), (-146.5, -146.5, -22.5)),
            ((Some(81.5), Some(-73.5), Some(325.0)), (81.5, 81.5, 90.0)),
            ((None, Some(-73.5), None), (-73.5, -73.5, 0.0)),
            (
                (Some(f32::NAN), Some(45.5), Some(f32::NAN)),
                (45.5, 45.5, 0.0),
            ),
            ((None, None, None), (0.0, 0.0, 0.0)),
            ((None, Some(225.0), Some(-395.0)), (225.0, -135.0, -90.0)),
        ] {
            let mut point = NbtCompound::new();
            point.put_string("dimension", "minecraft:overworld".to_owned());
            point.put("pos", NbtTag::IntArray(vec![6, -60, 6]));
            point.put_bool("forced", true);
            if let Some(value) = modern_yaw {
                point.put_float("yaw", value);
            }
            if let Some(value) = legacy_angle {
                point.put_float("angle", value);
            }
            if let Some(value) = input_pitch {
                point.put_float("pitch", value);
            }
            let mut nbt = NbtCompound::new();
            nbt.put_compound("respawn", point);
            player.read_custom_nbt(&nbt);

            let mut saved = NbtCompound::new();
            player.write_custom_nbt(&mut saved);
            let respawn = saved
                .get_compound("respawn")
                .ok_or_else(|| std::io::Error::other("missing saved personal spawn"))?;
            assert_eq!(respawn.get_float("yaw"), Some(normalized_yaw));
            assert_eq!(respawn.get_float("pitch"), Some(pitch));
            assert_eq!(respawn.get_float("angle"), Some(yaw));
            assert_eq!(saved.get_float("SpawnAngle"), Some(yaw));
        }

        let mut legacy = NbtCompound::new();
        legacy.put_int("SpawnX", 6);
        legacy.put_int("SpawnY", -60);
        legacy.put_int("SpawnZ", 6);
        legacy.put_float("SpawnAngle", -62.0);
        player.read_custom_nbt(&legacy);
        let mut saved = NbtCompound::new();
        player.write_custom_nbt(&mut saved);
        assert_eq!(
            saved
                .get_compound("respawn")
                .map(|point| (point.get_float("yaw"), point.get_float("pitch"))),
            Some((Some(-62.0), Some(0.0)))
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn plugin_respawn_location_uses_the_saved_personal_spawn()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{entity::EntityBase, net::bedrock::play_input_session};

        let directory = tempfile::tempdir()?;
        let (_server, world, player, _client) = play_input_session(&directory).await;
        let command_spawn = BlockPos::new(1, -60, 2);
        let plugin_spawn = BlockPos::new(-6, -59, 6);

        assert_eq!(player.get_respawn_location(), None);
        assert!(player.set_respawn_point_in_world(&world, command_spawn, 0.0, 0.0, true));
        assert_eq!(player.get_respawn_location(), Some(command_spawn));

        assert!(player.set_respawn_point_in_world(&world, plugin_spawn, 0.0, -35.0, true));
        assert_eq!(player.saved_respawn().map(|(_, pitch)| pitch), Some(-35.0));
        player.set_respawn_location(plugin_spawn);
        player.set_respawn_location(BlockPos::new(30_000_000, -59, 6));
        player.set_respawn_location(BlockPos::new(-6, world.get_top_y(), 6));
        assert_eq!(player.get_respawn_location(), Some(plugin_spawn));

        let mut nbt = NbtCompound::new();
        player.write_custom_nbt(&mut nbt);
        let saved = nbt
            .get_compound("respawn")
            .ok_or_else(|| std::io::Error::other("missing saved personal spawn"))?;
        assert_eq!(saved.get_int_array("pos"), Some([-6, -59, 6].as_slice()));
        assert_eq!(saved.get_bool("forced"), Some(true));
        assert_eq!(saved.get_float("pitch"), Some(0.0));
        assert_eq!(
            saved.get_string("dimension"),
            Some(world.dimension.minecraft_name)
        );

        player.set_respawn_location(command_spawn);
        player.read_custom_nbt(&nbt);
        assert_eq!(player.get_respawn_location(), Some(plugin_spawn));

        assert!(player.set_respawn_point_in_world(&world, plugin_spawn, 10.0, 25.0, true));
        let previous = {
            let mut raw = player
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            raw.take()
        };
        assert!(player.saved_respawn().is_none());
        *player
            .respawn_point
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = previous;
        assert_eq!(player.saved_respawn().map(|(_, pitch)| pitch), Some(0.0));
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn death_drains_carried_and_equipped_items_without_duplicating_the_main_hand() {
        use sculith_data::data_component_impl::EquipmentSlot;
        use sculith_inventory::{
            build_equipment_slots, entity_equipment::EntityEquipment, inventory::Inventory,
            player::player_inventory::PlayerInventory,
        };
        use std::sync::{Arc, Mutex, PoisonError};

        let equipment = Arc::new(Mutex::new(EntityEquipment::new()));
        let inv = PlayerInventory::new(equipment.clone(), Arc::new(build_equipment_slots()));
        let selected = ItemStack::new(7, &Item::GOLD_INGOT);
        inv.set_slot(0, selected.clone());
        {
            let mut equipment = equipment.lock().unwrap_or_else(PoisonError::into_inner);
            equipment.put(&EquipmentSlot::MAIN_HAND, selected);
            equipment.put(&EquipmentSlot::HEAD, ItemStack::new(1, &Item::IRON_HELMET));
            equipment.put(&EquipmentSlot::OFF_HAND, ItemStack::new(1, &Item::SHIELD))
        };

        let drops = inv.take_death_stacks();
        assert_eq!(drops.len(), 3);
        for (item, count) in [
            (&Item::GOLD_INGOT, 7),
            (&Item::IRON_HELMET, 1),
            (&Item::SHIELD, 1),
        ] {
            assert_eq!(
                drops
                    .iter()
                    .filter(|stack| stack.item == item)
                    .map(|stack| stack.item_count)
                    .sum::<u8>(),
                count
            );
        }
        assert!(inv.is_empty());
        assert!(inv.take_death_stacks().is_empty());
    }

    #[test]
    fn personal_crafting_checkpoint_preserves_cells_and_reads_old_saves() {
        let inputs = [
            ItemStack::new(3, &Item::STONE),
            ItemStack::EMPTY.clone(),
            ItemStack::EMPTY.clone(),
            ItemStack::new(1, &Item::OAK_LOG),
        ];
        let mut nbt = NbtCompound::new();
        write_personal_crafting_inputs(&mut nbt, &inputs);
        let mut entries = nbt.get_list(PERSONAL_CRAFTING_INPUTS_TAG).unwrap().to_vec();
        assert_eq!(entries.len(), 2);
        let mut invalid = NbtCompound::new();
        invalid.put_byte("Slot", 4);
        ItemStack::new(64, &Item::STONE).write_item_stack(&mut invalid);
        entries.push(NbtTag::Compound(invalid));
        nbt.put(PERSONAL_CRAFTING_INPUTS_TAG, NbtTag::List(entries));

        let mut restored: [ItemStack; 4] = std::array::from_fn(|_| ItemStack::EMPTY.clone());
        read_personal_crafting_inputs(&nbt, &mut restored);
        assert!(
            restored
                .iter()
                .zip(&inputs)
                .all(|(got, old)| got.are_equal(old))
        );

        let mut legacy = NbtCompound::new();
        read_personal_crafting_inputs(&legacy, &mut restored);
        assert!(restored.iter().all(ItemStack::is_empty));
        write_personal_crafting_inputs(&mut legacy, &restored);
        assert!(legacy.get_list(PERSONAL_CRAFTING_INPUTS_TAG).is_none());
    }

    #[test]
    fn bedrock_container_types_and_slots_map_consistently() {
        assert_eq!(
            bedrock_container_type(Some(WindowType::Generic3x3), Some(&Block::DISPENSER)),
            6
        );
        assert_eq!(
            bedrock_container_type(Some(WindowType::Generic3x3), Some(&Block::DROPPER)),
            7
        );
        assert_eq!(bedrock_container_type(Some(WindowType::Merchant), None), 15);
        assert_eq!(bedrock_container_type(Some(WindowType::Beacon), None), 13);
        assert_eq!(super::bedrock_slot_window(7, Some(WindowType::Beacon)), 124);
        assert_eq!(
            bedrock_container_slot(Some(WindowType::Beacon), 0),
            Some((ContainerName::BeaconPayment, 27))
        );
        assert_eq!(
            bedrock_container_type(Some(WindowType::Crafter3x3), None),
            36
        );
        assert_eq!(
            bedrock_container_slot(Some(WindowType::Furnace), 0),
            Some((ContainerName::FurnaceIngredient, 0))
        );
        assert_eq!(
            bedrock_container_slot(Some(WindowType::BrewingStand), 3),
            Some((ContainerName::BrewingStandInput, 3))
        );
    }

    #[test]
    fn root_vehicle_uuid_round_trips_with_vanilla_shape() {
        let expected = Uuid::from_u128(0xFEDC_BA98_7654_3210_89AB_CDEF_0123_4567);
        let mut nbt = NbtCompound::new();

        write_root_vehicle(&mut nbt, expected);

        assert_eq!(read_root_vehicle(&nbt), Some(expected));
        assert!(
            nbt.get_compound("RootVehicle")
                .and_then(|root| root.get_int_array("Attach"))
                .is_some()
        );
    }

    #[test]
    fn root_vehicle_uuid_accepts_integer_lists() {
        let expected = Uuid::from_u128(0xFEDC_BA98_7654_3210_89AB_CDEF_0123_4567);
        let value = expected.as_u128();
        let mut root_vehicle = NbtCompound::new();
        root_vehicle.put(
            "Attach",
            NbtTag::List(vec![
                NbtTag::Int((value >> 96) as i32),
                NbtTag::Int((value >> 64) as i32),
                NbtTag::Int((value >> 32) as i32),
                NbtTag::Int(value as i32),
            ]),
        );
        let mut nbt = NbtCompound::new();
        nbt.put("RootVehicle", NbtTag::Compound(root_vehicle));

        assert_eq!(read_root_vehicle(&nbt), Some(expected));
    }

    #[tokio::test]
    async fn vehicle_restore_claims_only_the_saved_actor_once()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            entity::{EntityBase, r#type::from_type},
            net::bedrock::play_input_session,
        };
        use sculith_data::entity::EntityType;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, _client) = play_input_session(&directory).await;
        let uuid = Uuid::from_u128(1);
        let position = Vector3::new(8.0, 64.0, 8.0);
        let boat = from_type(&EntityType::OAK_BOAT, position, &world, uuid);
        let arrow = from_type(&EntityType::ARROW, position, &world, Uuid::from_u128(2));
        let mut saved = NbtCompound::new();
        write_root_vehicle(&mut saved, uuid);
        player.read_custom_nbt(&saved);

        assert!(!player.try_restore_vehicle(&arrow));
        assert!(player.waiting_for_vehicle(uuid));
        assert!(player.get_entity().get_vehicle().is_none());
        assert!(player.try_restore_vehicle(&boat));
        assert!(!player.waiting_for_vehicle(uuid));
        assert!(!player.try_restore_vehicle(&boat));
        assert_eq!(
            player
                .get_entity()
                .get_vehicle()
                .map(|vehicle| vehicle.get_entity().entity_uuid),
            Some(uuid)
        );
        assert_eq!(
            boat.get_entity()
                .passengers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn anti_spam_counter_decay_and_threshold() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let counter = AtomicU32::new(0);
        let message_cost = 20u32;
        let spam_threshold = 200u32;
        let decay_per_tick = 1u32;

        // 10 messages -> count = 200 (within threshold)
        for _ in 0..10 {
            counter.fetch_add(message_cost, Ordering::SeqCst);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 200);
        assert!(counter.load(Ordering::SeqCst) <= spam_threshold);

        // 11th message -> count = 220 (exceeds threshold)
        counter.fetch_add(message_cost, Ordering::SeqCst);
        assert_eq!(counter.load(Ordering::SeqCst), 220);
        assert!(counter.load(Ordering::SeqCst) > spam_threshold);

        // Simulate 25 ticks of decay
        for _ in 0..25 {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(decay_per_tick))
            });
        }
        assert_eq!(counter.load(Ordering::SeqCst), 195);
        assert!(counter.load(Ordering::SeqCst) <= spam_threshold);

        // Simulate decay down past 0 (saturating at 0)
        for _ in 0..250 {
            let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(decay_per_tick))
            });
        }
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn decode_skin_png_works() {
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 64, 64);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let data = vec![128u8; 64 * 64 * 4];
            writer.write_image_data(&data).unwrap();
        };

        let decoded = super::decode_skin_png(&png_bytes);
        assert!(decoded.is_some());
        let (width, height, rgba) = decoded.unwrap();
        assert_eq!(width, 64);
        assert_eq!(height, 64);
        assert_eq!(rgba.len(), 64 * 64 * 4);
        assert_eq!(rgba[0], 128);

        // Test invalid dimensions
        let mut invalid_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut invalid_bytes, 32, 32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let data = vec![0u8; 32 * 32 * 4];
            writer.write_image_data(&data).unwrap();
        };
        assert!(super::decode_skin_png(&invalid_bytes).is_none());
        assert!(super::decode_skin_png(&[]).is_none());
    }

    #[test]
    fn saved_world_storage_key_preserves_external_native_path() {
        let relative = super::PathBuf::from("worlds").join("arena");
        assert_eq!(
            super::encode_saved_world_root(&relative).as_deref(),
            Some("worlds/arena")
        );
        let external = if cfg!(windows) {
            r"\\?\C:\ExternalWorlds\arena"
        } else {
            "/external/worlds/arena"
        };
        let root = super::Path::new(external);
        assert!(root.is_absolute());
        assert_eq!(
            super::encode_saved_world_root(root).as_deref(),
            Some(external)
        );
    }

    #[test]
    fn last_death_location_round_trip() {
        let dimension = "minecraft:the_nether".to_string();
        let pos = BlockPos(Vector3::new(10, 64, -20));
        let mut nbt = NbtCompound::new();

        write_last_death_location(&mut nbt, &dimension, &pos);

        assert_eq!(read_last_death_location(&nbt), Some((dimension, pos)));
        let death = nbt.get_compound("LastDeathLocation").unwrap();
        assert_eq!(death.get_string("dimension"), Some("minecraft:the_nether"));
        assert_eq!(death.get_int_array("pos"), Some([10, 64, -20].as_slice()));
    }

    #[test]
    fn last_death_location_missing_returns_none() {
        let nbt = NbtCompound::new();
        assert_eq!(read_last_death_location(&nbt), None);
    }

    #[test]
    fn last_death_location_invalid_dimension_returns_none() {
        let pos = BlockPos(Vector3::new(10, 64, -20));
        let mut nbt = NbtCompound::new();

        write_last_death_location(&mut nbt, &"Not A Valid Dimension!".to_string(), &pos);

        assert_eq!(read_last_death_location(&nbt), None);
    }

    #[tokio::test]
    async fn player_pose_handles_open_crouch_swim_and_blocked()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use sculith_data::entity::EntityPose;

        use crate::entity::EntityBase;
        use crate::net::bedrock::play_input_session;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        world
            .level
            .loaded_chunks
            .entry(sculith_util::math::vector2::Vector2::new(0, 0))
            .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(0, 0));

        player.get_entity().set_pos(Vector3::new(4.5, 64.0, 4.5));
        player.update_player_pose();
        assert_eq!(player.get_entity().pose.load(), EntityPose::Standing);

        // Stone block at y = 66 leaves 1.55 blocks above y = 64.45 -> falls back to Crouching.
        world.set_block_state(
            &BlockPos::new(4, 66, 4),
            sculith_data::Block::STONE.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
        player.get_entity().set_pos(Vector3::new(4.5, 64.45, 4.5));
        player.update_player_pose();
        assert_eq!(player.get_entity().pose.load(), EntityPose::Crouching);

        // Shrink clearance to 1.0 block (stone at y = 65) -> falls back to Swimming.
        world.set_block_state(
            &BlockPos::new(4, 65, 4),
            sculith_data::Block::STONE.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
        player.get_entity().set_pos(Vector3::new(4.5, 64.0, 4.5));
        player.update_player_pose();
        assert_eq!(player.get_entity().pose.load(), EntityPose::Swimming);

        // Occupy swimming box with stone -> early return keeps previous pose untouched.
        world.set_block_state(
            &BlockPos::new(4, 64, 4),
            sculith_data::Block::STONE.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
        player.get_entity().set_pose(EntityPose::Standing);
        player.update_player_pose();
        assert_eq!(player.get_entity().pose.load(), EntityPose::Standing);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn supporting_block_pos_tie_breaks_across_chunk_border()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use sculith_util::math::vector2::Vector2;

        use crate::entity::EntityBase;
        use crate::net::bedrock::play_input_session;

        let directory = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&directory).await;
        for cx in [0, 1] {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(cx, 0))
                .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(cx, 0));
        }

        let left = BlockPos::new(15, 63, 4);
        let right = BlockPos::new(16, 63, 4);
        for pos in [left, right] {
            world.set_block_state(
                &pos,
                sculith_data::Block::STONE.default_state.id,
                sculith_world::world::BlockFlags::empty(),
            );
        }
        // Symmetrical straddle across chunk border x = 16.0 chooses smallest x (15 < 16).
        player.get_entity().set_pos(Vector3::new(16.0, 64.0, 4.5));
        assert_eq!(player.get_supporting_block_pos(), Some(left));

        // Moving slightly into chunk 1 picks x = 16.
        player.get_entity().set_pos(Vector3::new(16.1, 64.0, 4.5));
        assert_eq!(player.get_supporting_block_pos(), Some(right));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

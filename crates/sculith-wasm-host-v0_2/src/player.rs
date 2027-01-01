use super::{AccessorExt, in_active_context, run_blocking};
use crate::LockIgnorePoison;
use crate::RequireServer;

use crate::forms::FormsHostStateExt;
use sculith_protocol::bedrock::client::PackIdVersion;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use wasmtime::component::{Access, Accessor, HasSelf, Resource};

use crate::sculith::plugin::forms::Form;
use crate::sculith::plugin::java_dialogs::Dialog;
use crate::{
    events::{from_wasm_game_mode, from_wasm_position, to_wasm_game_mode, to_wasm_position},
    living_entity::from_wit_damage_type,
    sculith::{
        self,
        plugin::{
            damage_types::DamageType as WitDamageType,
            player::{InventoryEdit, InventoryEditStatus, Player, PlayerSkin, SkinParts},
            statistics::{
                CustomStatistic as WitCustomStatistic, StatisticCategory as WitStatisticCategory,
            },
            uuid::Uuid,
            world::World,
        },
    },
    uuid::UuidExt,
};
use sculith_core::plugin::api::gui::PluginScreenHandler;
use sculith_core::{
    entity::{
        EntityBase,
        player::{
            Player as CorePlayer, TitleMode,
            advancement::{AdvancementAward, PlayerAdvancement},
        },
    },
    net::DisconnectReason,
};
use sculith_inventory::player::player_inventory::PlayerInventory;
use sculith_protocol::Property;
use sculith_protocol::java::client::dialog::DialogNBT;
use sculith_util::permission::PermissionLvl;
use sculith_util::translation::Locale;
use sculith_wasm_host_common::state::PluginHostState;
use std::str::FromStr;

use sculith_protocol::bedrock::client::set_actor_data::{
    CSetActorData, MetadataValue, PropertySyncData, SyncedActorDataList, entity_data_key,
};
use sculith_protocol::codec::var_ulong::VarULong;
use sculith_util::version::{BedrockMinecraftVersion, JavaMinecraftVersion};

const fn from_wit_client_game_event(
    event: sculith::plugin::player::ClientGameEvent,
) -> sculith_protocol::java::client::play::GameEvent {
    use sculith::plugin::player::ClientGameEvent as W;
    use sculith_protocol::java::client::play::GameEvent as G;
    match event {
        W::NoRespawnBlockAvailable => G::NoRespawnBlockAvailable,
        W::BeginRaining => G::BeginRaining,
        W::EndRaining => G::EndRaining,
        W::ChangeGameMode => G::ChangeGameMode,
        W::WinGame => G::WinGame,
        W::DemoEvent => G::DemoEvent,
        W::ArrowHitPlayer => G::ArrowHitPlayer,
        W::RainLevelChange => G::RainLevelChange,
        W::ThunderLevelChange => G::ThunderLevelChange,
        W::PlayPufferfishStringSound => G::PlayPufferfishStringSound,
        W::PlayElderGuardianMobAppearance => G::PlayElderGuardianMobAppearance,
        W::EnabledRespawnScreen => G::EnabledRespawnScreen,
        W::LimitedCrafting => G::LimitedCrafting,
        W::StartWaitingChunks => G::StartWaitingChunks,
    }
}

pub(crate) fn from_wit_server_link(
    state: &mut PluginHostState,
    link: sculith::plugin::player::ServerLink,
) -> wasmtime::Result<(sculith_protocol::Label, String)> {
    use sculith::plugin::player::{KnownServerLink, ServerLinkLabel};
    let label = match link.label {
        ServerLinkLabel::Known(known) => {
            let link_type = match known {
                KnownServerLink::BugReport => sculith_protocol::LinkType::BugReport,
                KnownServerLink::CommunityGuidelines => {
                    sculith_protocol::LinkType::CommunityGuidelines
                }
                KnownServerLink::Support => sculith_protocol::LinkType::Support,
                KnownServerLink::Status => sculith_protocol::LinkType::Status,
                KnownServerLink::Feedback => sculith_protocol::LinkType::Feedback,
                KnownServerLink::Community => sculith_protocol::LinkType::Community,
                KnownServerLink::Website => sculith_protocol::LinkType::Website,
                KnownServerLink::Forums => sculith_protocol::LinkType::Forums,
                KnownServerLink::News => sculith_protocol::LinkType::News,
                KnownServerLink::Announcements => sculith_protocol::LinkType::Announcements,
            };
            sculith_protocol::Label::BuiltIn(link_type)
        }
        ServerLinkLabel::Custom(text) => {
            let text_res = state.take(text)?;
            sculith_protocol::Label::TextComponent(Box::new(text_res))
        }
    };
    Ok((label, link.url))
}

pub(crate) const fn to_wasm_java_version(
    version: JavaMinecraftVersion,
) -> sculith::plugin::player::JavaMinecraftVersion {
    match version {
        JavaMinecraftVersion::V_1_7_2 => sculith::plugin::player::JavaMinecraftVersion::V172,
        JavaMinecraftVersion::V_1_7_6 => sculith::plugin::player::JavaMinecraftVersion::V176,
        JavaMinecraftVersion::V_1_8 => sculith::plugin::player::JavaMinecraftVersion::V18,
        JavaMinecraftVersion::V_1_9 => sculith::plugin::player::JavaMinecraftVersion::V19,
        JavaMinecraftVersion::V_1_9_1 => sculith::plugin::player::JavaMinecraftVersion::V191,
        JavaMinecraftVersion::V_1_9_2 => sculith::plugin::player::JavaMinecraftVersion::V192,
        JavaMinecraftVersion::V_1_9_3 => sculith::plugin::player::JavaMinecraftVersion::V193,
        JavaMinecraftVersion::V_1_10 => sculith::plugin::player::JavaMinecraftVersion::V110,
        JavaMinecraftVersion::V_1_11 => sculith::plugin::player::JavaMinecraftVersion::V111,
        JavaMinecraftVersion::V_1_11_1 => sculith::plugin::player::JavaMinecraftVersion::V1111,
        JavaMinecraftVersion::V_1_12 => sculith::plugin::player::JavaMinecraftVersion::V112,
        JavaMinecraftVersion::V_1_12_1 => sculith::plugin::player::JavaMinecraftVersion::V1121,
        JavaMinecraftVersion::V_1_12_2 => sculith::plugin::player::JavaMinecraftVersion::V1122,
        JavaMinecraftVersion::V_1_13 => sculith::plugin::player::JavaMinecraftVersion::V113,
        JavaMinecraftVersion::V_1_13_1 => sculith::plugin::player::JavaMinecraftVersion::V1131,
        JavaMinecraftVersion::V_1_13_2 => sculith::plugin::player::JavaMinecraftVersion::V1132,
        JavaMinecraftVersion::V_1_14 => sculith::plugin::player::JavaMinecraftVersion::V114,
        JavaMinecraftVersion::V_1_14_1 => sculith::plugin::player::JavaMinecraftVersion::V1141,
        JavaMinecraftVersion::V_1_14_2 => sculith::plugin::player::JavaMinecraftVersion::V1142,
        JavaMinecraftVersion::V_1_14_3 => sculith::plugin::player::JavaMinecraftVersion::V1143,
        JavaMinecraftVersion::V_1_14_4 => sculith::plugin::player::JavaMinecraftVersion::V1144,
        JavaMinecraftVersion::V_1_15 => sculith::plugin::player::JavaMinecraftVersion::V115,
        JavaMinecraftVersion::V_1_15_1 => sculith::plugin::player::JavaMinecraftVersion::V1151,
        JavaMinecraftVersion::V_1_15_2 => sculith::plugin::player::JavaMinecraftVersion::V1152,
        JavaMinecraftVersion::V_1_16 => sculith::plugin::player::JavaMinecraftVersion::V116,
        JavaMinecraftVersion::V_1_16_1 => sculith::plugin::player::JavaMinecraftVersion::V1161,
        JavaMinecraftVersion::V_1_16_2 => sculith::plugin::player::JavaMinecraftVersion::V1162,
        JavaMinecraftVersion::V_1_16_3 => sculith::plugin::player::JavaMinecraftVersion::V1163,
        JavaMinecraftVersion::V_1_16_4 => sculith::plugin::player::JavaMinecraftVersion::V1164,
        JavaMinecraftVersion::V_1_17 => sculith::plugin::player::JavaMinecraftVersion::V117,
        JavaMinecraftVersion::V_1_17_1 => sculith::plugin::player::JavaMinecraftVersion::V1171,
        JavaMinecraftVersion::V_1_18 => sculith::plugin::player::JavaMinecraftVersion::V118,
        JavaMinecraftVersion::V_1_18_2 => sculith::plugin::player::JavaMinecraftVersion::V1182,
        JavaMinecraftVersion::V_1_19 => sculith::plugin::player::JavaMinecraftVersion::V119,
        JavaMinecraftVersion::V_1_19_1 => sculith::plugin::player::JavaMinecraftVersion::V1191,
        JavaMinecraftVersion::V_1_19_3 => sculith::plugin::player::JavaMinecraftVersion::V1193,
        JavaMinecraftVersion::V_1_19_4 => sculith::plugin::player::JavaMinecraftVersion::V1194,
        JavaMinecraftVersion::V_1_20 => sculith::plugin::player::JavaMinecraftVersion::V120,
        JavaMinecraftVersion::V_1_20_2 => sculith::plugin::player::JavaMinecraftVersion::V1202,
        JavaMinecraftVersion::V_1_20_3 => sculith::plugin::player::JavaMinecraftVersion::V1203,
        JavaMinecraftVersion::V_1_20_5 => sculith::plugin::player::JavaMinecraftVersion::V1205,
        JavaMinecraftVersion::V_1_21 => sculith::plugin::player::JavaMinecraftVersion::V121,
        JavaMinecraftVersion::V_1_21_2 => sculith::plugin::player::JavaMinecraftVersion::V1212,
        JavaMinecraftVersion::V_1_21_4 => sculith::plugin::player::JavaMinecraftVersion::V1214,
        JavaMinecraftVersion::V_1_21_5 => sculith::plugin::player::JavaMinecraftVersion::V1215,
        JavaMinecraftVersion::V_1_21_6 => sculith::plugin::player::JavaMinecraftVersion::V1216,
        JavaMinecraftVersion::V_1_21_7 => sculith::plugin::player::JavaMinecraftVersion::V1217,
        JavaMinecraftVersion::V_1_21_9 => sculith::plugin::player::JavaMinecraftVersion::V1219,
        JavaMinecraftVersion::V_1_21_11 => sculith::plugin::player::JavaMinecraftVersion::V12111,
        JavaMinecraftVersion::V_26_1 => sculith::plugin::player::JavaMinecraftVersion::V261,
        JavaMinecraftVersion::V_26_2 => sculith::plugin::player::JavaMinecraftVersion::V262,
        JavaMinecraftVersion::V_26_3 => sculith::plugin::player::JavaMinecraftVersion::V263,
        // Published WIT enums are closed. Keep existing components loadable.
        JavaMinecraftVersion::V_26_4
        | JavaMinecraftVersion::V_26_4_1
        | JavaMinecraftVersion::Unknown => sculith::plugin::player::JavaMinecraftVersion::Unknown,
    }
}

pub(crate) const fn from_wasm_java_version(
    version: sculith::plugin::player::JavaMinecraftVersion,
) -> JavaMinecraftVersion {
    match version {
        sculith::plugin::player::JavaMinecraftVersion::V172 => JavaMinecraftVersion::V_1_7_2,
        sculith::plugin::player::JavaMinecraftVersion::V176 => JavaMinecraftVersion::V_1_7_6,
        sculith::plugin::player::JavaMinecraftVersion::V18 => JavaMinecraftVersion::V_1_8,
        sculith::plugin::player::JavaMinecraftVersion::V19 => JavaMinecraftVersion::V_1_9,
        sculith::plugin::player::JavaMinecraftVersion::V191 => JavaMinecraftVersion::V_1_9_1,
        sculith::plugin::player::JavaMinecraftVersion::V192 => JavaMinecraftVersion::V_1_9_2,
        sculith::plugin::player::JavaMinecraftVersion::V193 => JavaMinecraftVersion::V_1_9_3,
        sculith::plugin::player::JavaMinecraftVersion::V110 => JavaMinecraftVersion::V_1_10,
        sculith::plugin::player::JavaMinecraftVersion::V111 => JavaMinecraftVersion::V_1_11,
        sculith::plugin::player::JavaMinecraftVersion::V1111 => JavaMinecraftVersion::V_1_11_1,
        sculith::plugin::player::JavaMinecraftVersion::V112 => JavaMinecraftVersion::V_1_12,
        sculith::plugin::player::JavaMinecraftVersion::V1121 => JavaMinecraftVersion::V_1_12_1,
        sculith::plugin::player::JavaMinecraftVersion::V1122 => JavaMinecraftVersion::V_1_12_2,
        sculith::plugin::player::JavaMinecraftVersion::V113 => JavaMinecraftVersion::V_1_13,
        sculith::plugin::player::JavaMinecraftVersion::V1131 => JavaMinecraftVersion::V_1_13_1,
        sculith::plugin::player::JavaMinecraftVersion::V1132 => JavaMinecraftVersion::V_1_13_2,
        sculith::plugin::player::JavaMinecraftVersion::V114 => JavaMinecraftVersion::V_1_14,
        sculith::plugin::player::JavaMinecraftVersion::V1141 => JavaMinecraftVersion::V_1_14_1,
        sculith::plugin::player::JavaMinecraftVersion::V1142 => JavaMinecraftVersion::V_1_14_2,
        sculith::plugin::player::JavaMinecraftVersion::V1143 => JavaMinecraftVersion::V_1_14_3,
        sculith::plugin::player::JavaMinecraftVersion::V1144 => JavaMinecraftVersion::V_1_14_4,
        sculith::plugin::player::JavaMinecraftVersion::V115 => JavaMinecraftVersion::V_1_15,
        sculith::plugin::player::JavaMinecraftVersion::V1151 => JavaMinecraftVersion::V_1_15_1,
        sculith::plugin::player::JavaMinecraftVersion::V1152 => JavaMinecraftVersion::V_1_15_2,
        sculith::plugin::player::JavaMinecraftVersion::V116 => JavaMinecraftVersion::V_1_16,
        sculith::plugin::player::JavaMinecraftVersion::V1161 => JavaMinecraftVersion::V_1_16_1,
        sculith::plugin::player::JavaMinecraftVersion::V1162 => JavaMinecraftVersion::V_1_16_2,
        sculith::plugin::player::JavaMinecraftVersion::V1163 => JavaMinecraftVersion::V_1_16_3,
        sculith::plugin::player::JavaMinecraftVersion::V1164 => JavaMinecraftVersion::V_1_16_4,
        sculith::plugin::player::JavaMinecraftVersion::V117 => JavaMinecraftVersion::V_1_17,
        sculith::plugin::player::JavaMinecraftVersion::V1171 => JavaMinecraftVersion::V_1_17_1,
        sculith::plugin::player::JavaMinecraftVersion::V118 => JavaMinecraftVersion::V_1_18,
        sculith::plugin::player::JavaMinecraftVersion::V1182 => JavaMinecraftVersion::V_1_18_2,
        sculith::plugin::player::JavaMinecraftVersion::V119 => JavaMinecraftVersion::V_1_19,
        sculith::plugin::player::JavaMinecraftVersion::V1191 => JavaMinecraftVersion::V_1_19_1,
        sculith::plugin::player::JavaMinecraftVersion::V1193 => JavaMinecraftVersion::V_1_19_3,
        sculith::plugin::player::JavaMinecraftVersion::V1194 => JavaMinecraftVersion::V_1_19_4,
        sculith::plugin::player::JavaMinecraftVersion::V120 => JavaMinecraftVersion::V_1_20,
        sculith::plugin::player::JavaMinecraftVersion::V1202 => JavaMinecraftVersion::V_1_20_2,
        sculith::plugin::player::JavaMinecraftVersion::V1203 => JavaMinecraftVersion::V_1_20_3,
        sculith::plugin::player::JavaMinecraftVersion::V1205 => JavaMinecraftVersion::V_1_20_5,
        sculith::plugin::player::JavaMinecraftVersion::V121 => JavaMinecraftVersion::V_1_21,
        sculith::plugin::player::JavaMinecraftVersion::V1212 => JavaMinecraftVersion::V_1_21_2,
        sculith::plugin::player::JavaMinecraftVersion::V1214 => JavaMinecraftVersion::V_1_21_4,
        sculith::plugin::player::JavaMinecraftVersion::V1215 => JavaMinecraftVersion::V_1_21_5,
        sculith::plugin::player::JavaMinecraftVersion::V1216 => JavaMinecraftVersion::V_1_21_6,
        sculith::plugin::player::JavaMinecraftVersion::V1217 => JavaMinecraftVersion::V_1_21_7,
        sculith::plugin::player::JavaMinecraftVersion::V1219 => JavaMinecraftVersion::V_1_21_9,
        sculith::plugin::player::JavaMinecraftVersion::V12111 => JavaMinecraftVersion::V_1_21_11,
        sculith::plugin::player::JavaMinecraftVersion::V261 => JavaMinecraftVersion::V_26_1,
        sculith::plugin::player::JavaMinecraftVersion::V262 => JavaMinecraftVersion::V_26_2,
        sculith::plugin::player::JavaMinecraftVersion::V263 => JavaMinecraftVersion::V_26_3,
        sculith::plugin::player::JavaMinecraftVersion::Unknown => JavaMinecraftVersion::Unknown,
    }
}

pub(crate) const fn to_wasm_bedrock_version(
    version: BedrockMinecraftVersion,
) -> sculith::plugin::player::BedrockMinecraftVersion {
    match version {
        BedrockMinecraftVersion::V_1_21 => sculith::plugin::player::BedrockMinecraftVersion::V121,
        BedrockMinecraftVersion::V_1_26_51 => {
            sculith::plugin::player::BedrockMinecraftVersion::V12651
        }
        BedrockMinecraftVersion::V_1_26_60 => {
            sculith::plugin::player::BedrockMinecraftVersion::V12660
        }
        // Keep v0.2's enum stable. The negotiated ID is available via get-protocol-version.
        BedrockMinecraftVersion::V_1_26_70 | BedrockMinecraftVersion::Unknown => {
            sculith::plugin::player::BedrockMinecraftVersion::Unknown
        }
    }
}

const fn to_wasm_chat_mode(
    mode: &sculith_core::entity::player::ChatMode,
) -> sculith::plugin::player::ChatMode {
    match mode {
        sculith_core::entity::player::ChatMode::Enabled => {
            sculith::plugin::player::ChatMode::Enabled
        }
        sculith_core::entity::player::ChatMode::CommandsOnly => {
            sculith::plugin::player::ChatMode::CommandsOnly
        }
        sculith_core::entity::player::ChatMode::Hidden => sculith::plugin::player::ChatMode::Hidden,
    }
}

#[must_use]
pub const fn to_wit_statistic_category(
    category: sculith_data::statistic::StatisticCategory,
) -> WitStatisticCategory {
    match category {
        sculith_data::statistic::StatisticCategory::Mined => WitStatisticCategory::Mined,
        sculith_data::statistic::StatisticCategory::Crafted => WitStatisticCategory::Crafted,
        sculith_data::statistic::StatisticCategory::Used => WitStatisticCategory::Used,
        sculith_data::statistic::StatisticCategory::Broken => WitStatisticCategory::Broken,
        sculith_data::statistic::StatisticCategory::PickedUp => WitStatisticCategory::PickedUp,
        sculith_data::statistic::StatisticCategory::Dropped => WitStatisticCategory::Dropped,
        sculith_data::statistic::StatisticCategory::Killed => WitStatisticCategory::Killed,
        sculith_data::statistic::StatisticCategory::KilledBy => WitStatisticCategory::KilledBy,
        sculith_data::statistic::StatisticCategory::Custom => WitStatisticCategory::Custom,
    }
}

#[must_use]
pub const fn from_wit_statistic_category(
    wit: WitStatisticCategory,
) -> sculith_data::statistic::StatisticCategory {
    match wit {
        WitStatisticCategory::Mined => sculith_data::statistic::StatisticCategory::Mined,
        WitStatisticCategory::Crafted => sculith_data::statistic::StatisticCategory::Crafted,
        WitStatisticCategory::Used => sculith_data::statistic::StatisticCategory::Used,
        WitStatisticCategory::Broken => sculith_data::statistic::StatisticCategory::Broken,
        WitStatisticCategory::PickedUp => sculith_data::statistic::StatisticCategory::PickedUp,
        WitStatisticCategory::Dropped => sculith_data::statistic::StatisticCategory::Dropped,
        WitStatisticCategory::Killed => sculith_data::statistic::StatisticCategory::Killed,
        WitStatisticCategory::KilledBy => sculith_data::statistic::StatisticCategory::KilledBy,
        WitStatisticCategory::Custom => sculith_data::statistic::StatisticCategory::Custom,
    }
}

#[must_use]
pub const fn to_wit_custom_statistic(
    stat: sculith_data::statistic::CustomStatistic,
) -> WitCustomStatistic {
    // SAFETY: WitCustomStatistic is generated in the same numerical order as CustomStatistic
    unsafe { std::mem::transmute(stat as u8) }
}

#[must_use]
pub fn from_wit_custom_statistic(
    wit: WitCustomStatistic,
) -> sculith_data::statistic::CustomStatistic {
    sculith_data::statistic::CustomStatistic::from_i32(wit as i32)
        .unwrap_or(sculith_data::statistic::CustomStatistic::PlayTime)
}

const fn to_wasm_bedrock_device_os(os: i32) -> sculith::plugin::player::BedrockDeviceOs {
    match os {
        1 => sculith::plugin::player::BedrockDeviceOs::Android,
        2 => sculith::plugin::player::BedrockDeviceOs::Ios,
        3 => sculith::plugin::player::BedrockDeviceOs::Osx,
        4 => sculith::plugin::player::BedrockDeviceOs::Amazon,
        5 => sculith::plugin::player::BedrockDeviceOs::GearVr,
        6 => sculith::plugin::player::BedrockDeviceOs::HoloLens,
        7 => sculith::plugin::player::BedrockDeviceOs::Windows10,
        8 => sculith::plugin::player::BedrockDeviceOs::Win32,
        9 => sculith::plugin::player::BedrockDeviceOs::Dedicated,
        10 => sculith::plugin::player::BedrockDeviceOs::TvOs,
        11 => sculith::plugin::player::BedrockDeviceOs::Playstation,
        12 => sculith::plugin::player::BedrockDeviceOs::Nintendo,
        13 => sculith::plugin::player::BedrockDeviceOs::Xbox,
        14 => sculith::plugin::player::BedrockDeviceOs::WindowsPhone,
        15 => sculith::plugin::player::BedrockDeviceOs::Linux,
        _ => sculith::plugin::player::BedrockDeviceOs::Unknown,
    }
}

const fn to_wasm_bedrock_input_mode(mode: i32) -> sculith::plugin::player::BedrockInputMode {
    match mode {
        1 => sculith::plugin::player::BedrockInputMode::Mouse,
        2 => sculith::plugin::player::BedrockInputMode::Touch,
        3 => sculith::plugin::player::BedrockInputMode::GamePad,
        4 => sculith::plugin::player::BedrockInputMode::MotionController,
        _ => sculith::plugin::player::BedrockInputMode::Unknown,
    }
}

const fn to_wasm_bedrock_ui_profile(profile: i32) -> sculith::plugin::player::BedrockUiProfile {
    match profile {
        0 => sculith::plugin::player::BedrockUiProfile::Classic,
        1 => sculith::plugin::player::BedrockUiProfile::Pocket,
        _ => sculith::plugin::player::BedrockUiProfile::Unknown,
    }
}

const fn to_wasm_bedrock_graphics_mode(mode: i32) -> sculith::plugin::player::BedrockGraphicsMode {
    match mode {
        0 => sculith::plugin::player::BedrockGraphicsMode::Simple,
        1 => sculith::plugin::player::BedrockGraphicsMode::Fancy,
        2 => sculith::plugin::player::BedrockGraphicsMode::RayTraced,
        _ => sculith::plugin::player::BedrockGraphicsMode::Unknown,
    }
}

const fn from_wasm_bedrock_ability(
    ability: sculith::plugin::player::BedrockAbility,
) -> sculith_protocol::bedrock::client::update_abilities::Ability {
    match ability {
        sculith::plugin::player::BedrockAbility::Build => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Build
        }
        sculith::plugin::player::BedrockAbility::Mine => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Mine
        }
        sculith::plugin::player::BedrockAbility::DoorsAndSwitches => {
            sculith_protocol::bedrock::client::update_abilities::Ability::DoorsAndSwitches
        }
        sculith::plugin::player::BedrockAbility::OpenContainers => {
            sculith_protocol::bedrock::client::update_abilities::Ability::OpenContainers
        }
        sculith::plugin::player::BedrockAbility::AttackPlayers => {
            sculith_protocol::bedrock::client::update_abilities::Ability::AttackPlayers
        }
        sculith::plugin::player::BedrockAbility::AttackMobs => {
            sculith_protocol::bedrock::client::update_abilities::Ability::AttackMobs
        }
        sculith::plugin::player::BedrockAbility::OperatorCommands => {
            sculith_protocol::bedrock::client::update_abilities::Ability::OperatorCommands
        }
        sculith::plugin::player::BedrockAbility::Teleport => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Teleport
        }
        sculith::plugin::player::BedrockAbility::Invulnerable => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Invulnerable
        }
        sculith::plugin::player::BedrockAbility::Flying => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Flying
        }
        sculith::plugin::player::BedrockAbility::MayFly => {
            sculith_protocol::bedrock::client::update_abilities::Ability::MayFly
        }
        sculith::plugin::player::BedrockAbility::Instabuild => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Instabuild
        }
        sculith::plugin::player::BedrockAbility::Lightning => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Lightning
        }
        sculith::plugin::player::BedrockAbility::FlySpeed => {
            sculith_protocol::bedrock::client::update_abilities::Ability::FlySpeed
        }
        sculith::plugin::player::BedrockAbility::WalkSpeed => {
            sculith_protocol::bedrock::client::update_abilities::Ability::WalkSpeed
        }
        sculith::plugin::player::BedrockAbility::Muted => {
            sculith_protocol::bedrock::client::update_abilities::Ability::Muted
        }
        sculith::plugin::player::BedrockAbility::WorldBuilder => {
            sculith_protocol::bedrock::client::update_abilities::Ability::WorldBuilder
        }
        sculith::plugin::player::BedrockAbility::NoClip => {
            sculith_protocol::bedrock::client::update_abilities::Ability::NoClip
        }
        sculith::plugin::player::BedrockAbility::PrivilegedBuilder => {
            sculith_protocol::bedrock::client::update_abilities::Ability::PrivilegedBuilder
        }
        sculith::plugin::player::BedrockAbility::VerticalFlySpeed => {
            sculith_protocol::bedrock::client::update_abilities::Ability::VerticalFlySpeed
        }
    }
}

#[allow(clippy::too_many_lines)]
const fn from_wasm_bedrock_status_flag(flag: sculith::plugin::player::BedrockStatusFlag) -> u32 {
    use sculith_protocol::bedrock::client::set_actor_data::entity_data_flag;
    match flag {
        sculith::plugin::player::BedrockStatusFlag::OnFire => entity_data_flag::ON_FIRE,
        sculith::plugin::player::BedrockStatusFlag::Sneaking => entity_data_flag::SNEAKING,
        sculith::plugin::player::BedrockStatusFlag::Riding => entity_data_flag::RIDING,
        sculith::plugin::player::BedrockStatusFlag::Sprinting => entity_data_flag::SPRINTING,
        sculith::plugin::player::BedrockStatusFlag::UsingItem => entity_data_flag::USING_ITEM,
        sculith::plugin::player::BedrockStatusFlag::Invisible => entity_data_flag::INVISIBLE,
        sculith::plugin::player::BedrockStatusFlag::Tempted => entity_data_flag::TEMPTED,
        sculith::plugin::player::BedrockStatusFlag::InLove => entity_data_flag::IN_LOVE,
        sculith::plugin::player::BedrockStatusFlag::Saddled => entity_data_flag::SADDLED,
        sculith::plugin::player::BedrockStatusFlag::Powered => entity_data_flag::POWERED,
        sculith::plugin::player::BedrockStatusFlag::Ignited => entity_data_flag::IGNITED,
        sculith::plugin::player::BedrockStatusFlag::Baby => entity_data_flag::BABY,
        sculith::plugin::player::BedrockStatusFlag::Converting => entity_data_flag::CONVERTING,
        sculith::plugin::player::BedrockStatusFlag::Critical => entity_data_flag::CRITICAL,
        sculith::plugin::player::BedrockStatusFlag::ShowName => entity_data_flag::SHOW_NAME,
        sculith::plugin::player::BedrockStatusFlag::AlwaysShowName => {
            entity_data_flag::ALWAYS_SHOW_NAME
        }
        sculith::plugin::player::BedrockStatusFlag::NoAi => entity_data_flag::NO_AI,
        sculith::plugin::player::BedrockStatusFlag::Silent => entity_data_flag::SILENT,
        sculith::plugin::player::BedrockStatusFlag::WallClimbing => entity_data_flag::WALL_CLIMBING,
        sculith::plugin::player::BedrockStatusFlag::Climb => entity_data_flag::CLIMB,
        sculith::plugin::player::BedrockStatusFlag::Swim => entity_data_flag::SWIM,
        sculith::plugin::player::BedrockStatusFlag::Fly => entity_data_flag::FLY,
        sculith::plugin::player::BedrockStatusFlag::Walk => entity_data_flag::WALK,
        sculith::plugin::player::BedrockStatusFlag::Resting => entity_data_flag::RESTING,
        sculith::plugin::player::BedrockStatusFlag::Sitting => entity_data_flag::SITTING,
        sculith::plugin::player::BedrockStatusFlag::Angry => entity_data_flag::ANGRY,
        sculith::plugin::player::BedrockStatusFlag::Interested => entity_data_flag::INTERESTED,
        sculith::plugin::player::BedrockStatusFlag::Charged => entity_data_flag::CHARGED,
        sculith::plugin::player::BedrockStatusFlag::Tamed => entity_data_flag::TAMED,
        sculith::plugin::player::BedrockStatusFlag::Orphaned => entity_data_flag::ORPHANED,
        sculith::plugin::player::BedrockStatusFlag::Leashed => entity_data_flag::LEASHED,
        sculith::plugin::player::BedrockStatusFlag::Sheared => entity_data_flag::SHEARED,
        sculith::plugin::player::BedrockStatusFlag::Gliding => entity_data_flag::GLIDING,
        sculith::plugin::player::BedrockStatusFlag::Elder => entity_data_flag::ELDER,
        sculith::plugin::player::BedrockStatusFlag::Moving => entity_data_flag::MOVING,
        sculith::plugin::player::BedrockStatusFlag::Breathing => entity_data_flag::BREATHING,
        sculith::plugin::player::BedrockStatusFlag::Chested => entity_data_flag::CHESTED,
        sculith::plugin::player::BedrockStatusFlag::Stackable => entity_data_flag::STACKABLE,
        sculith::plugin::player::BedrockStatusFlag::ShowBottom => entity_data_flag::SHOW_BOTTOM,
        sculith::plugin::player::BedrockStatusFlag::Standing => entity_data_flag::STANDING,
        sculith::plugin::player::BedrockStatusFlag::Shaking => entity_data_flag::SHAKING,
        sculith::plugin::player::BedrockStatusFlag::Idling => entity_data_flag::IDLING,
        sculith::plugin::player::BedrockStatusFlag::Casting => entity_data_flag::CASTING,
        sculith::plugin::player::BedrockStatusFlag::Charging => entity_data_flag::CHARGING,
        sculith::plugin::player::BedrockStatusFlag::KeyboardControlled => {
            entity_data_flag::KEYBOARD_CONTROLLED
        }
        sculith::plugin::player::BedrockStatusFlag::PowerJump => entity_data_flag::POWER_JUMP,
        sculith::plugin::player::BedrockStatusFlag::Dash => entity_data_flag::DASH,
        sculith::plugin::player::BedrockStatusFlag::Lingering => entity_data_flag::LINGERING,
        sculith::plugin::player::BedrockStatusFlag::HasCollision => entity_data_flag::HAS_COLLISION,
        sculith::plugin::player::BedrockStatusFlag::HasGravity => entity_data_flag::HAS_GRAVITY,
        sculith::plugin::player::BedrockStatusFlag::FireImmune => entity_data_flag::FIRE_IMMUNE,
        sculith::plugin::player::BedrockStatusFlag::Dancing => entity_data_flag::DANCING,
        sculith::plugin::player::BedrockStatusFlag::Enchanted => entity_data_flag::ENCHANTED,
        sculith::plugin::player::BedrockStatusFlag::ReturnTrident => {
            entity_data_flag::RETURN_TRIDENT
        }
        sculith::plugin::player::BedrockStatusFlag::ContainerPrivate => {
            entity_data_flag::CONTAINER_PRIVATE
        }
        sculith::plugin::player::BedrockStatusFlag::Transforming => entity_data_flag::TRANSFORMING,
        sculith::plugin::player::BedrockStatusFlag::DamageNearbyMobs => {
            entity_data_flag::DAMAGE_NEARBY_MOBS
        }
        sculith::plugin::player::BedrockStatusFlag::Swimming => entity_data_flag::SWIMMING,
        sculith::plugin::player::BedrockStatusFlag::Bribed => entity_data_flag::BRIBED,
        sculith::plugin::player::BedrockStatusFlag::Pregnant => entity_data_flag::PREGNANT,
        sculith::plugin::player::BedrockStatusFlag::LayingEgg => entity_data_flag::LAYING_EGG,
        sculith::plugin::player::BedrockStatusFlag::PassengerCanPick => {
            entity_data_flag::PASSENGER_CAN_PICK
        }
        sculith::plugin::player::BedrockStatusFlag::TransitionSitting => {
            entity_data_flag::TRANSITION_SITTING
        }
        sculith::plugin::player::BedrockStatusFlag::Eating => entity_data_flag::EATING,
        sculith::plugin::player::BedrockStatusFlag::LayingDown => entity_data_flag::LAYING_DOWN,
        sculith::plugin::player::BedrockStatusFlag::Sneezing => entity_data_flag::SNEEZING,
        sculith::plugin::player::BedrockStatusFlag::Trusting => entity_data_flag::TRUSTING,
        sculith::plugin::player::BedrockStatusFlag::Rolling => entity_data_flag::ROLLING,
        sculith::plugin::player::BedrockStatusFlag::Scared => entity_data_flag::SCARED,
        sculith::plugin::player::BedrockStatusFlag::InScaffolding => {
            entity_data_flag::IN_SCAFFOLDING
        }
        sculith::plugin::player::BedrockStatusFlag::OverScaffolding => {
            entity_data_flag::OVER_SCAFFOLDING
        }
        sculith::plugin::player::BedrockStatusFlag::DescendThroughBlock => {
            entity_data_flag::DESCEND_THROUGH_BLOCK
        }
        sculith::plugin::player::BedrockStatusFlag::Blocking => entity_data_flag::BLOCKING,
        sculith::plugin::player::BedrockStatusFlag::TransitionBlocking => {
            entity_data_flag::TRANSITION_BLOCKING
        }
        sculith::plugin::player::BedrockStatusFlag::BlockedUsingShield => {
            entity_data_flag::BLOCKED_USING_SHIELD
        }
        sculith::plugin::player::BedrockStatusFlag::BlockedUsingDamagedShield => {
            entity_data_flag::BLOCKED_USING_DAMAGED_SHIELD
        }
        sculith::plugin::player::BedrockStatusFlag::Sleeping => entity_data_flag::SLEEPING,
        sculith::plugin::player::BedrockStatusFlag::WantsToWake => entity_data_flag::WANTS_TO_WAKE,
        sculith::plugin::player::BedrockStatusFlag::TradeInterest => {
            entity_data_flag::TRADE_INTEREST
        }
        sculith::plugin::player::BedrockStatusFlag::DoorBreaker => entity_data_flag::DOOR_BREAKER,
        sculith::plugin::player::BedrockStatusFlag::BreakingObstruction => {
            entity_data_flag::BREAKING_OBSTRUCTION
        }
        sculith::plugin::player::BedrockStatusFlag::DoorOpener => entity_data_flag::DOOR_OPENER,
        sculith::plugin::player::BedrockStatusFlag::Captain => entity_data_flag::CAPTAIN,
        sculith::plugin::player::BedrockStatusFlag::Stunned => entity_data_flag::STUNNED,
        sculith::plugin::player::BedrockStatusFlag::Roaring => entity_data_flag::ROARING,
        sculith::plugin::player::BedrockStatusFlag::DelayedAttack => {
            entity_data_flag::DELAYED_ATTACK
        }
        sculith::plugin::player::BedrockStatusFlag::AvoidingMobs => entity_data_flag::AVOIDING_MOBS,
        sculith::plugin::player::BedrockStatusFlag::AvoidingBlock => {
            entity_data_flag::AVOIDING_BLOCK
        }
        sculith::plugin::player::BedrockStatusFlag::FacingTargetToRangeAttack => {
            entity_data_flag::FACING_TARGET_TO_RANGE_ATTACK
        }
        sculith::plugin::player::BedrockStatusFlag::HiddenWhenInvisible => {
            entity_data_flag::HIDDEN_WHEN_INVISIBLE
        }
        sculith::plugin::player::BedrockStatusFlag::InUi => entity_data_flag::IN_UI,
        sculith::plugin::player::BedrockStatusFlag::Stalking => entity_data_flag::STALKING,
        sculith::plugin::player::BedrockStatusFlag::Emoting => entity_data_flag::EMOTING,
        sculith::plugin::player::BedrockStatusFlag::Celebrating => entity_data_flag::CELEBRATING,
        sculith::plugin::player::BedrockStatusFlag::Admiring => entity_data_flag::ADMIRING,
        sculith::plugin::player::BedrockStatusFlag::CelebratingSpecial => {
            entity_data_flag::CELEBRATING_SPECIAL
        }
        sculith::plugin::player::BedrockStatusFlag::OutOfControl => {
            entity_data_flag::OUT_OF_CONTROL
        }
        sculith::plugin::player::BedrockStatusFlag::RamAttack => entity_data_flag::RAM_ATTACK,
        sculith::plugin::player::BedrockStatusFlag::PlayingDead => entity_data_flag::PLAYING_DEAD,
        sculith::plugin::player::BedrockStatusFlag::InAscendingBlock => {
            entity_data_flag::IN_ASCENDING_BLOCK
        }
        sculith::plugin::player::BedrockStatusFlag::OverDescendingBlock => {
            entity_data_flag::OVER_DESCENDING_BLOCK
        }
        sculith::plugin::player::BedrockStatusFlag::Croaking => entity_data_flag::CROAKING,
        sculith::plugin::player::BedrockStatusFlag::DigestMob => entity_data_flag::DIGEST_MOB,
        sculith::plugin::player::BedrockStatusFlag::JumpGoal => entity_data_flag::JUMP_GOAL,
        sculith::plugin::player::BedrockStatusFlag::Emerging => entity_data_flag::EMERGING,
        sculith::plugin::player::BedrockStatusFlag::Sniffing => entity_data_flag::SNIFFING,
        sculith::plugin::player::BedrockStatusFlag::Digging => entity_data_flag::DIGGING,
        sculith::plugin::player::BedrockStatusFlag::SonicBoom => entity_data_flag::SONIC_BOOM,
        sculith::plugin::player::BedrockStatusFlag::HasDashTimeout => {
            entity_data_flag::HAS_DASH_TIMEOUT
        }
        sculith::plugin::player::BedrockStatusFlag::PushTowardsClosestSpace => {
            entity_data_flag::PUSH_TOWARDS_CLOSEST_SPACE
        }
        sculith::plugin::player::BedrockStatusFlag::Scenting => entity_data_flag::SCENTING,
        sculith::plugin::player::BedrockStatusFlag::Rising => entity_data_flag::RISING,
        sculith::plugin::player::BedrockStatusFlag::FeelingHappy => entity_data_flag::FEELING_HAPPY,
        sculith::plugin::player::BedrockStatusFlag::Searching => entity_data_flag::SEARCHING,
        sculith::plugin::player::BedrockStatusFlag::Crawling => entity_data_flag::CRAWLING,
        sculith::plugin::player::BedrockStatusFlag::BodyRotationBlocked => {
            entity_data_flag::BODY_ROTATION_BLOCKED
        }
        sculith::plugin::player::BedrockStatusFlag::RenderWhenInvisible => {
            entity_data_flag::RENDER_WHEN_INVISIBLE
        }
        sculith::plugin::player::BedrockStatusFlag::BodyRotationAxisAligned => {
            entity_data_flag::BODY_ROTATION_AXIS_ALIGNED
        }
        sculith::plugin::player::BedrockStatusFlag::Collidable => entity_data_flag::COLLIDABLE,
        sculith::plugin::player::BedrockStatusFlag::WasdAirControlled => {
            entity_data_flag::WASD_AIR_CONTROLLED
        }
        sculith::plugin::player::BedrockStatusFlag::DoesServerAuthOnlyDismount => {
            entity_data_flag::DOES_SERVER_AUTH_ONLY_DISMOUNT
        }
        sculith::plugin::player::BedrockStatusFlag::BodyRotationAlwaysFollowsHead => {
            entity_data_flag::BODY_ROTATION_ALWAYS_FOLLOWS_HEAD
        }
        sculith::plugin::player::BedrockStatusFlag::CanUseVerticalMovementAction => {
            entity_data_flag::CAN_USE_VERTICAL_MOVEMENT_ACTION
        }
        sculith::plugin::player::BedrockStatusFlag::RotationLockedToVehicle => {
            entity_data_flag::ROTATION_LOCKED_TO_VEHICLE
        }
    }
}

pub(crate) fn text_component_from_resource(
    state: &PluginHostState,
    text: &Resource<sculith::plugin::text::TextComponent>,
) -> sculith_util::text::TextComponent {
    state
        .get(text)
        .expect("invalid text-component resource handle")
        .clone()
}

pub(crate) const fn to_wit_permission_level(
    level: PermissionLvl,
) -> sculith::plugin::permission::PermissionLevel {
    match level {
        PermissionLvl::Zero => sculith::plugin::permission::PermissionLevel::Zero,
        PermissionLvl::One => sculith::plugin::permission::PermissionLevel::One,
        PermissionLvl::Two => sculith::plugin::permission::PermissionLevel::Two,
        PermissionLvl::Three => sculith::plugin::permission::PermissionLevel::Three,
        PermissionLvl::Four => sculith::plugin::permission::PermissionLevel::Four,
    }
}

pub(crate) const fn from_wit_permission_level(
    level: sculith::plugin::permission::PermissionLevel,
) -> PermissionLvl {
    match level {
        sculith::plugin::permission::PermissionLevel::Zero => PermissionLvl::Zero,
        sculith::plugin::permission::PermissionLevel::One => PermissionLvl::One,
        sculith::plugin::permission::PermissionLevel::Two => PermissionLvl::Two,
        sculith::plugin::permission::PermissionLevel::Three => PermissionLvl::Three,
        sculith::plugin::permission::PermissionLevel::Four => PermissionLvl::Four,
    }
}

pub(crate) fn parse_ban_expiry(
    expires_at_utc: Option<String>,
    duration_seconds: Option<u64>,
) -> Option<time::OffsetDateTime> {
    if let Some(dur) = duration_seconds {
        let seconds = i64::try_from(dur).unwrap_or(i64::MAX);
        return Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds));
    }
    if let Some(s) = expires_at_utc {
        if s.eq_ignore_ascii_case("forever") || s.is_empty() {
            return None;
        }
        if let Ok(parsed) =
            time::OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339)
        {
            return Some(parsed);
        }
        if let Ok(parsed) = time::OffsetDateTime::parse(
            &s,
            time::macros::format_description!(
                "[year]-[month]-[day] [hour]:[minute]:[second][offset_hour sign:mandatory]:[offset_minute]"
            ),
        ) {
            return Some(parsed);
        }
    }
    None
}

#[allow(clippy::too_many_lines)]
const fn from_wasm_bedrock_disconnect_reason(
    reason: sculith::plugin::player::BedrockDisconnectReason,
) -> DisconnectReason {
    match reason {
        sculith::plugin::player::BedrockDisconnectReason::Unknown => DisconnectReason::Unknown,
        sculith::plugin::player::BedrockDisconnectReason::CantConnectNoInternet => {
            DisconnectReason::CantConnectNoInternet
        }
        sculith::plugin::player::BedrockDisconnectReason::NoPermissions => {
            DisconnectReason::NoPermissions
        }
        sculith::plugin::player::BedrockDisconnectReason::UnrecoverableError => {
            DisconnectReason::UnrecoverableError
        }
        sculith::plugin::player::BedrockDisconnectReason::ThirdPartyBlocked => {
            DisconnectReason::ThirdPartyBlocked
        }
        sculith::plugin::player::BedrockDisconnectReason::ThirdPartyNoInternet => {
            DisconnectReason::ThirdPartyNoInternet
        }
        sculith::plugin::player::BedrockDisconnectReason::ThirdPartyBadIp => {
            DisconnectReason::ThirdPartyBadIP
        }
        sculith::plugin::player::BedrockDisconnectReason::ThirdPartyNoServerOrServerLocked => {
            DisconnectReason::ThirdPartyNoServerOrServerLocked
        }
        sculith::plugin::player::BedrockDisconnectReason::VersionMismatch => {
            DisconnectReason::VersionMismatch
        }
        sculith::plugin::player::BedrockDisconnectReason::SkinIssue => DisconnectReason::SkinIssue,
        sculith::plugin::player::BedrockDisconnectReason::InviteSessionNotFound => {
            DisconnectReason::InviteSessionNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::EduLevelSettingsMissing => {
            DisconnectReason::EduLevelSettingsMissing
        }
        sculith::plugin::player::BedrockDisconnectReason::LocalServerNotFound => {
            DisconnectReason::LocalServerNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::LegacyDisconnect => {
            DisconnectReason::LegacyDisconnect
        }
        sculith::plugin::player::BedrockDisconnectReason::UserLeaveGameAttempted => {
            DisconnectReason::UserLeaveGameAttempted
        }
        sculith::plugin::player::BedrockDisconnectReason::PlatformLockedSkinsError => {
            DisconnectReason::PlatformLockedSkinsError
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsWorldUnassigned => {
            DisconnectReason::RealmsWorldUnassigned
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsServerCantConnect => {
            DisconnectReason::RealmsServerCantConnect
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsServerHidden => {
            DisconnectReason::RealmsServerHidden
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsServerDisabledBeta => {
            DisconnectReason::RealmsServerDisabledBeta
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsServerDisabled => {
            DisconnectReason::RealmsServerDisabled
        }
        sculith::plugin::player::BedrockDisconnectReason::CrossPlatformDisabled => {
            DisconnectReason::CrossPlatformDisabled
        }
        sculith::plugin::player::BedrockDisconnectReason::CantConnect => {
            DisconnectReason::CantConnect
        }
        sculith::plugin::player::BedrockDisconnectReason::SessionNotFound => {
            DisconnectReason::SessionNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::ClientSettingsIncompatibleWithServer => {
            DisconnectReason::ClientSettingsIncompatibleWithServer
        }
        sculith::plugin::player::BedrockDisconnectReason::ServerFull => {
            DisconnectReason::ServerFull
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidPlatformSkin => {
            DisconnectReason::InvalidPlatformSkin
        }
        sculith::plugin::player::BedrockDisconnectReason::EditionVersionMismatch => {
            DisconnectReason::EditionVersionMismatch
        }
        sculith::plugin::player::BedrockDisconnectReason::EditionMismatch => {
            DisconnectReason::EditionMismatch
        }
        sculith::plugin::player::BedrockDisconnectReason::LevelNewerThanExeVersion => {
            DisconnectReason::LevelNewerThanExeVersion
        }
        sculith::plugin::player::BedrockDisconnectReason::NoFailOccurred => {
            DisconnectReason::NoFailOccurred
        }
        sculith::plugin::player::BedrockDisconnectReason::BannedSkin => {
            DisconnectReason::BannedSkin
        }
        sculith::plugin::player::BedrockDisconnectReason::Timeout => DisconnectReason::Timeout,
        sculith::plugin::player::BedrockDisconnectReason::ServerNotFound => {
            DisconnectReason::ServerNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::OutdatedServer => {
            DisconnectReason::OutdatedServer
        }
        sculith::plugin::player::BedrockDisconnectReason::OutdatedClient => {
            DisconnectReason::OutdatedClient
        }
        sculith::plugin::player::BedrockDisconnectReason::NoPremiumPlatform => {
            DisconnectReason::NoPremiumPlatform
        }
        sculith::plugin::player::BedrockDisconnectReason::MultiplayerDisabled => {
            DisconnectReason::MultiplayerDisabled
        }
        sculith::plugin::player::BedrockDisconnectReason::NoWifi => DisconnectReason::NoWiFi,
        sculith::plugin::player::BedrockDisconnectReason::WorldCorruption => {
            DisconnectReason::WorldCorruption
        }
        sculith::plugin::player::BedrockDisconnectReason::NoReason => DisconnectReason::NoReason,
        sculith::plugin::player::BedrockDisconnectReason::Disconnected => {
            DisconnectReason::Disconnected
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidPlayer => {
            DisconnectReason::InvalidPlayer
        }
        sculith::plugin::player::BedrockDisconnectReason::LoggedInOtherLocation => {
            DisconnectReason::LoggedInOtherLocation
        }
        sculith::plugin::player::BedrockDisconnectReason::ServerIdConflict => {
            DisconnectReason::ServerIdConflict
        }
        sculith::plugin::player::BedrockDisconnectReason::NotAllowed => {
            DisconnectReason::NotAllowed
        }
        sculith::plugin::player::BedrockDisconnectReason::NotAuthenticated => {
            DisconnectReason::NotAuthenticated
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidTenant => {
            DisconnectReason::InvalidTenant
        }
        sculith::plugin::player::BedrockDisconnectReason::UnknownPacket => {
            DisconnectReason::UnknownPacket
        }
        sculith::plugin::player::BedrockDisconnectReason::UnexpectedPacket => {
            DisconnectReason::UnexpectedPacket
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidCommandRequestPacket => {
            DisconnectReason::InvalidCommandRequestPacket
        }
        sculith::plugin::player::BedrockDisconnectReason::HostSuspended => {
            DisconnectReason::HostSuspended
        }
        sculith::plugin::player::BedrockDisconnectReason::LoginPacketNoRequest => {
            DisconnectReason::LoginPacketNoRequest
        }
        sculith::plugin::player::BedrockDisconnectReason::LoginPacketNoCert => {
            DisconnectReason::LoginPacketNoCert
        }
        sculith::plugin::player::BedrockDisconnectReason::MissingClient => {
            DisconnectReason::MissingClient
        }
        sculith::plugin::player::BedrockDisconnectReason::Kicked => DisconnectReason::Kicked,
        sculith::plugin::player::BedrockDisconnectReason::KickedForExploit => {
            DisconnectReason::KickedForExploit
        }
        sculith::plugin::player::BedrockDisconnectReason::KickedForIdle => {
            DisconnectReason::KickedForIdle
        }
        sculith::plugin::player::BedrockDisconnectReason::ResourcePackProblem => {
            DisconnectReason::ResourcePackProblem
        }
        sculith::plugin::player::BedrockDisconnectReason::IncompatiblePack => {
            DisconnectReason::IncompatiblePack
        }
        sculith::plugin::player::BedrockDisconnectReason::OutOfStorage => {
            DisconnectReason::OutOfStorage
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidLevel => {
            DisconnectReason::InvalidLevel
        }
        sculith::plugin::player::BedrockDisconnectReason::DisconnectPacket => {
            DisconnectReason::DisconnectPacket
        }
        sculith::plugin::player::BedrockDisconnectReason::BlockMismatch => {
            DisconnectReason::BlockMismatch
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidHeights => {
            DisconnectReason::InvalidHeights
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidWidths => {
            DisconnectReason::InvalidWidths
        }
        sculith::plugin::player::BedrockDisconnectReason::ConnectionLost => {
            DisconnectReason::ConnectionLost
        }
        sculith::plugin::player::BedrockDisconnectReason::ZombieConnection => {
            DisconnectReason::ZombieConnection
        }
        sculith::plugin::player::BedrockDisconnectReason::Shutdown => DisconnectReason::Shutdown,
        sculith::plugin::player::BedrockDisconnectReason::ReasonNotSet => {
            DisconnectReason::ReasonNotSet
        }
        sculith::plugin::player::BedrockDisconnectReason::LoadingStateTimeout => {
            DisconnectReason::LoadingStateTimeout
        }
        sculith::plugin::player::BedrockDisconnectReason::ResourcePackLoadingFailed => {
            DisconnectReason::ResourcePackLoadingFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::SearchingForSessionLoadingScreenFailed => {
            DisconnectReason::SearchingForSessionLoadingScreenFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetProtocolVersion => {
            DisconnectReason::NetherNetProtocolVersion
        }
        sculith::plugin::player::BedrockDisconnectReason::SubsystemStatusError => {
            DisconnectReason::SubsystemStatusError
        }
        sculith::plugin::player::BedrockDisconnectReason::EmptyAuthFromDiscovery => {
            DisconnectReason::EmptyAuthFromDiscovery
        }
        sculith::plugin::player::BedrockDisconnectReason::EmptyUrlFromDiscovery => {
            DisconnectReason::EmptyUrlFromDiscovery
        }
        sculith::plugin::player::BedrockDisconnectReason::ExpiredAuthFromDiscovery => {
            DisconnectReason::ExpiredAuthFromDiscovery
        }
        sculith::plugin::player::BedrockDisconnectReason::UnknownSignalServiceSignInFailure => {
            DisconnectReason::UnknownSignalServiceSignInFailure
        }
        sculith::plugin::player::BedrockDisconnectReason::XblJoinLobbyFailure => {
            DisconnectReason::XBLJoinLobbyFailure
        }
        sculith::plugin::player::BedrockDisconnectReason::UnspecifiedClientInstanceDisconnection => {
            DisconnectReason::UnspecifiedClientInstanceDisconnection
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSessionNotFound => {
            DisconnectReason::NetherNetSessionNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetCreatePeerConnection => {
            DisconnectReason::NetherNetCreatePeerConnection
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetIce => {
            DisconnectReason::NetherNetICE
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetConnectRequest => {
            DisconnectReason::NetherNetConnectRequest
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetConnectResponse => {
            DisconnectReason::NetherNetConnectResponse
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetNegotiationTimeout => {
            DisconnectReason::NetherNetNegotiationTimeout
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetInactivityTimeout => {
            DisconnectReason::NetherNetInactivityTimeout
        }
        sculith::plugin::player::BedrockDisconnectReason::StaleConnectionBeingReplaced => {
            DisconnectReason::StaleConnectionBeingReplaced
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsSessionNotFound => {
            DisconnectReason::RealmsSessionNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::BadPacket => DisconnectReason::BadPacket,
        sculith::plugin::player::BedrockDisconnectReason::NetherNetFailedToCreateOffer => {
            DisconnectReason::NetherNetFailedToCreateOffer
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetFailedToCreateAnswer => {
            DisconnectReason::NetherNetFailedToCreateAnswer
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetFailedToSetLocalDescription => {
            DisconnectReason::NetherNetFailedToSetLocalDescription
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetFailedToSetRemoteDescription => {
            DisconnectReason::NetherNetFailedToSetRemoteDescription
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetNegotiationTimeoutWaitingForResponse => {
            DisconnectReason::NetherNetNegotiationTimeoutWaitingForResponse
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetNegotiationTimeoutWaitingForAccept => {
            DisconnectReason::NetherNetNegotiationTimeoutWaitingForAccept
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetIncomingConnectionIgnored => {
            DisconnectReason::NetherNetIncomingConnectionIgnored
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingParsingFailure => {
            DisconnectReason::NetherNetSignalingParsingFailure
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingUnknownError => {
            DisconnectReason::NetherNetSignalingUnknownError
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingUnicastDeliveryFailed => {
            DisconnectReason::NetherNetSignalingUnicastDeliveryFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingBroadcastDeliveryFailed => {
            DisconnectReason::NetherNetSignalingBroadcastDeliveryFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingGenericDeliveryFailed => {
            DisconnectReason::NetherNetSignalingGenericDeliveryFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorMismatchEditorWorld => {
            DisconnectReason::EditorMismatchEditorWorld
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorMismatchVanillaWorld => {
            DisconnectReason::EditorMismatchVanillaWorld
        }
        sculith::plugin::player::BedrockDisconnectReason::WorldTransferNotPrimaryClient => {
            DisconnectReason::WorldTransferNotPrimaryClient
        }
        sculith::plugin::player::BedrockDisconnectReason::RequestServerShutdown => {
            DisconnectReason::RequestServerShutdown
        }
        sculith::plugin::player::BedrockDisconnectReason::ClientGameSetupCancelled => {
            DisconnectReason::ClientGameSetupCancelled
        }
        sculith::plugin::player::BedrockDisconnectReason::ClientGameSetupFailed => {
            DisconnectReason::ClientGameSetupFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::NoVenue => DisconnectReason::NoVenue,
        sculith::plugin::player::BedrockDisconnectReason::NetherNetSignalingSigninFailed => {
            DisconnectReason::NetherNetSignalingSigninFailed
        }
        sculith::plugin::player::BedrockDisconnectReason::SessionAccessDenied => {
            DisconnectReason::SessionAccessDenied
        }
        sculith::plugin::player::BedrockDisconnectReason::ServiceSigninIssue => {
            DisconnectReason::ServiceSigninIssue
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetNoSignalingChannel => {
            DisconnectReason::NetherNetNoSignalingChannel
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetNotLoggedIn => {
            DisconnectReason::NetherNetNotLoggedIn
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetClientSignalingError => {
            DisconnectReason::NetherNetClientSignalingError
        }
        sculith::plugin::player::BedrockDisconnectReason::SubClientLoginDisabled => {
            DisconnectReason::SubClientLoginDisabled
        }
        sculith::plugin::player::BedrockDisconnectReason::DeepLinkTryingToOpenDemoWorldWhileSignedIn => {
            DisconnectReason::DeepLinkTryingToOpenDemoWorldWhileSignedIn
        }
        sculith::plugin::player::BedrockDisconnectReason::AsyncJoinTaskDenied => {
            DisconnectReason::AsyncJoinTaskDenied
        }
        sculith::plugin::player::BedrockDisconnectReason::RealmsTimelineRequired => {
            DisconnectReason::RealmsTimelineRequired
        }
        sculith::plugin::player::BedrockDisconnectReason::GuestWithoutHost => {
            DisconnectReason::GuestWithoutHost
        }
        sculith::plugin::player::BedrockDisconnectReason::FailedToJoinExperience => {
            DisconnectReason::FailedToJoinExperience
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetDataChannelClosed => {
            DisconnectReason::NetherNetDataChannelClosed
        }
        sculith::plugin::player::BedrockDisconnectReason::DiscoveryEnvironmentMismatch => {
            DisconnectReason::DiscoveryEnvironmentMismatch
        }
        sculith::plugin::player::BedrockDisconnectReason::HostWithoutKeys => {
            DisconnectReason::HostWithoutKeys
        }
        sculith::plugin::player::BedrockDisconnectReason::HostSignedOut => {
            DisconnectReason::HostSignedOut
        }
        sculith::plugin::player::BedrockDisconnectReason::ScriptWatchdogException => {
            DisconnectReason::ScriptWatchdogException
        }
        sculith::plugin::player::BedrockDisconnectReason::ScriptMemoryLimitExceeded => {
            DisconnectReason::ScriptMemoryLimitExceeded
        }
        sculith::plugin::player::BedrockDisconnectReason::StorageLowDuringGameplay => {
            DisconnectReason::StorageLowDuringGameplay
        }
        sculith::plugin::player::BedrockDisconnectReason::StorageFullDuringGameplay => {
            DisconnectReason::StorageFullDuringGameplay
        }
        sculith::plugin::player::BedrockDisconnectReason::LevelStorageCorruption => {
            DisconnectReason::LevelStorageCorruption
        }
        sculith::plugin::player::BedrockDisconnectReason::EditionMismatchVanillaToEdu => {
            DisconnectReason::EditionMismatchVanillaToEdu
        }
        sculith::plugin::player::BedrockDisconnectReason::EditionMismatchEduToVanilla => {
            DisconnectReason::EditionMismatchEduToVanilla
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorMismatchEditorToVanilla => {
            DisconnectReason::EditorMismatchEditorToVanilla
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorMismatchVanillaToEditor => {
            DisconnectReason::EditorMismatchVanillaToEditor
        }
        sculith::plugin::player::BedrockDisconnectReason::DenyListed => {
            DisconnectReason::DenyListed
        }
        sculith::plugin::player::BedrockDisconnectReason::NonceMissing => {
            DisconnectReason::NonceMissing
        }
        sculith::plugin::player::BedrockDisconnectReason::NonceNotFound => {
            DisconnectReason::NonceNotFound
        }
        sculith::plugin::player::BedrockDisconnectReason::NonceExpired => {
            DisconnectReason::NonceExpired
        }
        sculith::plugin::player::BedrockDisconnectReason::NonceNotValid => {
            DisconnectReason::NonceNotValid
        }
        sculith::plugin::player::BedrockDisconnectReason::HostDisconnected => {
            DisconnectReason::HostDisconnected
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorJoinIntentPolicyFailure => {
            DisconnectReason::EditorJoinIntentPolicyFailure
        }
        sculith::plugin::player::BedrockDisconnectReason::NetherNetIdentityNotAllowed => {
            DisconnectReason::NetherNetIdentityNotAllowed
        }
        sculith::plugin::player::BedrockDisconnectReason::InvalidName => {
            DisconnectReason::InvalidName
        }
        sculith::plugin::player::BedrockDisconnectReason::ExpiredToken => {
            DisconnectReason::ExpiredToken
        }
        sculith::plugin::player::BedrockDisconnectReason::HostAcceptsNoTypeOfAuth => {
            DisconnectReason::HostAcceptsNoTypeOfAuth
        }
        sculith::plugin::player::BedrockDisconnectReason::NotAuthenticatedFastFail => {
            DisconnectReason::NotAuthenticatedFastFail
        }
        sculith::plugin::player::BedrockDisconnectReason::EditorNotAllowed => {
            DisconnectReason::EditorNotAllowed
        }
    }
}

impl sculith::plugin::player::Host for PluginHostState {
    fn get_world_players(
        &mut self,
        world: Resource<sculith::plugin::world::World>,
    ) -> wasmtime::Result<Vec<Resource<sculith::plugin::player::Player>>> {
        let world = self.take(world)?;

        let mut players = Vec::new();
        for player in world.players.load().iter() {
            players.push(self.add(player.clone())?);
        }

        Ok(players)
    }
}
use crate::events::from_wasm_hand;
use sculith_inventory::Clearable;
use sculith_inventory::Inventory;
use sculith_inventory::generic_container_screen_handler::GenericContainerScreenHandler;
use sculith_inventory::player::ender_chest_inventory::EnderChestInventory;
use sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use sculith_protocol::java::client::play::CSetContainerSlot;

use crate::sculith::plugin::item_stack::ItemStack as WitHostItemStack;

impl sculith::plugin::player::HostInventoryEdit for PluginHostState {
    fn status(&mut self, edit: Resource<InventoryEdit>) -> wasmtime::Result<InventoryEditStatus> {
        use sculith_core::server::PlayerInventoryEditStatus as Status;

        Ok(match self.get_mut(&edit)?.status() {
            Status::Pending => InventoryEditStatus::Pending,
            Status::Applied => InventoryEditStatus::Applied,
            Status::Stale => InventoryEditStatus::Stale,
            Status::Unavailable => InventoryEditStatus::Unavailable,
        })
    }

    fn drop(&mut self, edit: Resource<InventoryEdit>) -> wasmtime::Result<()> {
        self.drop(edit)
    }
}

impl sculith::plugin::player::HostPlayer for PluginHostState {
    fn get_inventory(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Resource<crate::sculith::plugin::inventory::PlayerInventory>> {
        self.add(self.get(&player)?.clone())
    }

    fn get_ender_chest(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Resource<crate::sculith::plugin::inventory::Inventory>> {
        self.add(
            sculith_wasm_host_common::state::InventoryProvider::PlayerEnderChest(
                self.get(&player)?.clone(),
            ),
        )
    }

    fn get_inventory_item(
        &mut self,
        player: Resource<Player>,
        slot: u8,
    ) -> wasmtime::Result<Option<Resource<WitHostItemStack>>> {
        let player = self.get(&player)?;
        let stack = player.inventory().get_stack(slot as usize);
        if stack.is_empty() {
            Ok(None)
        } else {
            Ok(Some(self.add(Arc::new(tokio::sync::Mutex::new(stack)))?))
        }
    }

    fn get_ender_chest_item(
        &mut self,
        player: Resource<Player>,
        slot: u8,
    ) -> wasmtime::Result<Option<Resource<WitHostItemStack>>> {
        let player = self.get(&player)?;
        let ec = player.ender_chest_inventory();
        let stack = ec.get_stack(slot as usize);
        if stack.is_empty() {
            Ok(None)
        } else {
            Ok(Some(self.add(Arc::new(tokio::sync::Mutex::new(stack)))?))
        }
    }

    fn get_item_in_hand(
        &mut self,
        player: Resource<Player>,
        hand: sculith::plugin::common::Hand,
    ) -> wasmtime::Result<Option<Resource<WitHostItemStack>>> {
        let player = self.get(&player)?;
        let hand = from_wasm_hand(hand);
        let stack = player.inventory().get_stack_in_hand(hand);
        if stack.is_empty() {
            Ok(None)
        } else {
            Ok(Some(self.add(Arc::new(tokio::sync::Mutex::new(stack)))?))
        }
    }

    fn as_entity(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Resource<sculith::plugin::world::Entity>> {
        self.add(self.get(&player)?.clone() as _)
    }

    fn get_id(&mut self, player: Resource<Player>) -> wasmtime::Result<Uuid> {
        let player = self.get(&player)?;
        Ok(Uuid::to_wit(&player.gameprofile.id))
    }

    fn get_name(&mut self, player: Resource<Player>) -> wasmtime::Result<String> {
        let player = self.get(&player)?;
        Ok(player.gameprofile.name.clone())
    }

    fn get_position(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<sculith::plugin::common::Position> {
        let player = self.get(&player)?;
        Ok(to_wasm_position(player.position()))
    }

    fn get_yaw(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_entity().yaw.load())
    }

    fn get_pitch(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_entity().pitch.load())
    }

    fn get_world(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Resource<sculith::plugin::world::World>> {
        let player = self.get(&player)?;
        let world = player.world();
        self.add(world)
            .map_err(|_| wasmtime::Error::msg("failed to add world resource"))
    }

    fn is_client_ready(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        Ok(self
            .get(&player)?
            .client_loaded
            .load(std::sync::atomic::Ordering::Relaxed))
    }

    fn get_gamemode(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<sculith::plugin::common::GameMode> {
        let player = self.get(&player)?;
        Ok(to_wasm_game_mode(player.gamemode.load()))
    }

    fn get_locale(&mut self, player: Resource<Player>) -> wasmtime::Result<String> {
        let player = self.get(&player)?;
        Ok(player.config.load().locale.clone())
    }

    fn get_ping(&mut self, player: Resource<Player>) -> wasmtime::Result<u32> {
        let player = self.get(&player)?;
        Ok(player.ping.load(Ordering::Relaxed))
    }

    fn get_permission_level(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<sculith::plugin::permission::PermissionLevel> {
        let player = self.get(&player)?;
        Ok(to_wit_permission_level(player.permission_lvl.load()))
    }

    fn set_permission(
        &mut self,
        player: Resource<Player>,
        node: String,
        value: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let server = self.require_server()?;

        if server
            .permission_manager
            .replace_permission(player.gameprofile.id, node, value)
            != Some(value)
        {
            server.schedule_player_command_refresh(player);
        }

        Ok(())
    }

    fn unset_permission(&mut self, player: Resource<Player>, node: String) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let server = self.require_server()?;

        if server
            .permission_manager
            .remove_permission(&player.gameprofile.id, &node)
            .is_some()
        {
            server.schedule_player_command_refresh(player);
        }

        Ok(())
    }

    fn has_permission_set(
        &mut self,
        player: Resource<Player>,
        node: String,
    ) -> wasmtime::Result<Option<bool>> {
        let player = self.get(&player)?;
        let server = self.require_server()?;

        Ok(server
            .permission_manager
            .has_permission_set(&player.gameprofile.id, &node))
    }

    fn get_display_name(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Resource<sculith::plugin::text::TextComponent>> {
        let player = self.get(&player)?;
        let display_name = player.get_display_name();
        self.add(display_name)
            .map_err(|_| wasmtime::Error::msg("failed to add text-component resource"))
    }

    fn set_display_name(
        &mut self,
        player: Resource<Player>,
        display_name: Resource<sculith::plugin::text::TextComponent>,
    ) -> wasmtime::Result<()> {
        let display_name = self.take(display_name)?;
        let player = self.get(&player)?;
        player.set_display_name(Some(display_name));
        Ok(())
    }

    fn get_tab_list_name(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<Resource<sculith::plugin::text::TextComponent>>> {
        let player = self.get(&player)?;
        let tab_list_name = player.get_tab_list_name();
        tab_list_name.map_or_else(
            || Ok(None),
            |name| {
                self.add(name)
                    .map(Some)
                    .map_err(|_| wasmtime::Error::msg("failed to add text-component resource"))
            },
        )
    }

    fn set_tab_list_name(
        &mut self,
        player: Resource<Player>,
        name: Option<Resource<sculith::plugin::text::TextComponent>>,
    ) -> wasmtime::Result<()> {
        let name = name.map(|n| self.take(n)).transpose()?;
        let player = self.get(&player)?;
        player.set_tab_list_name(name);
        Ok(())
    }

    fn send_system_message(
        &mut self,
        player: Resource<Player>,
        text: Resource<sculith::plugin::text::TextComponent>,
        overlay: bool,
    ) -> wasmtime::Result<()> {
        let component = self.take(text)?;
        let player = self.get(&player)?;
        player.send_system_message_raw(&component, overlay);
        Ok(())
    }

    fn set_camera(
        &mut self,
        player: Resource<Player>,
        entity: Option<Resource<crate::sculith::plugin::world::Entity>>,
    ) -> wasmtime::Result<()> {
        let entity = entity.map(|r| self.take(r)).transpose()?;
        let player = self.get(&player)?;
        if let Some(target) = entity {
            player.set_camera_entity_id(target.get_entity().entity_id);
        } else {
            player.reset_camera();
        }
        Ok(())
    }

    fn set_camera_entity_id(
        &mut self,
        player: Resource<Player>,
        entity_id: u32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_camera_entity_id(entity_id as i32);
        Ok(())
    }

    fn get_camera_entity_id(&mut self, player: Resource<Player>) -> wasmtime::Result<u32> {
        let player = self.get(&player)?;
        Ok(player.get_camera_entity_id() as u32)
    }

    fn reset_camera(&mut self, player: Resource<Player>) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.reset_camera();
        Ok(())
    }

    fn send_block_change(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::common::BlockPos,
        block_id: u16,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.send_block_change(
            sculith_util::math::position::BlockPos(sculith_util::math::vector3::Vector3::new(
                pos.x, pos.y, pos.z,
            )),
            block_id,
        );
        Ok(())
    }

    fn reset_block_change(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::common::BlockPos,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.reset_block_change(sculith_util::math::position::BlockPos(
            sculith_util::math::vector3::Vector3::new(pos.x, pos.y, pos.z),
        ));
        Ok(())
    }

    fn send_hurt_animation(&mut self, player: Resource<Player>, yaw: f32) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.send_hurt_animation(yaw);
        Ok(())
    }

    fn send_block_damage(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::common::BlockPos,
        progress: f32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let stage = if (0.0..=1.0).contains(&progress) {
            (progress * 10.0).floor().clamp(0.0, 9.0) as i8
        } else {
            -1
        };
        let block_pos = sculith_util::math::position::BlockPos(
            sculith_util::math::vector3::Vector3::new(pos.x, pos.y, pos.z),
        );
        let packet = sculith_protocol::java::client::play::CSetBlockDestroyStage::new(
            player.entity_id().into(),
            block_pos,
            stage,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn look_at(
        &mut self,
        player: Resource<Player>,
        target: sculith::plugin::common::Position,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let target_vec = from_wasm_position(target);
        let packet = sculith_protocol::java::client::play::CPlayerLookAt::at_position(
            sculith_protocol::codec::var_int::VarInt(1),
            target_vec.x,
            target_vec.y,
            target_vec.z,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn add_custom_chat_completions(
        &mut self,
        player: Resource<Player>,
        completions: Vec<String>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let str_refs: Vec<&str> = completions.iter().map(String::as_str).collect();
        let packet = sculith_protocol::java::client::play::CCustomChatCompletions::new(
            sculith_protocol::codec::var_int::VarInt(0),
            &str_refs,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn remove_custom_chat_completions(
        &mut self,
        player: Resource<Player>,
        completions: Vec<String>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let str_refs: Vec<&str> = completions.iter().map(String::as_str).collect();
        let packet = sculith_protocol::java::client::play::CCustomChatCompletions::new(
            sculith_protocol::codec::var_int::VarInt(1),
            &str_refs,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn set_custom_chat_completions(
        &mut self,
        player: Resource<Player>,
        completions: Vec<String>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let str_refs: Vec<&str> = completions.iter().map(String::as_str).collect();
        let packet = sculith_protocol::java::client::play::CCustomChatCompletions::new(
            sculith_protocol::codec::var_int::VarInt(2),
            &str_refs,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn open_book(
        &mut self,
        player: Resource<Player>,
        hand: sculith::plugin::common::Hand,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let hand = match hand {
            sculith::plugin::common::Hand::Right => sculith_util::Hand::Right,
            sculith::plugin::common::Hand::Left => sculith_util::Hand::Left,
        };
        player.open_book(hand);
        Ok(())
    }

    fn open_sign_editor(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::common::BlockPos,
        is_front_text: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.open_sign_editor(
            sculith_util::math::position::BlockPos(sculith_util::math::vector3::Vector3::new(
                pos.x, pos.y, pos.z,
            )),
            is_front_text,
        );
        Ok(())
    }

    fn set_velocity(
        &mut self,
        player: Resource<Player>,
        velocity: sculith::plugin::common::Position,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_velocity(sculith_util::math::vector3::Vector3::new(
            velocity.0, velocity.1, velocity.2,
        ));
        Ok(())
    }

    fn apply_knockback(
        &mut self,
        player: Resource<Player>,
        strength: f64,
        x: f64,
        z: f64,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.apply_knockback(strength, x, z);
        Ok(())
    }

    fn is_sneaking(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.living_entity.entity.is_sneaking())
    }

    fn set_sneaking(&mut self, player: Resource<Player>, sneaking: bool) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.living_entity.entity.set_sneaking(sneaking);
        Ok(())
    }

    fn is_sprinting(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.living_entity.entity.is_sprinting())
    }

    fn set_sprinting(&mut self, player: Resource<Player>, sprinting: bool) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_sprinting(sprinting);
        Ok(())
    }

    fn is_on_ground(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player
            .living_entity
            .entity
            .on_ground
            .load(Ordering::Relaxed))
    }

    fn is_sleeping(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.is_sleeping())
    }

    fn is_sleeping_ignored(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.sleeping_ignored.load(Ordering::Relaxed))
    }

    fn set_sleeping_ignored(
        &mut self,
        player: Resource<Player>,
        ignored: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.sleeping_ignored.store(ignored, Ordering::Relaxed);
        Ok(())
    }

    fn set_movement_locked(
        &mut self,
        player: Resource<Player>,
        locked: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_movement_locked(locked);
        Ok(())
    }

    fn is_movement_locked(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.is_movement_locked())
    }

    fn set_freeze_ticks(&mut self, player: Resource<Player>, ticks: i32) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_freeze_ticks(ticks);
        Ok(())
    }

    fn get_freeze_ticks(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.get_freeze_ticks())
    }

    fn set_server_links(
        &mut self,
        player: Resource<Player>,
        links: Vec<sculith::plugin::player::ServerLink>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();
        let mut converted = Vec::new();
        for link in links {
            converted.push(from_wit_server_link(self, link)?);
        }
        let protocol_links: Vec<sculith_protocol::Link<'_>> = converted
            .iter()
            .map(|(label, url)| sculith_protocol::Link::new(label.clone(), url))
            .collect();
        player.set_server_links(&protocol_links);
        Ok(())
    }

    fn remove_effect(
        &mut self,
        player: Resource<Player>,
        effect: sculith::plugin::status_effect::StatusEffectType,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let effect_type = super::status_effect::from_wasm_status_effect_type(effect);
        if let Some(status_effect) =
            sculith_data::effect::StatusEffect::from_name(effect_type.to_name())
        {
            player.remove_effect(status_effect);
        }
        Ok(())
    }

    fn clear_effects(&mut self, player: Resource<Player>) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.remove_all_effects();
        Ok(())
    }

    fn has_effect(
        &mut self,
        player: Resource<Player>,
        effect: sculith::plugin::status_effect::StatusEffectType,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let effect_type = super::status_effect::from_wasm_status_effect_type(effect);
        Ok(
            sculith_data::effect::StatusEffect::from_name(effect_type.to_name())
                .is_some_and(|status_effect| player.has_effect(status_effect)),
        )
    }

    fn get_effect(
        &mut self,
        player: Resource<Player>,
        effect: sculith::plugin::status_effect::StatusEffectType,
    ) -> wasmtime::Result<Option<sculith::plugin::status_effect::StatusEffectInstance>> {
        let player = self.get(&player)?;
        let effect_type = super::status_effect::from_wasm_status_effect_type(effect);
        if let Some(status_effect) =
            sculith_data::effect::StatusEffect::from_name(effect_type.to_name())
            && let Some(eff) = player.get_effect(status_effect)
        {
            return Ok(super::status_effect::to_wasm_status_effect_instance(&eff));
        }
        Ok(None)
    }

    fn get_active_effects(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Vec<sculith::plugin::status_effect::StatusEffectInstance>> {
        let player = self.get(&player)?;
        let effects = player.get_active_effects();
        let mut list = Vec::with_capacity(effects.len());
        for eff in &effects {
            if let Some(instance) = super::status_effect::to_wasm_status_effect_instance(eff) {
                list.push(instance);
            }
        }
        Ok(list)
    }

    fn get_post_effects(&mut self, player: Resource<Player>) -> wasmtime::Result<Vec<String>> {
        let player = self.get(&player)?;
        Ok(player.get_post_effects())
    }

    fn has_post_effect(
        &mut self,
        player: Resource<Player>,
        effect: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.has_post_effect(&effect))
    }

    fn get_statistic(
        &mut self,
        player: Resource<Player>,
        category: WitStatisticCategory,
        stat_id: i32,
    ) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.get_stat(from_wit_statistic_category(category), stat_id))
    }

    fn set_statistic(
        &mut self,
        player: Resource<Player>,
        category: WitStatisticCategory,
        stat_id: i32,
        value: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_stat(from_wit_statistic_category(category), stat_id, value);
        Ok(())
    }

    fn increment_statistic(
        &mut self,
        player: Resource<Player>,
        category: WitStatisticCategory,
        stat_id: i32,
        amount: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.increment_stat(from_wit_statistic_category(category), stat_id, amount);
        Ok(())
    }

    fn get_custom_statistic(
        &mut self,
        player: Resource<Player>,
        stat: WitCustomStatistic,
    ) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.get_custom_stat(from_wit_custom_statistic(stat)))
    }

    fn set_custom_statistic(
        &mut self,
        player: Resource<Player>,
        stat: WitCustomStatistic,
        value: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_custom_stat(from_wit_custom_statistic(stat), value);
        Ok(())
    }

    fn increment_custom_statistic(
        &mut self,
        player: Resource<Player>,
        stat: WitCustomStatistic,
        amount: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.increment_custom_stat(from_wit_custom_statistic(stat), amount);
        Ok(())
    }

    fn send_stats(&mut self, player: Resource<Player>) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.send_stats();
        Ok(())
    }

    fn get_team(&mut self, player: Resource<Player>) -> wasmtime::Result<Option<String>> {
        let player = self.get(&player)?;
        let team = player.get_team();
        Ok(team.map(|t| t.name))
    }

    fn get_cooldown(&mut self, player: Resource<Player>, group: String) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_cooldown(&group))
    }

    fn is_on_cooldown(
        &mut self,
        player: Resource<Player>,
        group: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.is_on_cooldown(&group))
    }

    fn set_allow_flight(
        &mut self,
        player: Resource<Player>,
        allowed: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_allow_flight(allowed);
        Ok(())
    }

    fn set_fly_speed(&mut self, player: Resource<Player>, speed: f32) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_fly_speed(speed);
        Ok(())
    }

    fn set_walk_speed(&mut self, player: Resource<Player>, speed: f32) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_walk_speed(speed);
        Ok(())
    }

    fn set_invulnerable(
        &mut self,
        player: Resource<Player>,
        invulnerable: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_invulnerable(invulnerable);
        Ok(())
    }

    fn set_player_time(
        &mut self,
        player: Resource<Player>,
        time: u64,
        relative: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_player_time(time, relative);
        Ok(())
    }

    fn reset_player_time(&mut self, player: Resource<Player>) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.reset_player_time();
        Ok(())
    }

    fn get_player_time(&mut self, player: Resource<Player>) -> wasmtime::Result<Option<u64>> {
        let player = self.get(&player)?;
        Ok(player.get_player_time())
    }

    fn is_player_time_relative(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.is_player_time_relative())
    }

    fn set_player_weather(
        &mut self,
        player: Resource<Player>,
        weather: crate::sculith::plugin::player::PlayerWeather,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let w = match weather {
            crate::sculith::plugin::player::PlayerWeather::Clear => {
                sculith_core::entity::player::PlayerWeather::Clear
            }
            crate::sculith::plugin::player::PlayerWeather::Downfall => {
                sculith_core::entity::player::PlayerWeather::Downfall
            }
        };
        player.set_player_weather(w);
        Ok(())
    }

    fn reset_player_weather(&mut self, player: Resource<Player>) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.reset_player_weather();
        Ok(())
    }

    fn get_player_weather(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<crate::sculith::plugin::player::PlayerWeather>> {
        let player = self.get(&player)?;
        Ok(player.get_player_weather().map(|w| match w {
            sculith_core::entity::player::PlayerWeather::Clear => {
                crate::sculith::plugin::player::PlayerWeather::Clear
            }
            sculith_core::entity::player::PlayerWeather::Downfall => {
                crate::sculith::plugin::player::PlayerWeather::Downfall
            }
        }))
    }

    fn set_compass_target(
        &mut self,
        player: Resource<Player>,
        pos: crate::sculith::plugin::common::Position,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let pos_vec = from_wasm_position(pos);
        let block_pos = sculith_util::math::position::BlockPos::new(
            pos_vec.x as i32,
            pos_vec.y as i32,
            pos_vec.z as i32,
        );
        player.set_compass_target(block_pos);
        Ok(())
    }

    fn get_compass_target(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<crate::sculith::plugin::common::Position> {
        let player = self.get(&player)?;
        let target = player
            .get_compass_target()
            .unwrap_or(sculith_util::math::position::BlockPos::new(0, 0, 0));
        let vec3 = sculith_util::math::vector3::Vector3::new(
            f64::from(target.0.x),
            f64::from(target.0.y),
            f64::from(target.0.z),
        );
        Ok(to_wasm_position(vec3))
    }

    fn set_respawn_location(
        &mut self,
        player: Resource<Player>,
        pos: crate::sculith::plugin::common::Position,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let pos_vec = from_wasm_position(pos);
        if !pos_vec.x.is_finite() || !pos_vec.y.is_finite() || !pos_vec.z.is_finite() {
            return Ok(());
        }
        let block_pos = sculith_util::math::position::BlockPos::new(
            pos_vec.x as i32,
            pos_vec.y as i32,
            pos_vec.z as i32,
        );
        player.set_respawn_location(block_pos);
        Ok(())
    }

    fn get_respawn_location(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<crate::sculith::plugin::common::Position>> {
        let player = self.get(&player)?;
        Ok(player.get_respawn_location().map(|p| {
            let vec3 = sculith_util::math::vector3::Vector3::new(
                f64::from(p.0.x),
                f64::from(p.0.y),
                f64::from(p.0.z),
            );
            to_wasm_position(vec3)
        }))
    }

    fn get_last_death_location(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<(String, sculith::plugin::common::BlockPos)>> {
        let player = self.get(&player)?;
        let guard = player.last_death_location.lock_ignore_poison();
        Ok(guard.as_ref().map(|(dim, pos)| {
            (
                dim.clone(),
                sculith::plugin::common::BlockPos {
                    x: pos.0.x,
                    y: pos.0.y,
                    z: pos.0.z,
                },
            )
        }))
    }

    fn get_client_view_distance(&mut self, player: Resource<Player>) -> wasmtime::Result<u8> {
        let player = self.get(&player)?;
        Ok(player.config.load().view_distance.get())
    }

    fn hide_player(
        &mut self,
        player: Resource<Player>,
        other: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let other = self.take(other)?;
        let player = self.get(&player)?;
        player.hide_player(other.gameprofile.id);
        Ok(())
    }

    fn show_player(
        &mut self,
        player: Resource<Player>,
        other: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let other = self.take(other)?;
        let player = self.get(&player)?;
        player.show_player(other.gameprofile.id);
        Ok(())
    }

    fn can_see(
        &mut self,
        player: Resource<Player>,
        other: Resource<Player>,
    ) -> wasmtime::Result<bool> {
        let other = self.take(other)?;
        let player = self.get(&player)?;
        Ok(player.can_see(&other.gameprofile.id))
    }

    fn can_see_player(
        &mut self,
        player: Resource<Player>,
        other: Resource<Player>,
    ) -> wasmtime::Result<bool> {
        let other = self.take(other)?;
        let player = self.get(&player)?;
        Ok(player.can_see(&other.gameprofile.id))
    }

    fn set_tab_list_ping(
        &mut self,
        player: Resource<Player>,
        latency_ms: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_tab_list_ping(latency_ms);
        Ok(())
    }

    fn get_item_cooldown(
        &mut self,
        player: Resource<Player>,
        item_id: String,
    ) -> wasmtime::Result<Option<i32>> {
        let player = self.get(&player)?;
        Ok(player.get_item_cooldown(&item_id))
    }

    fn has_item_cooldown(
        &mut self,
        player: Resource<Player>,
        item_id: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.has_item_cooldown(&item_id))
    }

    fn ray_trace_block(
        &mut self,
        player: Resource<Player>,
        max_distance: f64,
        include_fluids: bool,
    ) -> wasmtime::Result<Option<sculith::plugin::world::RayTraceBlockResult>> {
        let player = self.get(&player)?;
        let start = player.living_entity.entity.get_eye_pos();
        let direction = player.living_entity.entity.get_looking_vector();
        let end = start + direction * max_distance;
        let world = player.living_entity.entity.world.load_full();

        let hit = world.ray_trace_block(start, end, include_fluids);

        Ok(hit.map(
            |(pos, face, hit_pos)| sculith::plugin::world::RayTraceBlockResult {
                pos: sculith::plugin::world::BlockPos {
                    x: pos.0.x,
                    y: pos.0.y,
                    z: pos.0.z,
                },
                face: crate::world::to_wasm_block_direction(face),
                hit_pos: to_wasm_position(hit_pos),
            },
        ))
    }

    fn ray_trace_entity(
        &mut self,
        player: Resource<Player>,
        max_distance: f64,
    ) -> wasmtime::Result<Option<sculith::plugin::world::RayTraceEntityResult>> {
        let player = self.get(&player)?;
        let start = player.living_entity.entity.get_eye_pos();
        let direction = player.living_entity.entity.get_looking_vector();
        let end = start + direction * max_distance;
        let world = player.living_entity.entity.world.load_full();
        let self_id = player.living_entity.entity.entity_id;

        let hits = world.ray_trace_entities(start, end);
        for (hit_entity, hit_pos, distance) in hits {
            if hit_entity.get_entity().entity_id != self_id {
                let entity_res = self
                    .add(hit_entity)
                    .map_err(|_| wasmtime::Error::msg("failed to add entity resource"))?;
                return Ok(Some(sculith::plugin::world::RayTraceEntityResult {
                    entity: entity_res,
                    hit_pos: to_wasm_position(hit_pos),
                    distance,
                }));
            }
        }

        Ok(None)
    }

    fn get_target_entity(
        &mut self,
        player: Resource<Player>,
        max_distance: f64,
    ) -> wasmtime::Result<Option<Resource<sculith::plugin::world::Entity>>> {
        let res = self.ray_trace_entity(player, max_distance)?;
        Ok(res.map(|r| r.entity))
    }

    fn get_target_block(
        &mut self,
        player: Resource<Player>,
        max_distance: u32,
    ) -> wasmtime::Result<Option<crate::sculith::plugin::common::Position>> {
        let player = self.get(&player)?;
        let res = player.get_target_block(
            &player.living_entity.entity.world.load_full(),
            f64::from(max_distance),
        );
        Ok(res.map(|p| {
            let vec3 = sculith_util::math::vector3::Vector3::new(
                f64::from(p.0.x),
                f64::from(p.0.y),
                f64::from(p.0.z),
            );
            to_wasm_position(vec3)
        }))
    }

    fn get_target_block_exact(
        &mut self,
        player: Resource<Player>,
        max_distance: f64,
        include_fluids: bool,
    ) -> wasmtime::Result<Option<sculith::plugin::world::RayTraceBlockResult>> {
        self.ray_trace_block(player, max_distance, include_fluids)
    }

    fn launch_projectile(
        &mut self,
        _player: Resource<Player>,
        _type_: crate::sculith::plugin::player::ProjectileType,
    ) -> wasmtime::Result<Option<Resource<crate::sculith::plugin::world::Entity>>> {
        Ok(None)
    }

    fn set_tab_list_header_footer(
        &mut self,
        player: Resource<Player>,
        header: Resource<sculith::plugin::text::TextComponent>,
        footer: Resource<sculith::plugin::text::TextComponent>,
    ) -> wasmtime::Result<()> {
        let header = self.take(header)?;
        let footer = self.take(footer)?;
        let player = self.get(&player)?;
        player.set_tab_list_header_footer(&header, &footer);
        Ok(())
    }

    fn set_tab_list_order(&mut self, player: Resource<Player>, order: i32) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_tab_list_order(order);
        Ok(())
    }

    fn set_tab_list_latency(
        &mut self,
        player: Resource<Player>,
        latency: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_tab_list_latency(latency);
        Ok(())
    }

    fn set_tab_list_listed(
        &mut self,
        player: Resource<Player>,
        listed: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.set_tab_list_listed(listed);
        Ok(())
    }

    fn show_title(
        &mut self,
        player: Resource<Player>,
        text: Resource<sculith::plugin::text::TextComponent>,
    ) -> wasmtime::Result<()> {
        let component = self.take(text)?;
        let player = self.get(&player)?;
        player.show_title(&component, &TitleMode::Title);
        Ok(())
    }

    fn show_subtitle(
        &mut self,
        player: Resource<Player>,
        text: Resource<sculith::plugin::text::TextComponent>,
    ) -> wasmtime::Result<()> {
        let component = self.take(text)?;
        let player = self.get(&player)?;
        player.show_title(&component, &TitleMode::SubTitle);
        Ok(())
    }

    fn show_actionbar(
        &mut self,
        player: Resource<Player>,
        text: Resource<sculith::plugin::text::TextComponent>,
    ) -> wasmtime::Result<()> {
        let component = self.take(text)?;
        let player = self.get(&player)?;
        player.show_title(&component, &TitleMode::ActionBar);
        Ok(())
    }

    fn send_title_animation(
        &mut self,
        player: Resource<Player>,
        fade_in: i32,
        stay: i32,
        fade_out: i32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        player.send_title_animation(fade_in, stay, fade_out);
        Ok(())
    }

    fn get_selected_slot(&mut self, player: Resource<Player>) -> wasmtime::Result<u8> {
        let player = self.get(&player)?;
        Ok(player.inventory.get_selected_slot())
    }

    fn has_open_inventory(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let current = player.current_screen_handler.lock_ignore_poison().clone();
        let player_screen_handler: Arc<
            std::sync::Mutex<dyn sculith_inventory::screen_handler::ScreenHandler>,
        > = player.player_screen_handler.clone();
        Ok(!Arc::ptr_eq(&current, &player_screen_handler))
    }

    fn get_health(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.living_entity.health.load())
    }

    fn get_max_health(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.living_entity.get_max_health())
    }

    fn get_food_level(&mut self, player: Resource<Player>) -> wasmtime::Result<u8> {
        let player = self.get(&player)?;
        Ok(player.hunger_manager.level.load())
    }

    fn get_saturation(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.hunger_manager.saturation.load())
    }

    fn get_exhaustion(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_exhaustion())
    }

    fn get_absorption(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_absorption())
    }

    fn get_experience_level(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.get_experience_level())
    }

    fn get_experience_progress(&mut self, player: Resource<Player>) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        Ok(player.get_experience_progress())
    }

    fn get_experience_points(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        Ok(player.get_total_experience())
    }

    fn get_exp_to_level(&mut self, player: Resource<Player>) -> wasmtime::Result<i32> {
        let player = self.get(&player)?;
        let level = player.get_experience_level();
        Ok(sculith_util::math::experience::points_in_level(level))
    }

    fn is_flying(&mut self, player: Resource<Player>) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        Ok(player.is_flying())
    }

    fn set_flying(&mut self, player: Resource<Player>, flying: bool) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        {
            let mut abilities = player.abilities.lock_ignore_poison();
            abilities.flying = flying;
        };
        player.send_abilities_update();
        Ok(())
    }

    fn get_abilities(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<sculith::plugin::player::PlayerAbilities> {
        let player = self.get(&player)?;
        let abilities = player.abilities.lock_ignore_poison();
        Ok(sculith::plugin::player::PlayerAbilities {
            invulnerable: abilities.invulnerable,
            flying: abilities.flying,
            allow_flying: abilities.allow_flying,
            creative: abilities.creative,
            allow_modify_world: abilities.allow_modify_world,
            fly_speed: abilities.fly_speed,
            walk_speed: abilities.walk_speed,
        })
    }

    fn set_abilities(
        &mut self,
        player: Resource<Player>,
        abilities: sculith::plugin::player::PlayerAbilities,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        {
            let mut a = player.abilities.lock_ignore_poison();
            a.invulnerable = abilities.invulnerable;
            a.flying = abilities.flying;
            a.allow_flying = abilities.allow_flying;
            a.creative = abilities.creative;
            a.allow_modify_world = abilities.allow_modify_world;
            a.fly_speed = abilities.fly_speed;
            a.walk_speed = abilities.walk_speed;
        };
        player.send_abilities_update();
        Ok(())
    }

    fn get_ip(&mut self, player: Resource<Player>) -> wasmtime::Result<String> {
        let player = self.get(&player)?;
        Ok(player.get_ip())
    }

    fn get_skin(&mut self, player: Resource<Player>) -> wasmtime::Result<Option<PlayerSkin>> {
        let player = self.get(&player)?;
        Ok(player
            .gameprofile
            .properties
            .load()
            .iter()
            .find(|p| p.name.as_ref() == "textures")
            .map(|p| PlayerSkin {
                value: p.value.to_string(),
                signature: p.signature.as_ref().map(std::string::ToString::to_string),
            }))
    }

    fn set_skin(&mut self, player: Resource<Player>, skin: PlayerSkin) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let mut properties = (**player.gameprofile.properties.load()).clone();

        properties.retain(|p| p.name.as_ref() != "textures");
        properties.push(Property {
            name: "textures".into(),
            value: skin.value.into(),
            signature: skin.signature.map(std::convert::Into::into),
        });

        player.gameprofile.properties.store(Arc::new(properties));

        Ok(())
    }

    fn get_skin_parts(&mut self, player: Resource<Player>) -> wasmtime::Result<SkinParts> {
        let player = self.get(&player)?;
        let mask = player.config.load().skin_parts;
        let mut parts = SkinParts::empty();
        if mask & 0x01 != 0 {
            parts |= SkinParts::CAPE;
        }
        if mask & 0x02 != 0 {
            parts |= SkinParts::JACKET;
        }
        if mask & 0x04 != 0 {
            parts |= SkinParts::LEFT_SLEEVE;
        }
        if mask & 0x08 != 0 {
            parts |= SkinParts::RIGHT_SLEEVE;
        }
        if mask & 0x10 != 0 {
            parts |= SkinParts::LEFT_PANTS_LEG;
        }
        if mask & 0x20 != 0 {
            parts |= SkinParts::RIGHT_PANTS_LEG;
        }
        if mask & 0x40 != 0 {
            parts |= SkinParts::HAT;
        }
        Ok(parts)
    }

    fn set_skin_parts(
        &mut self,
        player: Resource<Player>,
        parts: SkinParts,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let mut mask = 0u8;
        if parts.contains(SkinParts::CAPE) {
            mask |= 0x01;
        }
        if parts.contains(SkinParts::JACKET) {
            mask |= 0x02;
        }
        if parts.contains(SkinParts::LEFT_SLEEVE) {
            mask |= 0x04;
        }
        if parts.contains(SkinParts::RIGHT_SLEEVE) {
            mask |= 0x08;
        }
        if parts.contains(SkinParts::LEFT_PANTS_LEG) {
            mask |= 0x10;
        }
        if parts.contains(SkinParts::RIGHT_PANTS_LEG) {
            mask |= 0x20;
        }
        if parts.contains(SkinParts::HAT) {
            mask |= 0x40;
        }

        {
            let mut config = (**player.config.load()).clone();
            config.skin_parts = mask;
            player.config.store(Arc::new(config));
        };
        player.send_client_information();
        Ok(())
    }

    fn get_advancement_progress(
        &mut self,
        player: Resource<Player>,
        advancement_id: String,
    ) -> wasmtime::Result<Option<sculith::plugin::advancement::AdvancementProgress>> {
        let player = self.get(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(None);
        };
        let guard = player.advancements.lock_ignore_poison();
        let progress = guard.progress.map.get(advancement).map_or_else(
            || sculith::plugin::advancement::AdvancementProgress {
                advancement_id: advancement.id.to_string(),
                done: false,
                awarded_criteria: Vec::new(),
                remaining_criteria: advancement
                    .criteria
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            },
            |progress| sculith::plugin::advancement::AdvancementProgress {
                advancement_id: advancement.id.to_string(),
                done: progress.is_done(),
                awarded_criteria: progress
                    .get_completed_criteria()
                    .map(|s| s.to_string())
                    .collect(),
                remaining_criteria: progress
                    .get_remaining_criteria()
                    .map(|s| s.to_string())
                    .collect(),
            },
        );
        Ok(Some(progress))
    }

    fn revoke_advancement_criterion(
        &mut self,
        player: Resource<Player>,
        advancement_id: String,
        criterion: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(false);
        };
        let mut guard = player.advancements.lock_ignore_poison();
        let revoked = guard.revoke(advancement, &criterion);
        if revoked {
            guard.flush_dirty(player, true);
        }
        Ok(revoked)
    }

    fn revoke_advancement(
        &mut self,
        player: Resource<Player>,
        advancement_id: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(false);
        };
        let mut guard = player.advancements.lock_ignore_poison();
        let progress = guard.progress.get_mut_or_start_progress(advancement);
        if !progress.has_progress() {
            return Ok(false);
        }
        let completed: Vec<Arc<str>> = progress.get_completed_criteria().collect();
        let mut any_revoked = false;
        for criterion in completed {
            if guard.revoke(advancement, &criterion) {
                any_revoked = true;
            }
        }
        if any_revoked {
            guard.flush_dirty(player, true);
        }
        Ok(any_revoked)
    }

    fn has_advancement(
        &mut self,
        player: Resource<Player>,
        advancement_id: String,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(false);
        };
        let guard = player.advancements.lock_ignore_poison();
        let done =
            guard.progress.map.get(advancement).is_some_and(
                sculith_core::entity::player::advancement::AdvancementProgress::is_done,
            );
        Ok(done)
    }

    fn get_completed_advancements(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Vec<String>> {
        let player = self.get(&player)?;
        let guard = player.advancements.lock_ignore_poison();
        let list = guard
            .progress
            .map
            .iter()
            .filter(|(_, p)| p.is_done())
            .map(|(adv, _)| adv.id.to_string())
            .collect();
        Ok(list)
    }

    fn get_selected_advancement_tab(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<String>> {
        let player = self.get(&player)?;
        let guard = player.advancements.lock_ignore_poison();
        Ok(guard.last_selected_tab.map(|adv| adv.id.to_string()))
    }

    fn set_selected_advancement_tab(
        &mut self,
        player: Resource<Player>,
        tab_id: Option<String>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?;
        let target_adv = tab_id
            .as_deref()
            .and_then(crate::advancement::find_advancement);
        let mut guard = player.advancements.lock_ignore_poison();
        guard.set_selected_tab(target_adv);
        Ok(())
    }

    fn as_java(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<Resource<sculith::plugin::player::JavaPlayer>>> {
        let player = self.get(&player)?.clone();
        if let sculith_core::net::ClientPlatform::Java(_) = player.client.as_ref() {
            Ok(Some(self.add(player)?))
        } else {
            Ok(None)
        }
    }

    fn as_bedrock(
        &mut self,
        player: Resource<Player>,
    ) -> wasmtime::Result<Option<Resource<sculith::plugin::player::BedrockPlayer>>> {
        let player = self.get(&player)?.clone();
        if let sculith_core::net::ClientPlatform::Bedrock(_) = player.client.as_ref() {
            Ok(Some(self.add(player)?))
        } else {
            Ok(None)
        }
    }

    fn can_harvest_block(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::world::BlockPos,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?;
        let internal_pos = sculith_util::math::position::BlockPos::new(pos.x, pos.y, pos.z);
        let (block, state) = player.world().get_block_and_state(&internal_pos);
        Ok(player.can_harvest(state, block))
    }

    fn get_mining_speed(
        &mut self,
        player: Resource<Player>,
        pos: sculith::plugin::world::BlockPos,
    ) -> wasmtime::Result<f32> {
        let player = self.get(&player)?;
        let internal_pos = sculith_util::math::position::BlockPos::new(pos.x, pos.y, pos.z);
        let block = player.world().get_block(&internal_pos);
        Ok(player.get_mining_speed(block))
    }

    fn drop(&mut self, rep: Resource<Player>) -> wasmtime::Result<()> {
        self.drop(rep)
    }
}

fn set_player_attribute(
    mut host: Access<'_, PluginHostState, HasSelf<PluginHostState>>,
    player: &Resource<Player>,
    value: f32,
    record: fn(&CorePlayer, f32),
    publish: fn(&CorePlayer),
) -> wasmtime::Result<()> {
    let player = host.get().get(player)?.clone();
    record(&player, value);
    // A synchronous import must return before packet observers can borrow this store.
    drop(host.spawn(async move |accessor| {
        run_blocking(accessor, move || {
            if !player.client.closed() {
                publish(&player);
            }
        })
        .await
    })?);
    Ok(())
}

impl sculith::plugin::player::HostPlayerWithStore<PluginHostState> for HasSelf<PluginHostState> {
    fn set_health(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        health: f32,
    ) -> wasmtime::Result<()> {
        set_player_attribute(
            host,
            &player,
            health,
            |player, health| player.living_entity.set_health(health),
            CorePlayer::send_health,
        )
    }

    fn set_max_health(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        max_health: f32,
    ) -> wasmtime::Result<()> {
        set_player_attribute(
            host,
            &player,
            max_health,
            |player, health| player.living_entity.record_max_health(health),
            |player| {
                player.living_entity.send_max_health();
                player.send_health();
            },
        )
    }

    fn set_saturation(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        saturation: f32,
    ) -> wasmtime::Result<()> {
        set_player_attribute(
            host,
            &player,
            saturation,
            CorePlayer::record_saturation,
            CorePlayer::send_health,
        )
    }

    fn set_exhaustion(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        exhaustion: f32,
    ) -> wasmtime::Result<()> {
        set_player_attribute(
            host,
            &player,
            exhaustion,
            CorePlayer::record_exhaustion,
            CorePlayer::send_health,
        )
    }

    fn set_absorption(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        absorption: f32,
    ) -> wasmtime::Result<()> {
        set_player_attribute(
            host,
            &player,
            absorption,
            |player, absorption| player.living_entity.record_absorption(absorption),
            |player| player.living_entity.send_absorption(),
        )
    }

    fn start_cooldown(
        mut host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        group: String,
        duration_ticks: i32,
    ) -> wasmtime::Result<()> {
        let player = host.get().get(&player)?.clone();
        let cooldown = player.record_item_cooldown(group.clone(), duration_ticks);
        // Keep the synchronous setter visible immediately. The later send can
        // run its packet hooks once this import releases the concurrent store.
        drop(host.spawn(async move |accessor| {
            run_blocking(accessor, move || {
                player.send_current_item_cooldown(group, cooldown);
            })
            .await
        })?);
        Ok(())
    }

    fn set_item_cooldown(
        host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        item_id: String,
        ticks: i32,
    ) -> wasmtime::Result<()> {
        Self::start_cooldown(host, player, item_id, ticks)
    }

    async fn open_form(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        form: Form,
    ) -> wasmtime::Result<Result<u32, String>> {
        let player = accessor.get_res(&player)?.clone();
        let locale = Locale::from_str(&player.config.load().locale).unwrap_or(Locale::EnUs);
        let (form, fonts) = accessor.with(|mut host| {
            let state = host.get();
            let (json, fonts) = match form {
                Form::Simple(form) => state.serialize_simple_form_v0_2(form, locale),
                Form::Modal(form) => state.serialize_modal_form_v0_2(form, locale),
                Form::Custom(form) => state.serialize_custom_form_v0_2(form, locale),
            };
            (
                sculith_core::entity::player::forms::Form::from_json(json),
                fonts,
            )
        });
        run_blocking(accessor, move || {
            form.and_then(|form| player.open_form_with_fonts(form, &fonts))
        })
        .await
    }

    fn spawn_particles(
        mut host: Access<'_, PluginHostState, Self>,
        player: Resource<Player>,
        particle: sculith::plugin::particles::Particle,
        pos: sculith::plugin::common::Position,
        count: u32,
        offset: sculith::plugin::common::Position,
        max_speed: f32,
    ) -> wasmtime::Result<()> {
        let player = host.get().get(&player)?.clone();
        let particle_data =
            sculith_data::particle::Particle::from_id(particle as u16).ok_or_else(|| {
                wasmtime::Error::msg(format!("Unknown particle ID: {}", particle as u16))
            })?;
        let pos = from_wasm_position(pos);
        let offset = from_wasm_position(offset).to_f32_lossy();
        // Packet observers need the store after this synchronous import returns.
        drop(host.spawn(async move |accessor| {
            run_blocking(accessor, move || {
                player.spawn_particles(particle_data, pos, count, offset, max_speed);
            })
            .await
        })?);
        Ok(())
    }

    async fn play_sound(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        sound: sculith::plugin::sounds::Sound,
        category: sculith::plugin::sounds::SoundCategory,
        volume: f32,
        pitch: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let sound_data = sculith_wasm_host_common::sound::from_index(sound as usize)?;
            let internal_category = super::world::from_wit_sound_category(category);
            let pos = player.position();
            player.play_sound(
                sound_data as u16,
                internal_category,
                &pos,
                volume,
                pitch,
                rand::random::<i64>(),
            );
            Ok(())
        })
        .await?
    }

    async fn play_sound_at(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        pos: sculith::plugin::common::Position,
        sound: sculith::plugin::sounds::Sound,
        category: sculith::plugin::sounds::SoundCategory,
        volume: f32,
        pitch: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let sound_data = sculith_wasm_host_common::sound::from_index(sound as usize)?;
            let internal_category = super::world::from_wit_sound_category(category);
            player.play_sound(
                sound_data as u16,
                internal_category,
                &sculith_util::math::vector3::Vector3::new(pos.0, pos.1, pos.2),
                volume,
                pitch,
                rand::random::<i64>(),
            );
            Ok(())
        })
        .await?
    }

    async fn stop_sound(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        sound: Option<sculith::plugin::sounds::Sound>,
        category: Option<sculith::plugin::sounds::SoundCategory>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let sound_rl = sculith_wasm_host_common::sound::stop_name(sound.map(|s| s as usize))?;
            let cat = category.map(super::world::from_wit_sound_category);
            player.stop_sound(sound_rl, cat);
            Ok(())
        })
        .await?
    }

    async fn play_custom_sound(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        sound_name: String,
        category: sculith::plugin::sounds::SoundCategory,
        volume: f32,
        pitch: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let internal_category = super::world::from_wit_sound_category(category);
            let pos = player.position();
            player.play_custom_sound(&sound_name, internal_category, &pos, volume, pitch);
            Ok(())
        })
        .await?
    }

    async fn play_custom_sound_at(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        pos: sculith::plugin::common::Position,
        sound_name: String,
        category: sculith::plugin::sounds::SoundCategory,
        volume: f32,
        pitch: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let internal_category = super::world::from_wit_sound_category(category);
            player.play_custom_sound(
                &sound_name,
                internal_category,
                &sculith_util::math::vector3::Vector3::new(pos.0, pos.1, pos.2),
                volume,
                pitch,
            );
            Ok(())
        })
        .await?
    }

    async fn stop_custom_sound(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        sound_name: Option<String>,
        category: Option<sculith::plugin::sounds::SoundCategory>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let sound_rl = sound_name
                .as_deref()
                .map(sculith_util::resource_location::ResourceLocation::from);
            let cat = category.map(super::world::from_wit_sound_category);
            player.stop_sound(sound_rl, cat);
            Ok(())
        })
        .await?
    }

    async fn stop_all_sounds(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            player.stop_sound(None, None);
            Ok(())
        })
        .await?
    }

    async fn perform_command(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        command: String,
    ) -> wasmtime::Result<bool> {
        let (player, server) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
            ))
        })?;

        let command_str = command.strip_prefix('/').unwrap_or(&command);
        let dispatcher = server.command_dispatcher.load();
        let source = player.get_command_source(&server);
        dispatcher.handle_command(&source, command_str);
        Ok(true)
    }

    async fn chat(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        message: String,
    ) -> wasmtime::Result<()> {
        let (player, server) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
            ))
        })?;

        if let Some(command) = message.strip_prefix('/') {
            let dispatcher = server.command_dispatcher.load();
            let source = player.get_command_source(&server);
            dispatcher.handle_command(&source, command);
        } else {
            let config = &server.advanced_config;
            let decorated = sculith_util::text::TextComponent::chat_decorated(
                &config.chat.format,
                &player.gameprofile.name,
                &message,
            );
            server.broadcast_message(
                &decorated,
                &sculith_util::text::TextComponent::text(player.gameprofile.name.clone()),
                0,
                None,
            );
        }
        Ok(())
    }

    async fn send_equipment_change(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        entity_id: u32,
        slot: sculith::plugin::world::EquipmentSlot,
        item: Option<Resource<WitHostItemStack>>,
    ) -> wasmtime::Result<()> {
        let stack = if let Some(stack_res) = item {
            accessor.take_res(stack_res)?.lock().await.clone()
        } else {
            sculith_data::item_stack::ItemStack::EMPTY.clone()
        };
        let player = accessor.get_res(&player)?;
        let slot = crate::living_entity::from_wit_equipment_slot(slot);
        let equipment = vec![(
            slot.discriminant(),
            sculith_protocol::codec::item_stack_seralizer::ItemStackSerializer::from(stack),
        )];
        let packet = sculith_protocol::java::client::play::CSetEquipment::new(
            sculith_protocol::codec::var_int::VarInt(entity_id as i32),
            equipment,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }
    async fn set_item_in_hand(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        hand: sculith::plugin::common::Hand,
        stack: Option<Resource<WitHostItemStack>>,
    ) -> wasmtime::Result<()> {
        let stack = if let Some(stack_res) = stack {
            accessor.take_res(stack_res)?.lock().await.clone()
        } else {
            sculith_data::item_stack::ItemStack::EMPTY.clone()
        };
        let player = accessor.get_res(&player)?;

        let hand = from_wasm_hand(hand);
        let slot = match hand {
            sculith_util::Hand::Right => player.inventory().get_selected_slot() as usize,
            sculith_util::Hand::Left => PlayerInventory::OFF_HAND_SLOT,
        };

        player.inventory().set_stack(slot, stack.clone());
        player.sync_hand_slot(slot, stack);

        Ok(())
    }

    async fn set_inventory_item(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        slot: u8,
        stack: Option<Resource<WitHostItemStack>>,
    ) -> wasmtime::Result<()> {
        let stack = if let Some(stack_res) = stack {
            accessor.take_res(stack_res)?.lock().await.clone()
        } else {
            sculith_data::item_stack::ItemStack::EMPTY.clone()
        };
        let player = accessor.get_res(&player)?;

        player.inventory().set_stack(slot as usize, stack.clone());

        player.sync_hand_slot(slot as usize, stack);

        Ok(())
    }

    async fn schedule_inventory_edit(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        slot: u8,
        expected: Option<Resource<WitHostItemStack>>,
        replacement: Option<Resource<WitHostItemStack>>,
    ) -> wasmtime::Result<Option<Resource<InventoryEdit>>> {
        use sculith_data::item_stack::ItemStack;

        let expected = if let Some(expected) = expected {
            accessor.take_res(expected)?.lock().await.clone()
        } else {
            ItemStack::EMPTY.clone()
        };
        let replacement = if let Some(replacement) = replacement {
            accessor.take_res(replacement)?.lock().await.clone()
        } else {
            ItemStack::EMPTY.clone()
        };
        accessor
            .get_res(&player)?
            .schedule_inventory_edit(slot, expected, replacement)
            .map(|edit| accessor.add_res(edit))
            .transpose()
    }

    async fn damage_item_in_slot(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        slot: sculith::plugin::world::EquipmentSlot,
        amount: i32,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        let internal_slot = crate::living_entity::from_wit_equipment_slot(slot);
        run_blocking(accessor, move || {
            let Some(slot_index) = player.inventory().equipment_slot_index(&internal_slot) else {
                return false;
            };
            let was_empty = player.inventory().get_slot(slot_index).is_empty();
            if was_empty {
                return false;
            }
            player.damage_item_in_slot(&internal_slot, amount);
            player.inventory().get_slot(slot_index).is_empty()
        })
        .await
    }

    async fn damage_held_item(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        amount: i32,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            let slot_index = player.inventory().get_selected_slot() as usize;
            if player.inventory().get_slot(slot_index).is_empty() {
                return false;
            }
            player.damage_held_item(amount);
            player.inventory().get_slot(slot_index).is_empty()
        })
        .await
    }

    async fn damage_item_stack(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        item: Resource<WitHostItemStack>,
        amount: i32,
    ) -> wasmtime::Result<bool> {
        let stack_arc = accessor.get_res(&item)?;
        let mut stack_clone = stack_arc.lock().await.clone();
        let player = accessor.get_res(&player)?;
        let (result, updated_stack) = run_blocking(accessor, move || {
            let res = player.damage_item_stack(&mut stack_clone, amount);
            (res, stack_clone)
        })
        .await?;
        if result != sculith_data::item_stack::DamageResult::Untouched {
            *stack_arc.lock().await = updated_stack;
        }
        Ok(result == sculith_data::item_stack::DamageResult::Broken)
    }

    async fn break_block(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        pos: sculith::plugin::world::BlockPos,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        let internal_pos = sculith_util::math::position::BlockPos::new(pos.x, pos.y, pos.z);
        run_blocking(accessor, move || player.break_block(&internal_pos)).await
    }

    async fn swing_hand(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        hand: sculith::plugin::common::Hand,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        let internal_hand = from_wasm_hand(hand);
        run_blocking(accessor, move || {
            player.swing_hand(internal_hand, true);
        })
        .await
    }

    async fn set_ender_chest_item(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        slot: u8,
        stack: Option<Resource<WitHostItemStack>>,
    ) -> wasmtime::Result<()> {
        let stack = if let Some(stack_res) = stack {
            accessor.take_res(stack_res)?.lock().await.clone()
        } else {
            sculith_data::item_stack::ItemStack::EMPTY.clone()
        };
        let player = accessor.get_res(&player)?;

        let ec = player.ender_chest_inventory();
        ec.set_stack(slot as usize, stack.clone());

        // If the player currently has their ender chest screen open, sync slot
        let sync_id = {
            let screen_handler_arc = player.current_screen_handler.lock_ignore_poison().clone();
            let handler = screen_handler_arc.lock_ignore_poison();
            if let Some(generic) = handler
                .as_any()
                .downcast_ref::<GenericContainerScreenHandler>()
                && generic.inventory.as_any().is::<EnderChestInventory>()
            {
                Some(handler.sync_id())
            } else {
                None
            }
        };
        if let Some(sync_id) = sync_id {
            let stack_serializer = ItemStackSerializer::from(stack);
            let packet = CSetContainerSlot::new(sync_id as i8, 0, slot as i16, &stack_serializer);
            player.send_client_packet(&packet).await;
        }

        Ok(())
    }

    async fn clear_ender_chest(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        let ec = player.ender_chest_inventory();
        ec.clear();

        // If the player currently has their ender chest screen open, sync all slots
        let sync_id = {
            let screen_handler_arc = player.current_screen_handler.lock_ignore_poison().clone();
            let handler = screen_handler_arc.lock_ignore_poison();
            if let Some(generic) = handler
                .as_any()
                .downcast_ref::<GenericContainerScreenHandler>()
                && generic.inventory.as_any().is::<EnderChestInventory>()
            {
                Some(handler.sync_id())
            } else {
                None
            }
        };
        if let Some(sync_id) = sync_id {
            let empty_serializer =
                ItemStackSerializer::from(sculith_data::item_stack::ItemStack::EMPTY.clone());
            for slot in 0..27 {
                let packet =
                    CSetContainerSlot::new(sync_id as i8, 0, slot as i16, &empty_serializer);
                player.send_client_packet(&packet).await;
            }
        }

        Ok(())
    }

    async fn delete_message_by_signature(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        signature: Vec<u8>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        if let Some(client) = player.client.java() {
            let packet =
                sculith_protocol::java::client::play::CDeleteChat::from_signature(&signature);
            client.try_send_packet(&packet);
        }
        Ok(())
    }

    async fn delete_message_by_id(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        signature_id: i32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        if let Some(client) = player.client.java() {
            let packet =
                sculith_protocol::java::client::play::CDeleteChat::from_cache_id(signature_id);
            client.try_send_packet(&packet);
        }
        Ok(())
    }

    async fn transfer(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        host: String,
        port: u16,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
            client.try_send_packet(&sculith_protocol::java::client::play::CTransfer::new(
                &host,
                sculith_protocol::codec::var_int::VarInt(i32::from(port)),
            ));
        }
        Ok(())
    }

    async fn open_ender_chest(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || {
            player.open_ender_chest();
        })
        .await
    }

    async fn set_gamemode(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        mode: sculith::plugin::common::GameMode,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        let mode = from_wasm_game_mode(mode);

        run_blocking(accessor, move || player.set_gamemode(mode)).await
    }

    async fn set_permission_level(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        level: sculith::plugin::permission::PermissionLevel,
    ) -> wasmtime::Result<()> {
        let (player, server) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
            ))
        })?;
        let level = from_wit_permission_level(level);

        run_blocking(accessor, move || {
            let command_dispatcher = server.command_dispatcher.load();
            player.set_permission_lvl(&server, level, &command_dispatcher);
        })
        .await
    }

    async fn has_permission(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        node: String,
    ) -> wasmtime::Result<bool> {
        let (player, server) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
            ))
        })?;

        run_blocking(accessor, move || player.has_permission(&server, &node)).await
    }

    async fn add_effect(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        effect: sculith::plugin::status_effect::StatusEffectInstance,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        let effect_type = super::status_effect::from_wasm_status_effect_type(effect.effect_type);
        let Some(status_effect) =
            sculith_data::effect::StatusEffect::from_name(effect_type.to_name())
        else {
            return Ok(());
        };
        let effect = sculith_data::potion::Effect {
            effect_type: status_effect,
            duration: effect.duration as i32,
            amplifier: effect.amplifier,
            ambient: effect.ambient,
            show_particles: effect.show_particles,
            show_icon: effect.show_icon,
            blend: false,
        };

        run_blocking(accessor, move || player.add_effect(effect)).await
    }

    async fn add_post_effect(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        effect: String,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        Ok(player.add_post_effect(effect))
    }

    async fn remove_post_effect(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        effect: String,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        Ok(player.remove_post_effect(&effect))
    }

    async fn clear_post_effects(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<u32> {
        let player = accessor.get_res(&player)?;
        Ok(player.clear_post_effects() as u32)
    }

    async fn send_post_effects(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        player.send_post_effects();
        Ok(())
    }

    async fn heal(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        amount: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.heal(amount)).await
    }

    async fn damage(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        amount: f32,
        damage_type: WitDamageType,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        let damage_type = from_wit_damage_type(damage_type);

        run_blocking(accessor, move || {
            player.damage(&*player, amount, damage_type);
        })
        .await
    }

    async fn kill(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.kill()).await
    }

    async fn teleport(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        position: sculith::plugin::common::Position,
        yaw: Option<f32>,
        pitch: Option<f32>,
        world: Resource<World>,
    ) -> wasmtime::Result<()> {
        let (player, world) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((state.get(&player)?.clone(), state.take(world)?))
        })?;
        let position = from_wasm_position(position);

        run_blocking(accessor, move || {
            player.teleport(position, yaw, pitch, world);
        })
        .await
    }

    async fn teleport_world(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        world: Resource<World>,
        position: sculith::plugin::common::Position,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) -> wasmtime::Result<()> {
        let (player, world) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((state.get(&player)?.clone(), state.take(world)?))
        })?;
        player.request_world_teleport(world, from_wasm_position(position), yaw, pitch);
        Ok(())
    }

    async fn respawn(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        accessor.get_res(&player)?.request_respawn();
        Ok(())
    }

    async fn open_gui(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        gui: Resource<sculith::plugin::gui::Gui>,
    ) -> wasmtime::Result<()> {
        let (player, gui) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let gui = state.take(gui)?;
            Ok((state.get(&player)?.clone(), gui))
        })?;

        let (window_type, inventory, allow_grab_items, allow_put_items, title) = (async move {
            let gui = gui.lock().await;
            (
                gui.window_type,
                gui.inventory.clone(),
                gui.allow_grab_items,
                gui.allow_put_items,
                gui.title.clone(),
            )
        })
        .await;

        run_blocking(accessor, move || {
            player.increment_screen_handler_sync_id();
            let sync_id = player.screen_handler_sync_id.load(Ordering::Relaxed);
            let screen_handler: Arc<
                std::sync::Mutex<dyn sculith_inventory::screen_handler::ScreenHandler>,
            > = Arc::new(std::sync::Mutex::new(PluginScreenHandler::new(
                sync_id,
                window_type,
                player.inventory(),
                &inventory,
                allow_grab_items,
                allow_put_items,
            )));
            player.open_handled_screen_direct(screen_handler, &title);
        })
        .await
    }

    async fn close_inventory(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            player.close_handled_screen();
        })
        .await
    }

    async fn drop_held_item(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        drop_all: bool,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            player.drop_held_item(drop_all);
        })
        .await
    }

    async fn drop_item(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        item: Resource<WitHostItemStack>,
    ) -> wasmtime::Result<()> {
        let stack = accessor.take_res(item)?.lock().await.clone();
        if stack.is_empty() {
            return Ok(());
        }
        let player = accessor.get_res(&player)?;
        run_blocking(accessor, move || {
            player.drop_item(stack);
        })
        .await
    }

    async fn ban(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        options: sculith::plugin::player::BanPlayerOptions,
    ) -> wasmtime::Result<()> {
        let sculith::plugin::player::BanPlayerOptions {
            reason,
            source,
            expires_at_utc,
            duration_seconds,
            kick_if_online,
            log_to_console,
        } = options;
        let (player, server, reason) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
                reason.map(|t| state.take(t)).transpose()?,
            ))
        })?;
        let expires = parse_ban_expiry(expires_at_utc, duration_seconds);

        run_blocking(accessor, move || {
            player.ban_explicit(
                &server,
                reason,
                source,
                expires,
                kick_if_online,
                log_to_console,
            );
        })
        .await
    }

    async fn ban_ip(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        options: sculith::plugin::player::BanIpOptions,
    ) -> wasmtime::Result<()> {
        let sculith::plugin::player::BanIpOptions {
            reason,
            source,
            expires_at_utc,
            duration_seconds,
            kick_matching_players,
            log_to_console,
        } = options;
        let (player, server, reason) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            Ok((
                state.get(&player)?.clone(),
                state.require_server().cloned()?,
                reason.map(|t| state.take(t)).transpose()?,
            ))
        })?;
        let expires = parse_ban_expiry(expires_at_utc, duration_seconds);

        run_blocking(accessor, move || {
            player.ban_ip_explicit(
                &server,
                reason,
                source,
                expires,
                kick_matching_players,
                log_to_console,
            );
        })
        .await
    }

    async fn set_food_level(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        level: u8,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.set_food_level(level)).await
    }

    async fn set_experience_level(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        level: i32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.set_experience_level(level, true)).await
    }

    async fn set_experience_progress(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        progress: f32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || {
            player.set_experience_progress_value(progress);
        })
        .await
    }

    async fn set_experience_points(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        points: i32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || {
            player.set_experience_points_value(points);
        })
        .await
    }

    async fn add_experience_levels(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        levels: i32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.add_experience_levels(levels)).await
    }

    async fn add_experience_points(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        points: i32,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        run_blocking(accessor, move || player.add_experience_points(points)).await
    }

    async fn award_advancement_criterion(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        advancement_id: String,
        criterion: String,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(false);
        };

        run_blocking(accessor, move || {
            let result = {
                let mut guard = player.advancements.lock_ignore_poison();
                guard.award(advancement, &criterion)
            };

            PlayerAdvancement::finish_award(&player, advancement, result);
            if result.awarded() {
                let mut guard = player.advancements.lock_ignore_poison();
                guard.flush_dirty(&player, true);
            }
            result.awarded()
        })
        .await
    }

    async fn award_advancement(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<Player>,
        advancement_id: String,
    ) -> wasmtime::Result<bool> {
        let player = accessor.get_res(&player)?;
        let Some(advancement) = crate::advancement::find_advancement(&advancement_id) else {
            return Ok(false);
        };

        run_blocking(accessor, move || {
            let result = {
                let mut guard = player.advancements.lock_ignore_poison();
                let progress = guard.progress.get_mut_or_start_progress(advancement);
                if progress.is_done() {
                    return false;
                }
                let remaining: Vec<Arc<str>> = progress.get_remaining_criteria().collect();
                let mut result = AdvancementAward::default();
                for criterion in remaining {
                    result = result.combine(guard.award(advancement, &criterion));
                }
                result
            };

            PlayerAdvancement::finish_award(&player, advancement, result);
            if result.awarded() {
                let mut guard = player.advancements.lock_ignore_poison();
                guard.flush_dirty(&player, true);
            }
            result.awarded()
        })
        .await
    }
}

impl sculith::plugin::player::HostJavaPlayer for PluginHostState {
    fn get_version(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<sculith::plugin::player::JavaMinecraftVersion> {
        let player = self.get(&player)?.clone();

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        Ok(to_wasm_java_version(client.version.load()))
    }

    fn get_protocol_version(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<u32> {
        let player = self.get(&player)?;
        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a Java player"))?;
        Ok(u32::try_from(client.version.load().protocol_version()).unwrap_or(0))
    }

    fn get_connection_id(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<u64> {
        let player = self.get(&player)?.clone();

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        Ok(client.id)
    }

    fn send_raw_packet(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        packet_id: i32,
        payload: Vec<u8>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        client.try_enqueue_raw_packet_direct(packet_id, &payload);
        Ok(())
    }

    fn get_brand(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<String> {
        let player = self.get(&player)?.clone();

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        Ok(client.brand.load().as_ref().clone().unwrap_or_default())
    }

    fn get_server_address(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<String> {
        let player = self.get(&player)?.clone();

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        Ok(client.server_address.clone())
    }

    fn get_settings(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<sculith::plugin::player::JavaPlayerSettings> {
        let player = self.get(&player)?.clone();

        let config = player.config.load();
        let mask = config.skin_parts;
        let mut parts = SkinParts::empty();
        if mask & 0x01 != 0 {
            parts |= SkinParts::CAPE;
        }
        if mask & 0x02 != 0 {
            parts |= SkinParts::JACKET;
        }
        if mask & 0x04 != 0 {
            parts |= SkinParts::LEFT_SLEEVE;
        }
        if mask & 0x08 != 0 {
            parts |= SkinParts::RIGHT_SLEEVE;
        }
        if mask & 0x10 != 0 {
            parts |= SkinParts::LEFT_PANTS_LEG;
        }
        if mask & 0x20 != 0 {
            parts |= SkinParts::RIGHT_PANTS_LEG;
        }
        if mask & 0x40 != 0 {
            parts |= SkinParts::HAT;
        }

        Ok(sculith::plugin::player::JavaPlayerSettings {
            locale: config.locale.clone(),
            view_distance: config.view_distance.get(),
            chat_mode: to_wasm_chat_mode(&config.chat_mode),
            chat_colors: config.chat_colors,
            skin_parts: parts,
            main_hand: match config.main_hand {
                sculith_util::Hand::Left => sculith::plugin::common::Hand::Left,
                sculith_util::Hand::Right => sculith::plugin::common::Hand::Right,
            },
            text_filtering: config.text_filtering,
            server_listing: config.server_listing,
        })
    }

    fn get_scoreboard(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<Resource<sculith::plugin::scoreboard::Scoreboard>> {
        let player = self.get(&player)?.clone();
        self.add(sculith_wasm_host_common::state::ScoreboardProvider::Player(
            player,
        ))
    }

    fn reset_scoreboard(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();
        player.reset_scoreboard();
        Ok(())
    }

    fn send_game_event(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        event: sculith::plugin::player::ClientGameEvent,
        value: f32,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();

        let internal_event = from_wit_client_game_event(event);
        player.send_game_event(internal_event, value);
        Ok(())
    }

    fn send_entity_status(
        &mut self,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        entity_id: i32,
        status: sculith::plugin::entity_statuses::EntityStatus,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();

        // SAFETY: The WIT enum variants and discriminants are 1:1 generated from entity_statuses.json
        let internal_status: sculith_data::entity_status::EntityStatus =
            unsafe { std::mem::transmute(status as u8) };
        let packet = sculith_protocol::java::client::play::CEntityStatus::new(
            entity_id,
            internal_status as u8 as i8,
        );
        player.try_send_client_packet(&packet);
        Ok(())
    }

    fn drop(&mut self, rep: Resource<sculith::plugin::player::JavaPlayer>) -> wasmtime::Result<()> {
        self.drop(rep)
    }
}

/// `false` when the packet holds a value that does not fit into its field.
fn enqueue_java_packet(
    client: &sculith_core::net::java::JavaClient,
    packet: &sculith::plugin::java_packets::ClientboundPacket,
) -> bool {
    let version = client.version.load().native_codec();
    let Some(bytes) = crate::generated_packets::serialize_java_packet(packet, version) else {
        return false;
    };
    client.try_enqueue_packet_data(bytes);
    true
}

impl sculith::plugin::player::HostJavaPlayerWithStore<PluginHostState>
    for HasSelf<PluginHostState>
{
    async fn send_packet(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        packet: sculith::plugin::java_packets::ClientboundPacket,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        let client = player
            .client
            .java()
            .ok_or_else(|| wasmtime::Error::msg("Not a java player"))?;
        if !enqueue_java_packet(client, &packet) {
            accessor.with(|mut host| host.get().report_dropped_packet("Java"));
        }
        Ok(())
    }

    async fn send_custom_payload(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        channel: String,
        data: Vec<u8>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?.clone();

        if let sculith_core::net::ClientPlatform::Java(_) = player.client.as_ref() {
            player
                .send_client_packet(&sculith_protocol::java::client::play::CCustomPayload::new(
                    &channel, &data,
                ))
                .await;
        }
        Ok(())
    }

    async fn send_resource_pack(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        pack: sculith::plugin::player::JavaResourcePack,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        let uuid = Uuid::from_wit(&pack.id);
        let prompt_message = pack
            .prompt_message
            .map(|t| accessor.take_res(t))
            .transpose()?;

        if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
            client.try_send_packet(
                &sculith_protocol::java::client::play::CAddResourcePack::new(
                    &uuid,
                    &pack.url,
                    &pack.hash,
                    pack.forced,
                    prompt_message,
                ),
            );
        }
        Ok(())
    }

    async fn remove_resource_pack(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        id: sculith::plugin::uuid::Uuid,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        let uuid = Uuid::from_wit(&id);

        if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
            client.try_send_packet(
                &sculith_protocol::java::client::play::CRemoveResourcePack::new(Some(&uuid)),
            );
        }
        Ok(())
    }

    async fn clear_resource_packs(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?;

        if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
            client.try_send_packet(
                &sculith_protocol::java::client::play::CRemoveResourcePack::new(None),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn show_dialog(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        dialog: Dialog,
    ) -> wasmtime::Result<()> {
        let (player, protocol_dialog) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let player = state.get(&player)?.clone();
            let protocol_dialog = super::events::dialog::protocol_dialog_from_wasm(state, &dialog);
            Ok((player, protocol_dialog))
        })?;

        let operation = async move {
            if let Some(server) = player.world().server.upgrade() {
                let mut event =
                    sculith_core::plugin::api::events::dialog::dialog_show::DialogShowEvent::new(
                        player.clone(),
                        protocol_dialog.clone(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
                if event.cancelled {
                    return Ok(());
                }
            }

            if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
                match client.connection_state.load() {
                    sculith_protocol::ConnectionState::Config => {
                        client.try_send_packet(
                            &sculith_protocol::java::client::config::CConfigShowDialog::new(
                                sculith_protocol::IdOr::Value(DialogNBT::from_dialog(
                                    &protocol_dialog,
                                )),
                            ),
                        );
                    }
                    sculith_protocol::ConnectionState::Play => {
                        client.try_send_packet(
                            &sculith_protocol::java::client::play::CPlayShowDialog::new(
                                sculith_protocol::IdOr::Value(DialogNBT::from_dialog(
                                    &protocol_dialog,
                                )),
                            ),
                        );
                    }
                    _ => {}
                }
            }

            Ok(())
        };

        in_active_context(accessor, operation).await?
    }

    async fn clear_dialog(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
    ) -> wasmtime::Result<()> {
        let player = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let player = state.get(&player)?.clone();
            Ok(player)
        })?;

        let operation = async move {
            if let Some(server) = player.world().server.upgrade() {
                let mut event =
                    sculith_core::plugin::api::events::dialog::dialog_clear::DialogClearEvent::new(
                        player.clone(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
                if event.cancelled {
                    return Ok(());
                }
            }

            if let sculith_core::net::ClientPlatform::Java(client) = player.client.as_ref() {
                match client.connection_state.load() {
                    sculith_protocol::ConnectionState::Config => {
                        client.try_send_packet(
                            &sculith_protocol::java::client::config::CConfigClearDialog::new(),
                        );
                    }
                    sculith_protocol::ConnectionState::Play => {
                        client.try_send_packet(
                            &sculith_protocol::java::client::play::CPlayClearDialog::new(),
                        );
                    }
                    _ => {}
                }
            }

            Ok(())
        };

        in_active_context(accessor, operation).await?
    }

    async fn kick(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::JavaPlayer>,
        options: sculith::plugin::player::JavaKickOptions,
    ) -> wasmtime::Result<()> {
        let (player, reason) = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let player = state.get(&player)?.clone();
            let reason = state.take(options.reason)?;
            Ok((player, reason))
        })?;

        if options.log_to_console {
            tracing::info!(
                "Kicking Java player {} ({}): {}",
                player.gameprofile.name,
                player.gameprofile.id,
                reason.clone().to_pretty_console()
            );
        }

        let operation = async move {
            if let Some(server) = player.world().server.upgrade()
                && let Some(player_arc) = player.world().get_player_by_uuid(player.gameprofile.id)
            {
                let mut event =
                    sculith_core::plugin::api::events::player::player_kick::PlayerKickEvent::new(
                        player_arc,
                        reason.clone().to_pretty_console(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
                if event.cancelled {
                    return Ok(());
                }
            }

            let send_packet = options.teardown_policy
                != sculith::plugin::player::SocketTeardownPolicy::DropConnection;
            if let sculith_core::net::ClientPlatform::Java(java) = player.client.as_ref() {
                java.kick_explicit(&reason, send_packet).await;
            }

            Ok(())
        };

        in_active_context(accessor, operation).await?
    }
}

impl sculith::plugin::player::HostBedrockPlayer for PluginHostState {
    fn get_version(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<sculith::plugin::player::BedrockMinecraftVersion> {
        let player = self.get(&player)?;

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            Ok(to_wasm_bedrock_version(client.version.load()))
        } else {
            Ok(sculith::plugin::player::BedrockMinecraftVersion::Unknown)
        }
    }

    fn get_protocol_version(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<u32> {
        let player = self.get(&player)?;

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            Ok(client.protocol_version.load(Ordering::Relaxed))
        } else {
            Ok(0)
        }
    }

    fn get_connection_id(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<u64> {
        let player = self.get(&player)?;

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            Ok(client.id)
        } else {
            Ok(0)
        }
    }

    fn send_raw_packet(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        packet_id: u16,
        payload: Vec<u8>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            client.try_enqueue_raw_packet_direct(packet_id, &payload);
        }
        Ok(())
    }

    fn get_ability(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        ability: sculith::plugin::player::BedrockAbility,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?.clone();

        let ability = from_wasm_bedrock_ability(ability);
        let abilities = player.abilities.lock_ignore_poison();

        match ability {
            sculith_protocol::bedrock::client::update_abilities::Ability::Build
            | sculith_protocol::bedrock::client::update_abilities::Ability::Mine => {
                Ok(abilities.allow_modify_world)
            }
            sculith_protocol::bedrock::client::update_abilities::Ability::Invulnerable => {
                Ok(abilities.invulnerable)
            }
            sculith_protocol::bedrock::client::update_abilities::Ability::Flying => {
                Ok(abilities.flying)
            }
            sculith_protocol::bedrock::client::update_abilities::Ability::MayFly => {
                Ok(abilities.allow_flying)
            }
            sculith_protocol::bedrock::client::update_abilities::Ability::Instabuild => {
                Ok(abilities.creative)
            }
            _ => Ok(false), // Most Bedrock-specific abilities aren't tracked in generic Abilities struct yet
        }
    }

    fn set_ability(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        ability: sculith::plugin::player::BedrockAbility,
        value: bool,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();

        let ability = from_wasm_bedrock_ability(ability);
        {
            let mut abilities = player.abilities.lock_ignore_poison();
            match ability {
                sculith_protocol::bedrock::client::update_abilities::Ability::Build
                | sculith_protocol::bedrock::client::update_abilities::Ability::Mine => {
                    abilities.allow_modify_world = value;
                }
                sculith_protocol::bedrock::client::update_abilities::Ability::Invulnerable => {
                    abilities.invulnerable = value;
                }
                sculith_protocol::bedrock::client::update_abilities::Ability::Flying => {
                    abilities.flying = value;
                }
                sculith_protocol::bedrock::client::update_abilities::Ability::MayFly => {
                    abilities.allow_flying = value;
                }
                sculith_protocol::bedrock::client::update_abilities::Ability::Instabuild => {
                    abilities.creative = value;
                }
                _ => {} // Not supported yet
            }
        };
        player.send_abilities_update();
        Ok(())
    }

    fn get_status_flag(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        flag: sculith::plugin::player::BedrockStatusFlag,
    ) -> wasmtime::Result<bool> {
        let player = self.get(&player)?.clone();

        let flag_index = from_wasm_bedrock_status_flag(flag);
        if flag_index < 64 {
            let flags = player
                .living_entity
                .entity
                .bedrock_flags
                .load(Ordering::Relaxed);
            Ok((flags & (1 << flag_index)) != 0)
        } else {
            let flags = player
                .living_entity
                .entity
                .bedrock_flags_two
                .load(Ordering::Relaxed);
            Ok((flags & (1 << (flag_index - 64))) != 0)
        }
    }

    fn get_settings(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<sculith::plugin::player::BedrockPlayerSettings> {
        let player = self.get(&player)?.clone();

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            let data = client.client_data.load();
            (**data).as_ref().map_or_else(
                || Err(wasmtime::Error::msg("client data not available")),
                |data| {
                    Ok(sculith::plugin::player::BedrockPlayerSettings {
                        game_version: data.game_version.clone(),
                        device_os: to_wasm_bedrock_device_os(data.device_os),
                        device_id: data.device_id.clone(),
                        device_model: data.device_model.clone(),
                        language_code: data.language_code.clone(),
                        current_input_mode: to_wasm_bedrock_input_mode(data.current_input_mode),
                        default_input_mode: to_wasm_bedrock_input_mode(data.default_input_mode),
                        ui_profile: to_wasm_bedrock_ui_profile(data.ui_profile),
                        gui_scale: data.gui_scale,
                        is_editor_mode: data.client_is_editor_capable,
                        max_view_distance: data.max_view_distance,
                        memory_tier: data.memory_tier,
                        graphics_mode: to_wasm_bedrock_graphics_mode(data.graphics_mode),
                        playfab_id: data.play_fab_id.clone(),
                        client_random_id: data.client_random_id,
                        platform_offline_id: data.platform_offline_id.clone(),
                        platform_online_id: data.platform_online_id.clone(),
                        skin_id: data.skin_id.clone(),
                        arm_size: data.arm_size.clone(),
                        is_persona_skin: data.persona_skin,
                        is_premium_skin: data.premium_skin,
                        is_trusted_skin: data.trusted_skin,
                    })
                },
            )
        } else {
            Err(wasmtime::Error::msg("not a bedrock player"))
        }
    }

    fn get_scoreboard(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<Resource<sculith::plugin::scoreboard::BedrockScoreboard>> {
        let player = self.get(&player)?.clone();
        self.add(player)
    }

    fn reset_scoreboard(
        &mut self,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<()> {
        let player = self.get(&player)?.clone();
        player.reset_scoreboard();
        Ok(())
    }

    fn drop(
        &mut self,
        rep: Resource<sculith::plugin::player::BedrockPlayer>,
    ) -> wasmtime::Result<()> {
        self.drop(rep)
    }
}

impl sculith::plugin::player::HostBedrockPlayerWithStore<PluginHostState>
    for HasSelf<PluginHostState>
{
    async fn set_status_flag(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        flag: sculith::plugin::player::BedrockStatusFlag,
        value: bool,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?.clone();

        let flag_index = from_wasm_bedrock_status_flag(flag);
        if flag_index < 64 {
            let mut flags = player
                .living_entity
                .entity
                .bedrock_flags
                .load(Ordering::Relaxed);
            if value {
                flags |= 1 << flag_index;
            } else {
                flags &= !(1 << flag_index);
            }
            player
                .living_entity
                .entity
                .bedrock_flags
                .store(flags, Ordering::Relaxed);
        } else {
            let mut flags = player
                .living_entity
                .entity
                .bedrock_flags_two
                .load(Ordering::Relaxed);
            if value {
                flags |= 1 << (flag_index - 64);
            } else {
                flags &= !(1 << (flag_index - 64));
            }
            player
                .living_entity
                .entity
                .bedrock_flags_two
                .store(flags, Ordering::Relaxed);
        }

        let mut metadata = SyncedActorDataList(std::collections::HashMap::new());
        metadata.set(
            entity_data_key::FLAGS,
            MetadataValue::Int64(
                player
                    .living_entity
                    .entity
                    .bedrock_flags
                    .load(Ordering::Relaxed),
            ),
        );
        metadata.set(
            entity_data_key::FLAGS_TWO,
            MetadataValue::Int64(
                player
                    .living_entity
                    .entity
                    .bedrock_flags_two
                    .load(Ordering::Relaxed),
            ),
        );

        let packet = CSetActorData {
            target_runtime_id: VarULong(player.get_entity().entity_id as u64),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: std::collections::HashMap::new(),
                float_entries_list: std::collections::HashMap::new(),
            },
            tick: VarULong(0),
        };

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            client.send_packet(&packet).await;
        }

        Ok(())
    }

    async fn send_packet(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        packet: sculith::plugin::bedrock_packets::ClientboundPacket,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?.clone();

        if let Some(bytes) = crate::generated_packets::serialize_bedrock_packet(&packet) {
            player.client.send_packet_now_data(bytes).await;
        } else {
            accessor.with(|mut host| host.get().report_dropped_packet("Bedrock"));
        }
        Ok(())
    }

    async fn open_form(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        form: Form,
    ) -> wasmtime::Result<u32> {
        let player = accessor.get_res(&player)?.clone();

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            let locale_str = player.config.load().locale.clone();
            let locale = Locale::from_str(&locale_str).unwrap_or(Locale::EnUs);

            let (form_json, _) =
                match form {
                    Form::Simple(simple) => accessor
                        .with(|mut host| host.get().serialize_simple_form_v0_2(simple, locale)),
                    Form::Modal(modal) => accessor
                        .with(|mut host| host.get().serialize_modal_form_v0_2(modal, locale)),
                    Form::Custom(custom) => accessor
                        .with(|mut host| host.get().serialize_custom_form_v0_2(custom, locale)),
                };

            client
                .send_plugin_form(form_json)
                .await
                .map_err(wasmtime::Error::msg)
        } else {
            Ok(0)
        }
    }

    async fn send_resource_packs_info(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        info: sculith::plugin::player::BedrockResourcePacksInfo,
    ) -> wasmtime::Result<()> {
        let player = accessor.get_res(&player)?.clone();

        if let sculith_core::net::ClientPlatform::Bedrock(client) = player.client.as_ref() {
            let entries = info
                .packs
                .into_iter()
                .map(
                    |p| sculith_protocol::bedrock::client::resource_packs_info::PackInfoData {
                        pack_id_version: PackIdVersion::new(Uuid::from_wit(&p.id), p.version),
                        pack_size: p.size,
                        cdn_url: p.download_url,
                        content_key: p.content_key.unwrap_or_default(),
                        subpack_name: p.sub_pack_name.unwrap_or_default(),
                        content_identity: p.content_id.unwrap_or_default(),
                        has_scripts: p.has_scripts,
                        is_addon_pack: p.addon_pack,
                        is_ray_tracing_capable: p.rtx_enabled,
                    },
                )
                .collect();

            let world_template_id = info
                .world_template_id
                .map_or_else(uuid::Uuid::nil, |id| Uuid::from_wit(&id));

            let packs_info =
                sculith_protocol::bedrock::client::resource_packs_info::CResourcePacksInfo {
                    resource_pack_required: info.required,
                    has_addon_packs: info.has_addon_packs,
                    has_scripts: info.has_scripts,
                    force_disable_vibrant_visuals: info.is_vibrant_visuals_force_disabled,
                    world_template_id_and_version: PackIdVersion::new(
                        world_template_id,
                        info.world_template_version.unwrap_or_default(),
                    ),
                    resource_packs: entries,
                };

            client.send_packet(&packs_info).await;
        }
        Ok(())
    }
    async fn kick(
        accessor: &Accessor<PluginHostState, Self>,
        player: Resource<sculith::plugin::player::BedrockPlayer>,
        options: sculith::plugin::player::BedrockKickOptions,
    ) -> wasmtime::Result<()> {
        let player = accessor.with(|mut host| -> wasmtime::Result<_> {
            let state = host.get();
            let player = state.get(&player)?.clone();
            Ok(player)
        })?;

        let disconnect_reason = from_wasm_bedrock_disconnect_reason(options.reason);
        if options.log_to_console {
            tracing::info!(
                "Kicking Bedrock player {} ({}) [Reason: {:?}]: {}",
                player.gameprofile.name,
                player.gameprofile.id,
                disconnect_reason,
                options.message
            );
        }

        let operation = async move {
            if let Some(server) = player.world().server.upgrade()
                && let Some(player_arc) = player.world().get_player_by_uuid(player.gameprofile.id)
            {
                let mut event =
                    sculith_core::plugin::api::events::player::player_kick::PlayerKickEvent::new(
                        player_arc,
                        options.message.clone(),
                    );
                server.plugin_manager.fire(&server, &mut event).await;
                if event.cancelled {
                    return Ok(());
                }
            }

            let send_packet = options.teardown_policy
                != sculith::plugin::player::SocketTeardownPolicy::DropConnection;
            if let sculith_core::net::ClientPlatform::Bedrock(bedrock) = player.client.as_ref() {
                bedrock
                    .kick_explicit(
                        disconnect_reason,
                        options.message,
                        options.skip_message,
                        options.filtered_message,
                        send_packet,
                    )
                    .await;
            }

            Ok(())
        };

        in_active_context(accessor, operation).await?
    }
}

#[cfg(test)]
mod java_packet_tests {
    use super::enqueue_java_packet;
    use crate::sculith::plugin::java_packets::{CSetEntityMetadata, ClientboundPacket};
    use sculith_core::net::java::{JavaClient, pending::PendingConnection};
    use sculith_core::net::{GameProfile, PacketRateLimiter, PlayerConfig};
    use sculith_protocol::ConnectionState;
    use sculith_util::arc_cell::ArcCell;
    use sculith_util::version::JavaMinecraftVersion::{V_1_21_4, V_26_3, V_26_4, V_26_4_1};
    use std::sync::Weak;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use uuid::Uuid;

    #[tokio::test]
    async fn wasm_outline_uses_the_viewers_java_wire_format()
    -> Result<(), Box<dyn std::error::Error>> {
        let glow = ClientboundPacket::CSetEntityMetadata(CSetEntityMetadata {
            entity_id: 300,
            metadata: vec![0, 0, 0x40, 0xff],
        });
        // Non-native viewers enter their translation plugin in the 26.3 format.
        for (version, expected_id) in [
            (V_26_3, 0x65),
            (V_26_4, 0x66),
            (V_26_4_1, 0x66),
            (V_1_21_4, 0x65),
        ] {
            let (writer, mut peer) = tokio::io::duplex(32);
            let pending = PendingConnection::from_transport(
                Box::new(tokio::io::empty()),
                Box::new(writer),
                ([127, 0, 0, 1], 0).into(),
                1,
                PacketRateLimiter::new(false, 0.0, 0.0),
                Weak::new(),
            );
            pending.connection_state.store(ConnectionState::Play);
            pending.version.store(version);
            let profile = GameProfile {
                id: Uuid::nil(),
                name: "Outline".into(),
                properties: ArcCell::default(),
                profile_actions: None,
            };
            let mut client = JavaClient::from_pending(pending, profile, PlayerConfig::default());
            client.start_outgoing_packet_task();
            assert!(enqueue_java_packet(&client, &glow));
            client.flush_channel();

            let mut frame = [0; 8];
            tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut frame)).await??;
            assert_eq!(
                frame,
                [7, expected_id, 0xac, 2, 0, 0, 0x40, 0xff],
                "{version:?}"
            );
            client.close();
            client.await_tasks().await;
        }
        Ok(())
    }
}

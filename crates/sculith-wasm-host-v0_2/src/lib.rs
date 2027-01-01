#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::significant_drop_in_scrutinee)]
// Not warn event sending macros
#![allow(unused_labels, deprecated)]

use sculith_wasm_host_common::state::FromResource;

use crate::bindings::PluginPre;
use sculith_core::plugin::PluginMetadata;
use sculith_wasm_host_common::{
    concurrent_store::{CallClock, CallLimits, LegacySyncReentry},
    plugin::PluginInitError,
    state::PluginHostState,
};
use wasmtime::component::{Accessor, HasSelf, InstancePre, Linker, Resource};
use wasmtime::{Engine, Store};

mod bindings;

pub mod advancement;
pub mod block_entity;
pub mod boss_bar;
pub mod commands;
pub mod common;
pub mod context;
pub mod datapack;
pub mod display;
pub mod enchantment;
pub mod entity;
pub mod events;
pub mod forms;
pub mod gametest;
pub mod generated_packets;
pub mod gui;
pub mod i18n;
pub mod inventory;
pub mod ipc;
pub mod item_stack;
pub mod java_dialogs;
pub mod living_entity;
pub mod logging;
pub mod mob;
pub mod permission;
pub mod player;
pub mod recipe;
pub mod scheduler;
pub mod scoreboard;
pub mod server;
pub mod status_effect;
pub mod text;
pub mod uuid;
pub mod world;

pub use crate::bindings::{Plugin, sculith};

fn active_plugin(
    accessor: &Accessor<PluginHostState, HasSelf<PluginHostState>>,
) -> wasmtime::Result<std::sync::Arc<sculith_wasm_host_common::plugin::WasmPlugin>> {
    accessor.with(|mut host| {
        host.get()
            .plugin
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| wasmtime::Error::msg("Plugin instance not available"))
    })
}

/// Runs synchronous server work on Tokio's blocking pool without holding a store borrow
///
/// Callbacks from `operation` inherit the active guest call's chain and root admission
/// The reentry depth is checked before the operation is spawned
pub(crate) async fn run_blocking<R: Send + 'static>(
    accessor: &Accessor<PluginHostState, HasSelf<PluginHostState>>,
    operation: impl FnOnce() -> R + Send + 'static,
) -> wasmtime::Result<R> {
    active_plugin(accessor)?
        .store
        .spawn_blocking_in_active_context(operation)
        .await
}

/// Awaits host work with the active guest call's chain and root admission
///
/// Use this when the operation can call back into plugins so callbacks stay in the same chain
/// The reentry depth is checked before the future is polled
pub(crate) async fn in_active_context<R>(
    accessor: &Accessor<PluginHostState, HasSelf<PluginHostState>>,
    future: impl std::future::Future<Output = R>,
) -> wasmtime::Result<R> {
    active_plugin(accessor)?
        .store
        .in_active_context(future)
        .await
}

/// Resource-table access from an [`Accessor`] without holding the store borrow across an
/// `.await`.
pub(crate) trait AccessorExt {
    fn get_res<T: FromResource>(&self, res: &Resource<T>) -> wasmtime::Result<T::Internal>
    where
        T::Internal: Clone;
    fn take_res<T: FromResource>(&self, res: Resource<T>) -> wasmtime::Result<T::Internal>;
    fn add_res<T: FromResource>(&self, item: T::Internal) -> wasmtime::Result<Resource<T>>;
    fn server(&self) -> wasmtime::Result<std::sync::Arc<sculith_core::server::Server>>;
}

impl AccessorExt for Accessor<PluginHostState, HasSelf<PluginHostState>> {
    fn get_res<T: FromResource>(&self, res: &Resource<T>) -> wasmtime::Result<T::Internal>
    where
        T::Internal: Clone,
    {
        self.with(|mut host| host.get().get(res).cloned())
    }

    fn take_res<T: FromResource>(&self, res: Resource<T>) -> wasmtime::Result<T::Internal> {
        self.with(|mut host| host.get().take(res))
    }

    fn add_res<T: FromResource>(&self, item: T::Internal) -> wasmtime::Result<Resource<T>> {
        self.with(|mut host| host.get().add(item))
    }

    fn server(&self) -> wasmtime::Result<std::sync::Arc<sculith_core::server::Server>> {
        self.with(|mut host| host.get().require_server().cloned())
    }
}

/// Server access for synchronous host imports, which work on the host state directly instead of
/// through an [`Accessor`].
pub(crate) trait RequireServer {
    /// Borrows the server, failing if the host state has none set.
    fn require_server(&self) -> wasmtime::Result<&std::sync::Arc<sculith_core::server::Server>>;
}

impl RequireServer for PluginHostState {
    fn require_server(&self) -> wasmtime::Result<&std::sync::Arc<sculith_core::server::Server>> {
        self.server
            .as_ref()
            .ok_or_else(|| wasmtime::Error::msg("Server not available"))
    }
}

/// Locking for a standard [`Mutex`](std::sync::Mutex) that ignores poisoning.
///
/// Returns the guard even after a panic has poisoned the mutex
/// The protected data is left as the panicking thread left it, with no validation or repair
pub(crate) trait LockIgnorePoison<T: ?Sized> {
    /// Locks the mutex, taking the guard out of the poison error if it was poisoned.
    fn lock_ignore_poison(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T: ?Sized> LockIgnorePoison<T> for std::sync::Mutex<T> {
    fn lock_ignore_poison(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Locking for a standard [`RwLock`](std::sync::RwLock) that ignores poisoning, see
/// [`LockIgnorePoison`].
pub(crate) trait RwLockIgnorePoison<T: ?Sized> {
    /// Takes a read lock, taking the guard out of the poison error if it was poisoned.
    fn read_ignore_poison(&self) -> std::sync::RwLockReadGuard<'_, T>;

    /// Takes a write lock, taking the guard out of the poison error if it was poisoned.
    fn write_ignore_poison(&self) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockIgnorePoison<T> for std::sync::RwLock<T> {
    fn read_ignore_poison(&self) -> std::sync::RwLockReadGuard<'_, T> {
        self.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_ignore_poison(&self) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

mod resource_with {
    use super::sculith::plugin;
    use sculith_core::{
        command::CommandSender,
        entity::{EntityBase, player::Player},
        plugin::{Context, api::gui::PluginGui},
        server::{RecipeManager, Server},
        world::World,
    };
    use sculith_util::text::TextComponent;
    use sculith_wasm_host_common::{
        args::OwnedArg,
        state::{
            ChunkBuffer, FromResource, InventoryProvider, ScoreboardProvider, WasmCommand,
            WasmCommandNode,
        },
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Weak};
    use tokio::sync::Mutex;

    impl FromResource for plugin::server::Server {
        type Internal = Arc<Server>;
    }
    impl FromResource for plugin::context::Context {
        type Internal = Arc<Context>;
    }
    impl FromResource for plugin::player::Player {
        type Internal = Arc<Player>;
    }
    impl FromResource for plugin::player::InventoryEdit {
        type Internal = sculith_core::server::PlayerInventoryEditReceipt;
    }
    impl FromResource for plugin::player::JavaPlayer {
        type Internal = Arc<Player>;
    }
    impl FromResource for plugin::player::BedrockPlayer {
        type Internal = Arc<Player>;
    }
    impl FromResource for plugin::world::Entity {
        type Internal = Arc<dyn EntityBase>;
    }
    impl FromResource for plugin::world::World {
        type Internal = Arc<World>;
    }
    impl FromResource for plugin::world::BlockEdit {
        type Internal = sculith_core::server::BlockEditReceipt;
    }
    impl FromResource for plugin::world::Chunk {
        type Internal = (Arc<World>, Weak<sculith_world::chunk::ChunkData>);
    }
    impl FromResource for plugin::world::WorldBorder {
        type Internal = Arc<World>;
    }

    impl FromResource for plugin::scoreboard::Scoreboard {
        type Internal = ScoreboardProvider;
    }
    impl FromResource for plugin::scoreboard::BedrockScoreboard {
        type Internal = Arc<Player>;
    }
    impl FromResource for plugin::gui::Gui {
        type Internal = Arc<Mutex<PluginGui>>;
    }
    impl FromResource for plugin::boss_bar::BossBar {
        type Internal = Arc<Mutex<crate::boss_bar::PluginBossBar>>;
    }
    impl FromResource for plugin::text::TextComponent {
        type Internal = TextComponent;
    }
    impl FromResource for plugin::command::Command {
        type Internal = WasmCommand;
    }
    impl FromResource for plugin::command::CommandSender {
        type Internal = CommandSender;
    }
    impl FromResource for plugin::command::ConsumedArgs {
        type Internal = HashMap<String, OwnedArg>;
    }
    impl FromResource for plugin::command::CommandNode {
        type Internal = WasmCommandNode;
    }
    impl FromResource for plugin::item_stack::ItemStack {
        type Internal = Arc<Mutex<sculith_data::item_stack::ItemStack>>;
    }
    impl FromResource for plugin::recipe::RecipeManager {
        type Internal = Arc<RecipeManager>;
    }
    impl FromResource for plugin::enchantments::EnchantmentManager {
        type Internal = Arc<sculith_core::server::enchantment::EnchantmentManager>;
    }
    impl FromResource for plugin::server::OpManager {
        type Internal = Arc<Server>;
    }
    impl FromResource for plugin::server::BanManager {
        type Internal = Arc<Server>;
    }
    impl FromResource for plugin::server::WhitelistManager {
        type Internal = Arc<Server>;
    }
    impl FromResource for plugin::server::DatapackManager {
        type Internal = Arc<Server>;
    }

    #[allow(clippy::wildcard_imports)]
    mod block_entities {
        use super::super::sculith::plugin;
        use sculith_core::block::entities::*;
        use sculith_wasm_host_common::state::{ContainerBlockEntity, FromResource};
        use std::sync::Arc;

        impl FromResource for plugin::block_entity::BlockEntity {
            type Internal = Arc<dyn BlockEntity>;
        }
        impl FromResource for plugin::block_entity::BannerBlockEntity {
            type Internal = Arc<banner::BannerBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BarrelBlockEntity {
            type Internal = Arc<barrel::BarrelBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BeaconBlockEntity {
            type Internal = Arc<beacon::BeaconBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BedBlockEntity {
            type Internal = Arc<bed::BedBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BeehiveBlockEntity {
            type Internal = Arc<beehive::BeehiveBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BellBlockEntity {
            type Internal = Arc<bell::BellBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BlastingFurnaceBlockEntity {
            type Internal = Arc<blasting_furnace::BlastingFurnaceBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BrewingStandBlockEntity {
            type Internal = Arc<brewing_stand::BrewingStandBlockEntity>;
        }
        impl FromResource for plugin::block_entity::BrushableBlockBlockEntity {
            type Internal = Arc<brushable_block::BrushableBlockBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CalibratedSculkSensorBlockEntity {
            type Internal = Arc<calibrated_sculk_sensor::CalibratedSculkSensorBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CampfireBlockEntity {
            type Internal = Arc<campfire::CampfireBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ChestBlockEntity {
            type Internal = Arc<chest::ChestBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ChiseledBookshelfBlockEntity {
            type Internal = Arc<chiseled_bookshelf::ChiseledBookshelfBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CommandBlockEntity {
            type Internal = Arc<command_block::CommandBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ComparatorBlockEntity {
            type Internal = Arc<comparator::ComparatorBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ConduitBlockEntity {
            type Internal = Arc<conduit::ConduitBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CopperGolemStatueBlockEntity {
            type Internal = Arc<copper_golem_statue::CopperGolemStatueBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CrafterBlockEntity {
            type Internal = Arc<crafter::CrafterBlockEntity>;
        }
        impl FromResource for plugin::block_entity::CreakingHeartBlockEntity {
            type Internal = Arc<creaking_heart::CreakingHeartBlockEntity>;
        }
        impl FromResource for plugin::block_entity::DaylightDetectorBlockEntity {
            type Internal = Arc<daylight_detector::DaylightDetectorBlockEntity>;
        }
        impl FromResource for plugin::block_entity::DecoratedPotBlockEntity {
            type Internal = Arc<decorated_pot::DecoratedPotBlockEntity>;
        }
        impl FromResource for plugin::block_entity::DispenserBlockEntity {
            type Internal = Arc<dispenser::DispenserBlockEntity>;
        }
        impl FromResource for plugin::block_entity::DropperBlockEntity {
            type Internal = Arc<dropper::DropperBlockEntity>;
        }
        impl FromResource for plugin::block_entity::EnchantingTableBlockEntity {
            type Internal = Arc<enchanting_table::EnchantingTableBlockEntity>;
        }
        impl FromResource for plugin::block_entity::EnderChestBlockEntity {
            type Internal = Arc<ender_chest::EnderChestBlockEntity>;
        }
        impl FromResource for plugin::block_entity::EndGatewayBlockEntity {
            type Internal = Arc<end_gateway::EndGatewayBlockEntity>;
        }
        impl FromResource for plugin::block_entity::EndPortalBlockEntity {
            type Internal = Arc<end_portal::EndPortalBlockEntity>;
        }
        impl FromResource for plugin::block_entity::FurnaceBlockEntity {
            type Internal = Arc<furnace::FurnaceBlockEntity>;
        }
        impl FromResource for plugin::block_entity::HangingSignBlockEntity {
            type Internal = Arc<hanging_sign::HangingSignBlockEntity>;
        }
        impl FromResource for plugin::block_entity::HopperBlockEntity {
            type Internal = Arc<hopper::HopperBlockEntity>;
        }
        impl FromResource for plugin::block_entity::JigsawBlockEntity {
            type Internal = Arc<jigsaw_block::JigsawBlockEntity>;
        }
        impl FromResource for plugin::block_entity::JukeboxBlockEntity {
            type Internal = Arc<jukebox::JukeboxBlockEntity>;
        }
        impl FromResource for plugin::block_entity::LecternBlockEntity {
            type Internal = Arc<lectern::LecternBlockEntity>;
        }
        impl FromResource for plugin::block_entity::MapBlockEntity {
            type Internal = Arc<map::MapBlockEntity>;
        }
        impl FromResource for plugin::block_entity::MobSpawnerBlockEntity {
            type Internal = Arc<mob_spawner::MobSpawnerBlockEntity>;
        }
        impl FromResource for plugin::block_entity::PistonBlockEntity {
            type Internal = Arc<piston::PistonBlockEntity>;
        }
        impl FromResource for plugin::block_entity::PotentSulfurBlockEntity {
            type Internal = Arc<potent_sulfur::PotentSulfurBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SculkCatalystBlockEntity {
            type Internal = Arc<sculk_catalyst::SculkCatalystBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SculkSensorBlockEntity {
            type Internal = Arc<sculk_sensor::SculkSensorBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SculkShriekerBlockEntity {
            type Internal = Arc<sculk_shrieker::SculkShriekerBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ShelfBlockEntity {
            type Internal = Arc<shelf::ShelfBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ShulkerBoxBlockEntity {
            type Internal = Arc<shulker_box::ShulkerBoxBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SignBlockEntity {
            type Internal = Arc<sign::SignBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SkullBlockEntity {
            type Internal = Arc<skull::SkullBlockEntity>;
        }
        impl FromResource for plugin::block_entity::SmokerBlockEntity {
            type Internal = Arc<smoker::SmokerBlockEntity>;
        }
        impl FromResource for plugin::block_entity::StructureBlockBlockEntity {
            type Internal = Arc<structure_block::StructureBlockBlockEntity>;
        }
        impl FromResource for plugin::block_entity::TestBlockBlockEntity {
            type Internal = Arc<test_block::TestBlockBlockEntity>;
        }
        impl FromResource for plugin::block_entity::TestInstanceBlockBlockEntity {
            type Internal = Arc<test_instance_block::TestInstanceBlockBlockEntity>;
        }
        impl FromResource for plugin::block_entity::TrappedChestBlockEntity {
            type Internal = Arc<trapped_chest::TrappedChestBlockEntity>;
        }
        impl FromResource for plugin::block_entity::TrialSpawnerBlockEntity {
            type Internal = Arc<trial_spawner::TrialSpawnerBlockEntity>;
        }
        impl FromResource for plugin::block_entity::VaultBlockEntity {
            type Internal = Arc<vault::VaultBlockEntity>;
        }
        impl FromResource for plugin::block_entity::ContainerBlockEntity {
            type Internal = ContainerBlockEntity;
        }
    }

    impl FromResource for plugin::inventory::Inventory {
        type Internal = InventoryProvider;
    }
    impl FromResource for plugin::inventory::PlayerInventory {
        type Internal = Arc<Player>;
    }
    impl FromResource for plugin::entity::LivingEntity {
        type Internal = Arc<dyn EntityBase>;
    }
    impl FromResource for plugin::entity::Mob {
        type Internal = Arc<dyn EntityBase>;
    }

    impl FromResource for plugin::display::DisplayEntity {
        type Internal = Arc<dyn EntityBase>;
    }
    impl FromResource for plugin::display::BlockDisplayEntity {
        type Internal = Arc<sculith_core::entity::decoration::display::BlockDisplayEntity>;
    }
    impl FromResource for plugin::display::ItemDisplayEntity {
        type Internal = Arc<sculith_core::entity::decoration::display::ItemDisplayEntity>;
    }
    impl FromResource for plugin::display::ModelDisplayEntity {
        type Internal = Arc<sculith_core::entity::decoration::model::ModelDisplayEntity>;
    }
    impl FromResource for plugin::display::TextDisplayEntity {
        type Internal = Arc<sculith_core::entity::decoration::display::TextDisplayEntity>;
    }
    impl FromResource for plugin::display::InteractionEntity {
        type Internal = Arc<sculith_core::entity::interaction::InteractionEntity>;
    }

    impl FromResource for plugin::world::ChunkBuffer {
        type Internal = ChunkBuffer;
    }
}

impl sculith::plugin::java_packets::Host for PluginHostState {}
impl sculith::plugin::bedrock_packets::Host for PluginHostState {}
impl sculith::plugin::data_components::Host for PluginHostState {}
impl sculith::plugin::enchantments::Host for PluginHostState {}
impl sculith::plugin::biomes::Host for PluginHostState {}
impl sculith::plugin::attributes::Host for PluginHostState {}
impl sculith::plugin::advancement::Host for PluginHostState {}
impl sculith::plugin::damage_types::Host for PluginHostState {}
impl sculith::plugin::screens::Host for PluginHostState {}
impl sculith::plugin::statistics::Host for PluginHostState {}
impl sculith::plugin::game_rules::Host for PluginHostState {}
impl sculith::plugin::game_events::Host for PluginHostState {}
impl sculith::plugin::potions::Host for PluginHostState {}
impl sculith::plugin::entity_statuses::Host for PluginHostState {}

pub fn add_to_linker(linker: &mut Linker<PluginHostState>) -> wasmtime::Result<()> {
    Plugin::add_to_linker::<_, HasSelf<_>>(linker, |state: &mut PluginHostState| state)?;
    Ok(())
}

pub fn prepare_plugin(
    instance_pre: &InstancePre<PluginHostState>,
) -> wasmtime::Result<PluginPre<PluginHostState>> {
    PluginPre::new(instance_pre.clone())
}

pub async fn init_plugin(
    engine: &Engine,
    plugin_pre: PluginPre<PluginHostState>,
    legacy_sync_reentry: &LegacySyncReentry,
    limits: CallLimits,
) -> Result<
    (
        Plugin,
        Store<PluginHostState>,
        std::sync::Arc<CallClock>,
        PluginMetadata,
    ),
    PluginInitError,
> {
    let mut store = Store::new(engine, PluginHostState::new());
    store.limiter(|state| &mut state.limits);
    let clock = CallClock::attach(&mut store, limits);
    let plugin = legacy_sync_reentry
        .scope_bootstrap(&clock, plugin_pre.instantiate_async(&mut store))
        .await
        .map_err(PluginInitError::InstantiationFailed)?;

    store
        .run_concurrent(async |accessor| {
            legacy_sync_reentry
                .scope_bootstrap(&clock, plugin.call_init_plugin(accessor))
                .await
        })
        .await
        .map_err(PluginInitError::CallInitPluginFailed)?
        .map_err(PluginInitError::CallInitPluginFailed)?;

    let metadata = store
        .run_concurrent(async |accessor| {
            legacy_sync_reentry
                .scope_bootstrap(
                    &clock,
                    plugin.sculith_plugin_metadata().call_get_metadata(accessor),
                )
                .await
        })
        .await
        .map_err(PluginInitError::CallGetMetadataFailed)?
        .map_err(PluginInitError::CallGetMetadataFailed)?;

    let metadata = PluginMetadata {
        name: metadata.name,
        version: metadata.version,
        authors: metadata.authors,
        description: metadata.description,
        dependencies: metadata.dependencies,
        permissions: metadata.permissions,
    };

    store
        .data_mut()
        .permissions
        .clone_from(&metadata.permissions);

    Ok((plugin, store, clock, metadata))
}

#[cfg(test)]
mod tests {
    use crate::generated_packets::{clientbound_java_any_to_wit, serialize_java_packet};
    use crate::sculith::plugin::java_packets::{CSetBlockDestroyStage, ClientboundPacket};
    use sculith_protocol::VarInt;
    use sculith_protocol::java::client::play::CSetBlockDestroyStage as ProtocolCSetBlockDestroyStage;
    use sculith_util::math::position::BlockPos;
    use sculith_util::version::JavaMinecraftVersion;

    #[test]
    fn serializes_destroy_stage() {
        for destroy_stage in -1..=9 {
            let packet = ClientboundPacket::CSetBlockDestroyStage(CSetBlockDestroyStage {
                entity_id: 1,
                location: (0, 64, 0),
                destroy_stage,
            });

            let bytes = serialize_java_packet(&packet, JavaMinecraftVersion::V_26_3);
            assert_eq!(
                bytes.as_ref().and_then(|bytes| bytes.last()),
                Some(&(destroy_stage as u8))
            );
        }
    }

    #[test]
    fn converts_negative_destroy_stage_to_wit() {
        let packet = ProtocolCSetBlockDestroyStage {
            entity_id: VarInt(1),
            location: BlockPos::new(0, 64, 0),
            destroy_stage: -1,
        };

        assert!(matches!(
            clientbound_java_any_to_wit(&packet),
            Some(ClientboundPacket::CSetBlockDestroyStage(
                CSetBlockDestroyStage {
                    destroy_stage: -1,
                    ..
                }
            ))
        ));
    }

    #[test]
    fn sound_packet_mapping_preserves_optional_wire_fields() {
        use crate::generated_packets::{clientbound_bedrock_any_to_wit, serialize_bedrock_packet};
        use sculith_protocol::bedrock::client::CPlaySound;
        use sculith_protocol::serial::PacketWrite;
        use sculith_util::math::vector3::Vector3;

        let mut packet = CPlaySound::new(
            "sculith.demo_tone".into(),
            &Vector3::new(-1.25, -60.5, 3.875),
            2.5,
            0.75,
        )
        .unwrap();
        for handle in [None, Some(42), Some(u64::MAX)] {
            packet.handle = handle;
            packet.playback_position_seconds = handle.map(|_| 1.25);
            let wit = clientbound_bedrock_any_to_wit(&packet).unwrap();
            let encoded = serialize_bedrock_packet(&wit).unwrap();
            let mut expected = vec![86];
            packet.write(&mut expected).unwrap();
            assert_eq!(encoded.as_ref(), expected);
        }
    }

    #[test]
    fn actor_registry_packet_reaches_the_typed_plugin_view() {
        use crate::generated_packets::{clientbound_bedrock_any_to_wit, serialize_bedrock_packet};
        use crate::sculith::plugin::bedrock_packets::ClientboundPacket as BedrockPacket;
        use bytes::Bytes;
        use sculith_protocol::bedrock::client::CAvailableActorIdentifiers;

        let nbt = b"\x0a\x00\x09\x06idlist\x0a\x00\x00";
        let packet = CAvailableActorIdentifiers {
            identifiers: Bytes::from_static(nbt),
        };
        let wit = clientbound_bedrock_any_to_wit(&packet).unwrap();
        let BedrockPacket::CAvailableActorIdentifiers(data) = &wit else {
            panic!("actor registry was not mapped to its packet variant");
        };
        assert_eq!(data.identifiers, nbt);
        let encoded = serialize_bedrock_packet(&wit).unwrap();
        assert_eq!(encoded[0], 119);
        assert_eq!(&encoded[1..], nbt);
    }

    #[test]
    fn actor_pick_preserves_the_signed_id_in_the_plugin_view() {
        use crate::generated_packets::deserialize_bedrock_serverbound_packet;
        use crate::sculith::plugin::bedrock_packets::ServerboundPacket as BedrockPacket;
        use sculith_protocol::codec::var_uint::VarUInt;
        use sculith_protocol::serial::PacketRead;

        let mut payload =
            include_bytes!("../../sculith-protocol/tests/fixtures/actor_pick_2225.bin").as_slice();
        let id = VarUInt::read(&mut payload).unwrap().0 as i32;
        let Some(BedrockPacket::SActorPickRequest(data)) =
            deserialize_bedrock_serverbound_packet(id, payload)
        else {
            panic!("actor pick was not mapped to its packet variant");
        };
        assert_eq!(data.entity_unique_id, -0x0102_0304_0506_0708);
        assert_eq!(data.max_slots, 9);
        assert!(data.with_data);
    }
}

use crate::block::entities::{
    BlockEntity, block_entity_from_nbt,
    brushable_block::BrushableBlockBlockEntity,
    campfire::CampfireBlockEntity,
    command_block::{CommandBlockEntity, PENDING_COMMANDS_TAG, REPEAT_COUNTDOWN_TAG},
    sculk_sensor::sensor_listener,
    trial_spawner::TrialSpawnerBlockEntity,
    vault::VaultBlockEntity,
};
pub use crate::net::bedrock::distant_terrain::{
    CachedTerrainDetail, CachedTerrainMaterial, CachedTerrainSnapshot, CachedTerrainSurface,
    TerrainWarmError,
};
use crossbeam::{channel::Receiver, utils::CachePadded};
use rayon::prelude::*;
use sculith_data::chunk::Biome;
use sculith_data::packet::CURRENT_MC_VERSION;
use sculith_data::poi_type::PoiType;
use sculith_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use sculith_protocol::bedrock::client::{
    CAvailableActorIdentifiers, CJigsawStructureData, CVoxelShapes, VANILLA_ACTOR_IDENTIFIERS,
    block_actor_data::CBlockActorData,
};
use sculith_protocol::bedrock::network_item::NetworkItemDescriptor;
use sculith_protocol::codec::data_component::data_to_proto_sound;
use sculith_world::chunk::{BlockChange, BuildAccess};
use sculith_world::generation::proto_chunk::GenerationCache;
use sculith_world::poi::{PoiStorage, SectionPos};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock, Weak};
use std::{collections::HashMap, io, path::Path, sync::atomic::Ordering};
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, error, info};

mod active_chunks;
mod block_entity_ticks;
mod block_updates;
use block_updates::BlockUpdates;
pub mod brightness;
pub mod chunker;
mod entity_chunks;
mod entity_index;
mod structure_frames;
pub(crate) use entity_index::{EntityIndex, IsolatedMovement, with_registry_reuse_scope};
pub mod cat_spawner;
mod custom_data;
pub mod entity_islands;
pub mod explosion;
pub mod game_event;
pub mod generation_cache;
pub mod loot;
pub mod map;
mod neighbor_updater;
pub mod phantom_spawner;
pub mod poi_scan;
pub mod portal;
pub mod raid;
pub mod random_sequences;
mod regional_campfires;
use regional_campfires::RegionalEntityUpdates;
mod regional_actors;
mod regional_block_use;
mod regional_input;
mod regional_mining;
use regional_actors::RegionalActors;
pub(crate) use regional_actors::actor_deadline;
pub mod stopwatches;
pub(crate) mod tick_phases;
mod tick_regions;
pub(crate) mod ticking_area_completions;
pub(crate) mod ticking_areas;
pub(crate) use tick_regions::{RegionChunks, RegionId, RegionLayout};
pub mod time;
pub mod village_siege;
pub mod virtual_transport;
pub mod wandering_trader_spawner;

use crate::block::RandomTickArgs;
use crate::block::blocks::command::CommandBlock;
use crate::block::blocks::redstone::{
    buttons::StoneButtonChange, redstone_lamp::RedstoneLamp, target_block::TargetBlock,
};
use crate::block::blocks::vertical;
use crate::block::fluid::{
    flowing_trait::regional_flow_events_unobserved, lava::FlowingLava, water::FlowingWater,
};
use crate::plugin::api::events::block::block_physics::BlockPhysicsEvent;
use crate::plugin::api::events::world::generic_game::GenericGameEvent;
use crate::world::chunker::is_within_chebyshev_distance;
use crate::{
    block::BlockEvent,
    entity::experience_orb::ExperienceOrbEntity,
    entity::item::{ItemEntity, ItemTimerStep},
};
use crate::{
    block::{
        registry::{BlockRegistry, RegionalBlockTick},
        {OnNeighborUpdateArgs, OnScheduledTickArgs},
    },
    command::client_suggestions,
    entity::{
        Entity, EntityBase,
        effect::bedrock_particles::BedrockEffectParticles,
        particles::{broadcast_bedrock, textured_points},
        player::Player,
        projectile::regional::regional_thrown_item,
        r#type::load_static_entity_from_nbt,
    },
    error::SculithError,
    net::{
        ClientPlatform, PacketObserverHint,
        bedrock::BedrockClient,
        java::{JavaByVersion, JavaClient, SharedJavaPackets},
    },
    plugin::{
        block::block_break::BlockBreakEvent,
        player::{player_join::PlayerJoinEvent, player_leave::PlayerLeaveEvent},
    },
    server::{Server, TickDeadline, player_commands::PlayerCommands},
};
use active_chunks::{ActiveChunkTracker, ActivePlayerArea};
use border::Worldborder;
pub use explosion::{
    BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    ExplosionInteraction, SimpleExplosionDamageCalculator,
};
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{RngExt, rng};
use scoreboard::{Scoreboard, bedrock_hud};
use sculith_config::BasicConfiguration;
use sculith_data::block_properties::{blocks_movement, is_air};
use sculith_data::block_rotation::{Mirror, Rotation};
use sculith_data::data_component_impl::EquipmentSlot;
use sculith_data::dimension::Dimension;
use sculith_data::entity::MobCategory;
use sculith_data::fluid::FluidState;
use sculith_data::noise_settings::NoiseSettings;
use sculith_data::tag::{self, Taggable};
use sculith_data::{
    Block, BlockId, BlockStateId,
    entity::{EntityStatus, EntityType},
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::{Sound, SoundCategory},
    world::{RAW, WorldEvent},
};
use sculith_data::{BlockDirection, BlockState, HorizontalFacingExt, translation};
use sculith_inventory::Inventory;
use sculith_inventory::crafting::recipe_provider::RecipeProvider;
use sculith_inventory::screen_handler::InventoryPlayer;
use sculith_nbt::compound::NbtCompound;
use sculith_protocol::bedrock::client::set_actor_data::{CSetActorData, PropertySyncData};
use sculith_protocol::bedrock::client::start_game::{CStartGame, ServerTelemetryData};
use sculith_protocol::java::client::play::{
    CBlockEvent, CParticle, CRemoveMobEffect, CUpdateMobEffect, ParticleTexture,
};
use sculith_protocol::java::client::play::{
    CBlockUpdate, CDisguisedChatMessage, CExplosion, CSetBlockDestroyStage, CWorldEvent,
    PlayerSpawnData,
};
use sculith_protocol::java::client::play::{
    CPlayerSpawnPosition, CRecipeBookAdd, CRecipeBookSettings, CSystemChatMessage,
};
use sculith_protocol::{
    BClientPacket, ClientPacket, IdOr, SoundEvent,
    bedrock::{
        client::{
            CMobEffect,
            block_event::CBlockEvent as CBedrockBlockEvent,
            common::BuildPlatform,
            creative_content::{
                CCreativeContent, CreativeCategory, CreativeGroupInfoPayload,
                CreativeItemEntryPayload,
            },
            level_sound_event::CLevelSoundEvent,
            player_list::{CPlayerList, PlayerListEntry, Skin},
            remove_actor::CRemoveActor,
            start_game::{Experiments, GamePublishSetting, LevelSettings},
            update_attributes::{AttributeData, CUpdateAttributes},
        },
        server::{
            actor_event::{ActorEventID, SActorEvent},
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        self,
        client::play::{
            CBlockEntityData, CDamageEvent, CEntityStatus, CGameEvent, CLogin, CMultiBlockUpdate,
            CPlayerInfoUpdate, CRemoveEntities, CRemovePlayerInfo, CSetSelectedSlot, CSoundEffect,
            GameEvent, InitChat, PlayerAction, PlayerInfoFlags,
        },
        server::play::SChatMessage,
    },
};
use sculith_util::arc_cell::ArcCell;
use sculith_util::resource_location::ResourceLocation;
use sculith_util::shard_map::ShardMap;
use sculith_util::text::{TextComponent, color::NamedColor};
use sculith_util::version::JavaMinecraftVersion;
use sculith_util::{
    Difficulty,
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
};
use sculith_util::{
    math::vector2::Vector2,
    random::{RandomImpl, get_seed, xoroshiro128::Xoroshiro},
};
use sculith_world::world::{GetBlockError, WorldPortalExt};
use sculith_world::world_info::clock::WorldClockSnapshot;
use sculith_world::{
    biome,
    chunk::{io::Dirtiable, palette::bedrock_water_state},
};
use sculith_world::{
    chunk::{ChunkData, ChunkEntityData, RegionalFluid},
    chunk_system::ChunkPos,
    data::checkpoint::EntityChunkImage,
    world::BlockAccessor,
};
use sculith_world::{
    level::{Level, SyncChunk, apply_regional_block_properties},
    tick::{TickPriority, order},
};
pub use sculith_world::{world::BlockFlags, world_info::LevelData};
use time::LevelTime;

pub mod block_placer;
pub mod border;
pub mod bossbar;
pub mod custom_bossbar;
pub mod dragon_fight;
pub(crate) mod end_chunks;
pub mod end_podium;
pub mod entity_tracker;
pub mod environment;
mod game_rules;
pub(crate) use game_rules::bedrock_rule_name;
pub mod natural_spawner;
mod player_columns;
pub(crate) use player_columns::PlayerColumns;
mod player_touch;
mod regional_pickup;
pub mod scoreboard;
mod sound;
pub(crate) use sound::SoundVariant;
pub mod weather;

pub use environment::EnvironmentAttributes;
pub use sculith_data::environment_attribute::{Activity, MoonPhase};

use crate::world::natural_spawner::{SpawnState, spawn_for_chunk};
use crate::world::player_touch::{pickup_body, touch_entities};
pub(crate) use player_touch::pickup_area;
use sculith_config::lighting::LightingEngineConfig;
use sculith_data::effect::StatusEffect;
use sculith_world::chunk::ChunkHeightmapType::{self, MotionBlocking, WorldSurface};
use uuid::Uuid;
use weather::Weather;

pub(crate) const BUILD_AT_SPAWN: &str = "sculith:spawn.build";
pub(crate) const BUILD_MARKER_BYPASS: &str = "sculith:world.builder";

const MAX_LIGHT_LEVEL: u8 = 15;
const LIGHTNING_ROD_SEARCH_RADIUS: i32 = 128;
const CHUNK_TICK_BATCH_SIZE: usize = 32;
pub(crate) const COLLISION_LOOK_BELOW: f64 = 0.50001;
pub(crate) const BLOCK_ENTITY_CUSTOM_DATA_TAG: &str = "SculithCustomData";
pub const MOON_BRIGHTNESS_PER_PHASE: [f32; 8] = [1.0, 0.75, 0.5, 0.25, 0.0, 0.25, 0.5, 0.75];

fn bedrock_chest_block_actor(
    state_id: BlockStateId,
    position: BlockPos,
    name: Option<&str>,
) -> Option<NbtCompound> {
    crate::block::entities::chest_like_block_entity::build_chest_actor(position, state_id, name)
}

use block_entity_ticks::BlockEntityTicks;
pub use block_entity_ticks::ChunkBlockEntities;
use rustc_hash::{FxHashMap, FxHashSet};

impl SculithError for GetBlockError {
    fn is_kick(&self) -> bool {
        false
    }

    fn severity(&self) -> tracing::Level {
        tracing::Level::WARN
    }

    fn client_kick_reason(&self) -> Option<String> {
        None
    }
}

/// Represents a Minecraft world, containing entities, players, and the underlying level data.
///
/// Each dimension (Overworld, Nether, End) typically has its own `World`.
///
/// **Key Responsibilities:**
///
/// - Manages the `Level` instance for handling chunk-related operations.
/// - Stores and tracks active `Player` entities within the world.
/// - Provides a central hub for interacting with the world's entities and environment.
#[repr(C)]
pub struct World {
    /// Represents the World's Unique Identifier
    pub uuid: Uuid,
    /// The underlying level, responsible for chunk management and terrain generation.
    pub level: Arc<Level>,
    pub level_info: Arc<ArcCell<LevelData>>,
    /// A map of active players within the world, keyed by their unique UUID.
    // Loading a cell writes to it. Tick threads read these lists all the time, so keep them off
    // the cache lines of the fields around them.
    pub players: CachePadded<ArcCell<Vec<Arc<Player>>>>,
    /// A map of active entities within the world, keyed by their unique UUID.
    /// This does not include players.
    pub entities: CachePadded<ArcCell<Vec<Arc<dyn EntityBase>>>>,
    pub(crate) entity_index: Arc<EntityIndex>,
    island_schedule: std::sync::Mutex<entity_islands::Schedule>,
    /// The world's scoreboard, used for tracking scores, objectives, and display information.
    pub scoreboard: std::sync::Mutex<Scoreboard>,
    /// The world's worldborder, defining the playable area and controlling its expansion or contraction.
    pub worldborder: std::sync::Mutex<Worldborder>,
    /// The world's time, including counting ticks for weather, time cycles, and statistics.
    pub level_time: std::sync::Mutex<LevelTime>,
    /// The type of dimension the world is in.
    pub dimension: Dimension,
    pub sea_level: i32,
    pub min_y: i32,
    /// The world's weather, including rain and thunder levels.
    pub weather: std::sync::Mutex<Weather>,
    weather_publications: weather::WeatherPublications,
    /// Block Behaviour
    pub block_registry: Arc<BlockRegistry>,
    pub server: Weak<Server>,
    pub(crate) full_vanilla: bool,
    synced_block_event_queue: std::sync::Mutex<Vec<BlockEvent>>,
    block_updates: BlockUpdates,
    /// Persisted vanilla POI storage for portal and villager lookups.
    pub portal_poi: std::sync::Mutex<portal::PortalPoiStorage>,
    portal_creation: tokio::sync::Mutex<()>,
    poi_chunk_receiver: std::sync::Mutex<Receiver<(ChunkPos, Weak<ChunkData>)>>,
    /// Villager job sites and their current owners.
    pub wandering_trader_spawner: wandering_trader_spawner::WanderingTraderSpawner,
    pub phantom_spawner: phantom_spawner::PhantomSpawner,
    pub cat_spawner: cat_spawner::CatSpawner,
    pub village_siege: village_siege::VillageSiege,
    /// Active raids in this world.
    pub raids: std::sync::Mutex<raid::Raids>,
    raid_storage: raid::Storage,
    /// End Dragon fight manager (only present in `THE_END` dimension).
    pub dragon_fight: Option<std::sync::Mutex<dragon_fight::DragonFight>>,
    pub spawn_state: ArcCell<SpawnState>,
    natural_spawn_chunk_cache: std::sync::Mutex<NaturalSpawnChunkCache>,
    pub active_chunks: RwLock<Arc<FxHashSet<Vector2<i32>>>>,
    pub(crate) navigation_change_sequence: std::sync::atomic::AtomicU64,
    /// Entities spawned by ticking entities, with their sequential order.
    tick_spawns: std::sync::Mutex<Vec<(u64, i32)>>,
    active_chunk_tracker: std::sync::Mutex<ActiveChunkTracker>,
    pub(crate) region_layout: CachePadded<ArcCell<RegionLayout>>,
    pub(crate) movement_wake: regional_input::MovementWake,
    /// Allows independent region work while keeping level shutdown exclusive.
    pub(crate) region_activity: Arc<tokio::sync::RwLock<()>>,
    entity_chunk_changes: entity_chunks::EntityChunkChanges,
    regional_entity_updates: RegionalEntityUpdates,
    regional_actors: RwLock<Arc<RegionalActors>>,
    pub forced_chunks: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    pub(crate) ticking_areas: Arc<ticking_areas::TickingAreas>,
    persistent_columns: ArcCell<FxHashSet<Vector2<i32>>>,
    /// Temporary references held by running game tests.
    pub(crate) game_test_chunk_forces: std::sync::Mutex<FxHashMap<Vector2<i32>, usize>>,
    /// Block entities indexed by chunk, so ticking only visits the currently
    /// active chunks instead of scanning every loaded block entity each tick.
    /// Use `replace_live_block_entity` to keep the sensor count in sync.
    pub block_entities: ShardMap<Vector2<i32>, ChunkBlockEntities>,
    /// Counts live sensor slots, independent of outstanding references to old actors.
    live_sensor_count: std::sync::atomic::AtomicUsize,
    hopper_order: std::sync::atomic::AtomicU64,
    command_block_tick: std::sync::atomic::AtomicU64,
    /// Orders hopper mutations whose source or destination inventories can overlap.
    pub(crate) hopper_moves: std::sync::Mutex<()>,
    pub(crate) player_admission: std::sync::Mutex<bool>,
    /// Serializes the world tick with moves into or out of this world and with unload.
    pub(crate) simulation: Arc<tokio::sync::Mutex<()>>,
    pub(crate) block_edits: std::sync::OnceLock<std::sync::Mutex<crate::server::BlockEdits>>,
    /// World departures and edits that must finish before shutdown can unload the world.
    pub(crate) pending_operations: std::sync::atomic::AtomicUsize,
    pending_block_entity_migrations: crossbeam::queue::SegQueue<Vector2<i32>>,
    /// Persistent custom data for the world (matching Bukkit's `PersistentDataHolder`)
    pub custom_data: std::sync::Mutex<NbtCompound>,
    custom_data_file: custom_data::CustomDataFile,
    /// Persistent custom data for block entities at specific positions
    pub custom_block_entity_data: ShardMap<BlockPos, NbtCompound>,
    pub(crate) bedrock_chunk_frames: [crate::net::bedrock::level_chunk::InlineChunkCache; 2],
    pub(crate) encoded_chunk_cache:
        JavaByVersion<ShardMap<Vector2<i32>, crate::net::chunk_sender::EncodedChunk>>,
    /// Entity tracker responsible for tracking entity visibility and sending delta/status packets to watchers.
    pub entity_tracker: entity_tracker::EntityTracker,
}

#[derive(Clone, Copy)]
enum BreakPartner {
    Bed(BlockChange),
    Vertical(BlockChange),
    Chest(BlockChange),
}

impl BreakPartner {
    // Splitting a chest changes the surviving half without breaking it.
    const fn removed(self) -> Option<BlockChange> {
        match self {
            Self::Bed(change) | Self::Vertical(change) => Some(change),
            Self::Chest(_) => None,
        }
    }

    fn loot_source(self, clicked: BlockPos) -> Option<BlockChange> {
        match self {
            Self::Bed(other) if crate::block::blocks::bed::is_head(other.expected) => Some(other),
            Self::Vertical(other) if other.position.0.y < clicked.0.y => Some(other),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BlockBreakingProgress {
    Start { stage: i32, speed: f32 },
    Update { stage: i32, speed: Option<f32> },
    Stop,
}

impl BlockBreakingProgress {
    pub(crate) fn stage_at(progress: f32) -> i32 {
        ((progress * 10.0) as i32).min(9)
    }
}

impl PartialEq for World {
    fn eq(&self, other: &Self) -> bool {
        self.uuid == other.uuid
    }
}

impl Eq for World {}

pub(crate) struct PlayerSpawnTransform {
    position: Vector3<f64>,
    yaw: f32,
    pitch: f32,
}

impl PlayerSpawnTransform {
    fn capture(player: &Player) -> Self {
        let entity = player.get_entity();
        Self {
            position: entity.pos.load(),
            yaw: entity.yaw.load(),
            pitch: entity.pitch.load(),
        }
    }

    pub(crate) fn apply(self, player: &Player) {
        let entity = player.get_entity();
        entity.set_pos(self.position);
        entity.set_rotation(self.yaw, self.pitch);
    }
}

impl World {
    const TAB_LIST_ADD_FLAGS: u8 = PlayerInfoFlags::ADD_PLAYER.bits()
        | PlayerInfoFlags::UPDATE_LISTED.bits()
        | PlayerInfoFlags::UPDATE_GAME_MODE.bits()
        | PlayerInfoFlags::UPDATE_LATENCY.bits()
        | PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits()
        | PlayerInfoFlags::UPDATE_HAT.bits();

    #[must_use]
    pub fn is_flat(&self) -> bool {
        // Vanilla ServerLevel.isFlat uses the Overworld generator for every dimension.
        self.level_info
            .load()
            .world_gen_settings
            .dimensions
            .get(Dimension::OVERWORLD.minecraft_name)
            .is_some_and(|dimension| dimension.generator.generator_type == "minecraft:flat")
    }

    /// Capture a read-only view of this world's latest existing distant-terrain survey.
    /// Absent when the survey is disabled or this world has no published cache data.
    #[must_use]
    pub fn cached_terrain_snapshot(&self) -> Option<CachedTerrainSnapshot> {
        self.server
            .upgrade()?
            .distant_terrain_cache
            .snapshot(self.uuid)
    }

    /// Approximate visual top surface. Never loads or generates chunks.
    #[must_use]
    pub fn cached_terrain_surface(
        &self,
        block_x: i32,
        block_z: i32,
    ) -> Option<CachedTerrainSurface> {
        self.cached_terrain_snapshot()?.sample(block_x, block_z)
    }

    /// Fill this world's fallback cache from previously written Sculith .tiles files.
    /// Radius is in region units (0 or 1), and a miss never falls back to the original chunk.
    pub async fn warm_cached_terrain_around(
        &self,
        block_x: i32,
        block_z: i32,
        radius_regions: u8,
    ) -> Result<usize, TerrainWarmError> {
        crate::net::bedrock::distant_terrain::warm_world(self, block_x, block_z, radius_regions)
            .await
    }

    pub async fn get_block_state_id_async(&self, position: &BlockPos) -> io::Result<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return Ok(Block::AIR.default_state.id);
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .get_or_fetch_chunk(chunk_coordinate, |chunk| {
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .unwrap_or(Block::AIR.default_state.id)
            })
            .await
    }

    pub async fn get_block_state_async(
        &self,
        position: &BlockPos,
    ) -> io::Result<&'static BlockState> {
        let id = self.get_block_state_id_async(position).await?;
        Ok(BlockState::from_id(id))
    }

    pub async fn get_heightmap_height_async(
        &self,
        height_map: ChunkHeightmapType,
        x: i32,
        z: i32,
    ) -> io::Result<i32> {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .get_or_fetch_chunk(chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .await
    }

    #[must_use]
    pub fn load(
        level: Arc<Level>,
        level_info: Arc<ArcCell<LevelData>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
    ) -> Self {
        let scoreboard = scoreboard::persistence::read(&level.level_folder.dim_folder);
        Self::load_with_scoreboard(
            level,
            level_info,
            dimension,
            block_registry,
            server,
            scoreboard,
        )
    }

    fn read_dragon_fight(
        level: &Level,
        dimension: &Dimension,
    ) -> Option<std::sync::Mutex<dragon_fight::DragonFight>> {
        if dimension.minecraft_name == Dimension::THE_END.minecraft_name {
            let folder = &level.level_folder.dim_folder;
            match dragon_fight::Snapshot::read(folder, level.seed.0) {
                Ok(state) => Some(std::sync::Mutex::new(state)),
                Err(err) => {
                    // Do not let a fresh fight overwrite a damaged save or reissue rewards.
                    error!(%err, path = %folder.display(), "End dragon fight disabled until its save is repaired");
                    None
                }
            }
        } else {
            None
        }
    }

    fn allows_raids(dimension: &Dimension, server: Option<&Server>) -> bool {
        dimension.can_start_raid
            && server.is_none_or(|server| {
                raid::RaiderType::VALUES
                    .iter()
                    .all(|kind| server.content.entity(kind.entity_type()))
            })
    }

    fn initial_weather(dimension: &Dimension, info: &LevelData) -> Weather {
        if dimension == &Dimension::OVERWORLD {
            let mut weather = info
                .weather
                .as_ref()
                .map(Weather::from_saved)
                .unwrap_or_default();
            weather.clear_weather_time = info.clear_weather_time.max(0);
            weather
        } else {
            Weather::new()
        }
    }

    pub(crate) fn load_with_scoreboard(
        level: Arc<Level>,
        level_info: Arc<ArcCell<LevelData>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
        scoreboard: io::Result<Scoreboard>,
    ) -> Self {
        // TODO
        let generation_settings = NoiseSettings::from_dimension(&dimension);

        // Load portal POI from disk (PoiStorage::new automatically loads from disk if files exist)
        let portal_poi = portal::PortalPoiStorage::new(level.level_folder.poi_folder.clone());
        let poi_chunk_receiver = level.chunk_listener.add_global_chunk_listener();
        let owner = server.upgrade();
        let raids_enabled = Self::allows_raids(&dimension, owner.as_deref());
        let full_vanilla = owner.as_ref().is_some_and(|host| host.content.full_vanilla);
        let (raid_storage, raids) =
            raid::Storage::open(&level.level_folder.dim_folder, raids_enabled);
        let dragon_fight = Self::read_dragon_fight(&level, &dimension);

        let (custom_data_file, custom_data) =
            custom_data::CustomDataFile::load(&level.level_folder);
        let ticking_areas = Arc::new(ticking_areas::TickingAreas::empty(
            &level.level_folder.root_folder,
        ));

        if let Some(server_arc) = owner {
            let _ = level.rt_handle.set(server_arc.runtime.clone());
        }

        let weather = Self::initial_weather(&dimension, &level_info.load());

        let open = scoreboard.is_ok();
        let scoreboard = scoreboard.unwrap_or_else(|err| {
            error!(%err, dimension = dimension.minecraft_name, "Failed to load world scoreboard");
            Scoreboard::default()
        });
        Self {
            uuid: Uuid::new_v4(),
            level,
            level_info,
            players: CachePadded::default(),
            entities: CachePadded::default(),
            entity_index: Arc::default(),
            island_schedule: std::sync::Mutex::default(),
            scoreboard: std::sync::Mutex::new(scoreboard),
            worldborder: std::sync::Mutex::new(Worldborder::new(
                0.0,
                0.0,
                5.999_996_8E7,
                0,
                5,
                300,
            )),
            level_time: std::sync::Mutex::new(LevelTime::new()),
            dimension,
            weather: std::sync::Mutex::new(weather),
            weather_publications: weather::WeatherPublications::default(),
            block_registry,
            sea_level: generation_settings.sea_level,
            min_y: i32::from(generation_settings.shape.min_y),
            synced_block_event_queue: std::sync::Mutex::new(Vec::new()),
            block_updates: BlockUpdates::default(),
            portal_poi: std::sync::Mutex::new(portal_poi),
            portal_creation: tokio::sync::Mutex::new(()),
            poi_chunk_receiver: std::sync::Mutex::new(poi_chunk_receiver),
            wandering_trader_spawner: wandering_trader_spawner::WanderingTraderSpawner::default(),
            phantom_spawner: phantom_spawner::PhantomSpawner::default(),
            cat_spawner: cat_spawner::CatSpawner::default(),
            village_siege: village_siege::VillageSiege::default(),
            raids: std::sync::Mutex::new(raids),
            raid_storage,
            dragon_fight,
            spawn_state: ArcCell::new(Arc::new(SpawnState::empty())),
            natural_spawn_chunk_cache: std::sync::Mutex::new(NaturalSpawnChunkCache::default()),
            active_chunks: RwLock::new(Arc::default()),
            navigation_change_sequence: std::sync::atomic::AtomicU64::new(0),
            tick_spawns: std::sync::Mutex::new(Vec::new()),
            active_chunk_tracker: std::sync::Mutex::new(ActiveChunkTracker::default()),
            region_layout: CachePadded::default(),
            movement_wake: regional_input::MovementWake::default(),
            region_activity: Arc::default(),
            entity_chunk_changes: entity_chunks::EntityChunkChanges::default(),
            regional_entity_updates: RegionalEntityUpdates::default(),
            regional_actors: RwLock::default(),
            forced_chunks: std::sync::Mutex::new(FxHashSet::default()),
            ticking_areas,
            persistent_columns: ArcCell::from_pointee(FxHashSet::default()),
            game_test_chunk_forces: std::sync::Mutex::new(FxHashMap::default()),
            server,
            full_vanilla,
            block_entities: ShardMap::new(),
            live_sensor_count: std::sync::atomic::AtomicUsize::new(0),
            hopper_order: std::sync::atomic::AtomicU64::new(1),
            command_block_tick: std::sync::atomic::AtomicU64::new(0),
            hopper_moves: std::sync::Mutex::default(),
            player_admission: std::sync::Mutex::new(open),
            simulation: Arc::default(),
            block_edits: std::sync::OnceLock::new(),
            pending_operations: std::sync::atomic::AtomicUsize::new(0),
            pending_block_entity_migrations: crossbeam::queue::SegQueue::new(),
            custom_data: std::sync::Mutex::new(custom_data),
            custom_data_file,
            custom_block_entity_data: ShardMap::new(),
            encoded_chunk_cache: JavaByVersion::default(),
            bedrock_chunk_frames: Default::default(),
            entity_tracker: entity_tracker::EntityTracker::new(),
        }
    }

    /// Keeps columns active for this session, independently of operator commands.
    pub fn set_force_loaded_chunks(
        &self,
        positions: impl IntoIterator<Item = Vector2<i32>>,
        keep_loaded: bool,
    ) {
        let mut forced = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changes = Vec::new();
        for pos in positions {
            let changed = if keep_loaded {
                forced.insert(pos)
            } else {
                forced.remove(&pos)
            };
            if changed {
                changes.push(pos);
            }
        }
        if changes.is_empty() {
            return;
        }
        self.update_force_loaded_tickets(changes, keep_loaded);
        drop(forced);
        self.update_active_chunks();
    }

    /// Drops runtime tickets without removing operator-managed columns.
    pub fn clear_force_loaded_chunks(&self) -> usize {
        let mut forced = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = forced.len();
        if count != 0 {
            self.update_force_loaded_tickets(forced.drain(), false);
            drop(forced);
            self.update_active_chunks();
        }
        count
    }

    /// Checks public force tickets from explicit requests and ticking areas.
    #[must_use]
    pub fn is_chunk_force_loaded(&self, position: Vector2<i32>) -> bool {
        let forced = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        forced.contains(&position) || self.persistent_columns.load().contains(&position)
    }

    /// Collects public force tickets from explicit requests and ticking areas.
    #[must_use]
    pub fn force_loaded_chunks(&self) -> FxHashSet<Vector2<i32>> {
        let forced = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut columns = forced.clone();
        columns.extend(self.persistent_columns.load().iter().copied());
        columns
    }

    fn update_force_loaded_tickets(
        &self,
        changes: impl IntoIterator<Item = Vector2<i32>>,
        keep_loaded: bool,
    ) {
        // The public forced set owns one priority ticket per column. Test
        // structures keep their own temporary references in the same loader.
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in changes {
            if keep_loaded {
                loading.add_force_ticket(pos);
            } else {
                loading.remove_force_ticket(pos);
            }
        }
        loading.send_change();
    }

    #[expect(clippy::too_many_lines)]
    pub fn update_active_chunks(&self) {
        let server = self.server.upgrade();
        let players = self.players.load();
        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut forced_chunks = self.force_loaded_chunks();
        forced_chunks.extend(
            self.game_test_chunk_forces
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .keys()
                .copied(),
        );
        let mut active_chunks = self
            .active_chunks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut newly_active = Vec::new();
        let mut migrations = Vec::new();
        let mut published_chunks = Vec::new();
        let mut current_players =
            FxHashSet::with_capacity_and_hasher(players.len(), rustc_hash::FxBuildHasher);
        let mut spawn_centers = Vec::with_capacity(players.len());

        let spectators_generate_chunks =
            self.level_info.load().game_rules.spectators_generate_chunks;

        for player in players.iter() {
            if player.is_spectator() && !spectators_generate_chunks {
                continue;
            }
            let id = player.gameprofile.id;
            current_players.insert(id);
            // Spawn limits and simulation areas must see the same side of a boundary crossing.
            let center = player.get_entity().chunk_pos.load();
            spawn_centers.push(center);
            tracker.update_player(
                id,
                ActivePlayerArea {
                    center,
                    simulation_distance: server.as_ref().map_or(10, |s| {
                        i32::from(chunker::simulation_distance(player, &s.advanced_config))
                    }),
                },
                &mut active_chunks,
                &mut newly_active,
            );
        }
        // update_player inserted every current UUID while the tracker was locked.
        // Equal sizes now prove that no previous area needs to be removed.
        if tracker.players.len() != current_players.len() {
            let removed_players: Vec<_> = tracker
                .players
                .keys()
                .filter(|id| !current_players.contains(id))
                .copied()
                .collect();
            for id in removed_players {
                tracker.remove_player(id, &mut active_chunks);
            }
        }
        tracker.sync_forced_chunks(&forced_chunks, &mut active_chunks, &mut newly_active);

        for pos in newly_active {
            if self.level.is_chunk_loaded(&pos) && tracker.loaded_active_chunks.insert(pos) {
                migrations.push(pos);
            }
        }
        for change in self.level.loaded_chunk_changes() {
            match change {
                sculith_world::level::LoadedChunkChange::Loaded(pos) => {
                    published_chunks.push(pos);
                    if active_chunks.contains(&pos) && self.level.is_chunk_loaded(&pos) {
                        self.level.track_scheduled_chunk(&pos);
                        if tracker.loaded_active_chunks.insert(pos) {
                            migrations.push(pos);
                        }
                    }
                }
                sculith_world::level::LoadedChunkChange::Unloaded(pos) => {
                    if !self.level.is_chunk_loaded(&pos) {
                        tracker.loaded_active_chunks.remove(&pos);
                    }
                }
            }
        }
        let mut pending_migrations = FxHashSet::default();
        while let Some(pos) = self.pending_block_entity_migrations.pop() {
            pending_migrations.insert(pos);
        }
        for pos in pending_migrations {
            if active_chunks.contains(&pos) && self.level.is_chunk_loaded(&pos) {
                migrations.push(pos);
            }
        }
        let newly_inactive = std::mem::take(&mut tracker.newly_inactive);
        drop(active_chunks);
        drop(tracker);
        for pos in published_chunks {
            self.level.wake_deferred_fluid_edges(pos);
        }
        if !newly_inactive.is_empty() {
            self.queue_entity_chunk_changes(newly_inactive);
        }
        let spawnable_chunks = self
            .natural_spawn_chunk_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .count(spawn_centers);
        for pos in migrations {
            self.level.track_scheduled_chunk(&pos);
            self.migrate_pending_block_entities(pos);
        }

        self.spawn_state.store(Arc::new(SpawnState::new(
            spawnable_chunks,
            &self.entities,
            self,
        )));
    }

    fn process_poi_chunks(&self) {
        let Ok(receiver) = self.poi_chunk_receiver.try_lock() else {
            return;
        };
        if receiver.is_empty() {
            return;
        }
        // Keep the queue busy until the index is locked. An empty queue must
        // never expose a gap between removing a column and publishing it.
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for _ in 0..poi_scan::MAX_CHUNKS_PER_TICK {
            let Ok((_, chunk)) = receiver.try_recv() else {
                break;
            };
            if let Some(chunk) = chunk.upgrade() {
                poi_scan::scan_chunk(&mut storage, &chunk);
            }
        }
    }

    pub fn get_lighting_config(&self) -> LightingEngineConfig {
        self.server
            .upgrade()
            .map(|s| s.advanced_config.world.lighting)
            .unwrap_or_default()
    }

    /// Get the world folder name (e.g., `world`, `world_nether`, `world_the_end`).
    /// Falls back to "world" if the name cannot be determined.
    pub fn get_world_name(&self) -> &str {
        self.level
            .level_folder
            .root_folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("world")
    }

    /// Returns the configured shared world spawn block position and rotation.
    #[must_use]
    pub fn get_spawn_location(&self) -> (BlockPos, f32, f32) {
        let level_info = self.level_info.load();
        (
            BlockPos::new(level_info.spawn_x, level_info.spawn_y, level_info.spawn_z),
            level_info.spawn_yaw,
            level_info.spawn_pitch,
        )
    }

    #[must_use]
    pub fn is_in_spawn_protection(&self, player: &Player, position: &BlockPos) -> bool {
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        let radius = server.basic_config.spawn_protection;
        if radius == 0 {
            return false;
        }
        let spawn = self.get_spawn_location().0;
        spawn.0.x.abs_diff(position.0.x) <= radius
            && spawn.0.z.abs_diff(position.0.z) <= radius
            && !server.login_permission(
                &player.gameprofile.id,
                BUILD_AT_SPAWN,
                player.permission_lvl.load(),
            )
    }

    /// Only consult the permission registry in a protected column. This never
    /// grants game-mode, spawn-protection or plugin permissions.
    pub(crate) fn player_build_access(
        &self,
        player: &Player,
        position: BlockPos,
    ) -> Option<BuildAccess> {
        if self
            .level
            .read_chunk_sync(&position.chunk_position(), |chunk| {
                chunk.section.permits_player_build(position)
            })?
        {
            return Some(BuildAccess::Player);
        }
        self.server
            .upgrade()?
            .login_permission(
                &player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                player.permission_lvl.load(),
            )
            .then_some(BuildAccess::Unrestricted)
    }

    /// Item effects can target a different column from the clicked block.
    pub(crate) fn item_build_access(
        &self,
        player: &Player,
        position: BlockPos,
    ) -> Option<BuildAccess> {
        if self.is_in_spawn_protection(player, &position) {
            return None;
        }
        self.player_build_access(player, position)
    }

    pub(crate) fn set_block_from_item(
        self: &Arc<Self>,
        player: &Player,
        position: BlockPos,
        expected: BlockStateId,
        replacement: BlockStateId,
        flags: BlockFlags,
    ) -> bool {
        if !Arc::ptr_eq(self, &player.world()) {
            return false;
        }
        let Some(access) = self.item_build_access(player, position) else {
            return false;
        };
        self.set_block_with_access_if(&position, replacement, flags, access, |live| {
            live == expected && live != replacement
        })
        .is_some()
    }

    pub async fn shutdown(&self) {
        let _region_shutdown = self.region_activity.write().await;
        self.invalidate_region_layout();
        self.clear_prepared_chunk_mobs();
        self.cancel_block_edits();
        if let Err(error) = self.save_entity_snapshot().await {
            error!(%error, "Failed to save some entity columns on shutdown");
        }

        for chunk_pos in self.block_entities.keys() {
            self.save_block_entities(chunk_pos);
        }

        // Save portal POI to disk
        let save_result = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_all();
        if let Err(e) = save_result {
            error!("Failed to save portal POI: {e}");
        }

        let clock = WorldClockSnapshot::from(
            &*self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        self.level.shutdown_with_clock(Some(clock)).await;

        let writer = self.custom_data_file.lock_files().await;
        // An explicit unload has already saved this world while closing admission.
        let was_open = std::mem::take(
            &mut *self
                .player_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if was_open && let Err(err) = self.save_final_dimension_state(writer).await {
            error!(%err, world = %self.level.level_folder.root_folder.display(), "Failed to save dimension state on world shutdown");
        }
    }

    async fn save_entity_snapshot(&self) -> io::Result<()> {
        let entities = self.entities.load_full();
        entity_chunks::EntityWrites::prepare(
            self,
            &entities,
            self.level.live_entity_chunk_positions(),
        )
        .await?
        .commit(self, entity_chunks::SnapshotMode::Save);
        Ok(())
    }

    /// Refresh the saved data for an explicit save while the chunk is loaded.
    fn save_block_entities(&self, chunk_pos: Vector2<i32>) {
        let Some(block_entities) = self
            .block_entities
            .get(&chunk_pos)
            .map(|chunk_block_entities| chunk_block_entities.values().cloned().collect::<Vec<_>>())
        else {
            return;
        };

        for block_entity in block_entities {
            let nbt = self.block_entity_save_data(block_entity.as_ref());
            self.add_block_entity_nbt(block_entity.get_position(), &nbt);
        }
    }

    pub(crate) fn block_entity_save_data(&self, block_entity: &dyn BlockEntity) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        block_entity.write_internal(&mut nbt);
        if let Some(command) = block_entity.as_any().downcast_ref::<CommandBlockEntity>() {
            command.write_timers(&mut nbt);
        }
        if let Some(custom_data) = self
            .custom_block_entity_data
            .get(&block_entity.get_position())
            && !custom_data.is_empty()
        {
            nbt.put_compound(BLOCK_ENTITY_CUSTOM_DATA_TAG, custom_data.clone());
        }
        nbt
    }

    /// Broadcasts an entity status update / event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastEntityEvent(entity, event)`.
    pub fn broadcast_entity_event(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        let je_packet = CEntityStatus::new(entity.entity_id, java_status as i8);
        if bedrock_status == ActorEventID::None {
            self.send_to_tracking_players_and_self(entity, &je_packet);
        } else {
            let be_packet = SActorEvent {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: bedrock_status,
                data: VarInt(0),
                fire_at_position: None,
            };
            self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
        }
    }

    /// Broadcasts a damage event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastDamageEvent(entity, source)`.
    pub fn broadcast_damage_event(
        &self,
        entity: &Entity,
        damage_type_id: i32,
        source_entity_id: Option<i32>,
        cause_entity_id: Option<i32>,
        position: Option<Vector3<f64>>,
    ) {
        let je_packet = CDamageEvent::new(
            entity.entity_id.into(),
            damage_type_id.into(),
            source_entity_id.map(Into::into),
            cause_entity_id.map(Into::into),
            position,
        );
        self.send_to_tracking_players_and_self(entity, &je_packet);
    }

    /// Sends an entity status update to all players tracking the specified entity.
    pub fn send_entity_status(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        self.broadcast_entity_event(entity, java_status, bedrock_status);
    }

    pub fn send_remove_mob_effect(&self, entity: &Entity, effect_type: &'static StatusEffect) {
        let tick = self.get_world_age().max(0) as u64;
        let (je_packet, be_packet) =
            Self::mob_effect_removal_packets(entity.entity_id, effect_type, tick);
        self.send_mob_effect_packets(entity, effect_type, &je_packet, be_packet);
    }

    fn mob_effect_removal_packets(
        entity_id: i32,
        effect_type: &'static StatusEffect,
        tick: u64,
    ) -> (CRemoveMobEffect, Option<CMobEffect>) {
        let java = CRemoveMobEffect::new(entity_id.into(), VarInt(i32::from(effect_type.id)));
        let bedrock = effect_type.to_bedrock_id().map(|effect_id| CMobEffect {
            target_runtime_id: VarULong(entity_id as u64),
            event_id: CMobEffect::EVENT_REMOVE,
            effect_id: VarInt(effect_id),
            effect_amplifier: VarInt(0),
            show_particles: false,
            effect_duration_ticks: VarInt(0),
            tick: VarULong(tick),
            ambient: false,
        });
        (java, bedrock)
    }

    pub fn send_add_mob_effect(&self, entity: &Entity, effect: &sculith_data::potion::Effect) {
        let mut flags: i8 = 0;
        if effect.ambient {
            flags |= 0x01;
        }
        if effect.show_particles {
            flags |= 0x02;
        }
        if effect.show_icon {
            flags |= 0x04;
        }

        let je_packet = CUpdateMobEffect::new(
            VarInt(entity.entity_id),
            VarInt(i32::from(effect.effect_type.id)),
            VarInt(i32::from(effect.amplifier)),
            VarInt(effect.duration),
            flags,
        );

        let tick = self.get_world_age().max(0) as u64;
        let be_packet = effect
            .effect_type
            .to_bedrock_id()
            .map(|effect_id| CMobEffect {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: CMobEffect::EVENT_ADD,
                effect_id: VarInt(effect_id),
                effect_amplifier: VarInt(i32::from(effect.amplifier)),
                show_particles: effect.show_particles,
                effect_duration_ticks: VarInt(effect.duration),
                tick: VarULong(tick),
                ambient: effect.ambient,
            });

        self.send_mob_effect_packets(entity, effect.effect_type, &je_packet, be_packet);
    }

    fn route_current_mob_effect(
        entity: &Entity,
        effect_type: &StatusEffect,
        bedrock: &mut CMobEffect,
    ) -> bool {
        if !entity.entity_type.mob {
            return true;
        }
        let Some(id) = BedrockEffectParticles::viewer_effect_id(effect_type) else {
            return false;
        };
        bedrock.effect_id = VarInt(id);
        true
    }

    fn legacy_mob_effect_viewer(player: &Player) -> bool {
        player
            .client
            .bedrock()
            .is_none_or(|client| !client.is_current_protocol())
    }

    fn send_mob_effect_packets<J: ClientPacket + Sync>(
        &self,
        entity: &Entity,
        effect_type: &StatusEffect,
        java: &J,
        bedrock: Option<CMobEffect>,
    ) {
        let Some(mut bedrock) = bedrock else {
            self.send_to_tracking_players_and_self(entity, java);
            return;
        };
        let current = Self::route_current_mob_effect(entity, effect_type, &mut bedrock);
        if current && effect_type.id != StatusEffect::FREEZING.id {
            self.send_to_tracking_players_and_self_editioned(entity, java, &bedrock);
            return;
        }
        let accepts = |player: &Player| {
            player.client.supports_effect(effect_type)
                && (current || Self::legacy_mob_effect_viewer(player))
        };
        self.send_to_tracking_players_filtered_editioned(entity, java, &bedrock, accepts);
        if current
            && let Some(player) = self.get_player_by_id(entity.entity_id)
            && accepts(&player)
        {
            player.try_enqueue_packet_editioned(java, &bedrock);
        }
    }

    pub(crate) fn broadcast_mob_effect_application(
        &self,
        entity: &Entity,
        effect_type: &StatusEffect,
        java: &CUpdateMobEffect,
        bedrock: Option<CMobEffect>,
    ) {
        let Some(mut bedrock) = bedrock else {
            self.broadcast_to_chunk(entity.chunk_pos.load(), java);
            return;
        };
        let current = Self::route_current_mob_effect(entity, effect_type, &mut bedrock);
        self.broadcast_to_chunk_filtered_editioned(
            entity.chunk_pos.load(),
            java,
            &bedrock,
            |player| {
                player.client.supports_effect(effect_type)
                    && (current || Self::legacy_mob_effect_viewer(player))
            },
        );
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, entity: &Entity, packet: &P) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players(packet, self);
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_bedrock(packet, self);
        }
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_editioned(je_packet, be_packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self(packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self_editioned(je_packet, be_packet, self);
        } else if let Some(player) = self.get_player_by_id(entity.entity_id) {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        entity: &Entity,
        packet: &P,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered(packet, self, filter);
        }
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered_editioned(je_packet, be_packet, self, filter);
        }
    }

    pub(crate) fn send_to_tracking_players_editioned_with_java_followup<
        J1: ClientPacket + Sync,
        J2: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        entity: &Entity,
        je_primary: &J1,
        je_followup: &J2,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_editioned_with_java_followup(
                je_primary,
                je_followup,
                be_packet,
                self,
            );
        }
    }

    pub(crate) fn send_to_tracking_players_filtered_editioned_with_java_followup<
        J1: ClientPacket + Sync,
        J2: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        entity: &Entity,
        je_primary: &J1,
        je_followup: &J2,
        be_packet: &B,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered_editioned_with_java_followup(
                je_primary,
                je_followup,
                be_packet,
                self,
                filter,
            );
        }
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity: &Entity) -> bool {
        self.entity_tracker
            .is_tracked_by_any_player(entity.entity_id)
    }

    pub fn set_difficulty(&self, difficulty: Difficulty) {
        self.level_info.rcu(|current| {
            let mut updated = (**current).clone();
            updated.difficulty = difficulty;
            updated
        });
    }

    pub fn add_synced_block_event(&self, pos: BlockPos, r#type: u8, data: u8) {
        let mut queue = self
            .synced_block_event_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.push(BlockEvent { pos, r#type, data });
    }

    pub fn flush_synced_block_events(self: &Arc<Self>) {
        // THIS IS IMPORTANT
        // it prevents deadlocks and also removes the need to wait for a lock when adding a new synced block
        let events = {
            let mut queue = self
                .synced_block_event_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *queue)
        };

        for event in events {
            let block = self.get_block(&event.pos);
            if !self.block_registry.on_synced_block_event(
                block,
                self,
                &event.pos,
                event.r#type,
                event.data,
            ) {
                continue;
            }
            let chunk_pos = event.pos.chunk_position();
            self.broadcast_to_chunk_editioned(
                chunk_pos,
                &CBlockEvent::new(
                    event.pos,
                    event.r#type,
                    event.data,
                    VarInt(block.id.as_u16() as i32),
                ),
                &CBedrockBlockEvent {
                    block_position: event.pos,
                    event_type: event.r#type.into(),
                    event_value: event.data.into(),
                },
            );
        }
    }

    pub fn broadcast_java_clients<'a, P: ClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a JavaClient>,
    ) {
        Self::broadcast_java_clients_with_server(packet, recipients, None);
    }

    fn encode_broadcast<P: ClientPacket>(
        packet: &P,
        version: JavaMinecraftVersion,
    ) -> Option<bytes::Bytes> {
        match JavaClient::serialize_packet_for_version(packet, version) {
            Ok(data) => Some(data),
            Err(sculith_protocol::ser::WritingError::UnsupportedVersion(_)) => None,
            Err(err) => {
                error!(
                    "Failed to serialize {} for {version:?}: {err}",
                    std::any::type_name::<P>()
                );
                None
            }
        }
    }

    fn broadcast_java_clients_with_server<'a, P: ClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a JavaClient>,
        server: Option<&Weak<Server>>,
    ) {
        let mut encoded = JavaByVersion::<Option<_>>::default();
        let observers = server.and_then(PacketObserverHint::capture);
        for recipient in recipients {
            let version = recipient.version.load().native_codec();
            if let Some(data) = encoded
                .get_mut(version)
                .get_or_insert_with(|| Self::encode_broadcast(packet, version))
            {
                recipient
                    .try_enqueue_packet_data_with_observer_hint(data.clone(), observers.as_ref());
            }
        }
    }

    fn broadcast_java_clients_pair_with_server<'a, P1: ClientPacket, P2: ClientPacket>(
        primary: &P1,
        followup: &P2,
        recipients: impl Iterator<Item = &'a JavaClient>,
        server: Option<&Weak<Server>>,
    ) {
        let mut encoded = JavaByVersion::<Option<_>>::default();
        let observers = server.and_then(PacketObserverHint::capture);
        for recipient in recipients {
            let version = recipient.version.load().native_codec();
            let packets = encoded.get_mut(version).get_or_insert_with(|| {
                let primary = Self::encode_broadcast(primary, version)?;
                Some(match Self::encode_broadcast(followup, version) {
                    Some(next) => SharedJavaPackets::from([primary, next]),
                    None => SharedJavaPackets::from([primary]),
                })
            });
            if let Some(packets) = packets {
                recipient.try_enqueue_shared_with_observer_hint(packets, observers.as_ref());
            }
        }
    }

    pub(crate) fn broadcast_java_players<'a, P: ClientPacket>(
        packet: &P,
        players: impl Iterator<Item = &'a Arc<Player>>,
    ) {
        Self::broadcast_java_players_with_server(packet, players, None);
    }

    fn broadcast_java_players_with_server<'a, P: ClientPacket>(
        packet: &P,
        players: impl Iterator<Item = &'a Arc<Player>>,
        server: Option<&Weak<Server>>,
    ) {
        Self::broadcast_java_clients_with_server(
            packet,
            players.filter_map(|player| player.client.java()),
            server,
        );
    }

    fn broadcast_bedrock_grouped<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
    ) {
        Self::broadcast_bedrock_grouped_inner(packet, recipients, true, None);
    }

    fn broadcast_bedrock_grouped_with_observation<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
        observe: bool,
    ) {
        Self::broadcast_bedrock_grouped_inner(packet, recipients, observe, None);
    }

    fn broadcast_bedrock_grouped_with_server<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
        server: Option<&Weak<Server>>,
    ) {
        Self::broadcast_bedrock_grouped_inner(packet, recipients, true, server);
    }

    fn broadcast_bedrock_grouped_inner<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
        observe: bool,
        server: Option<&Weak<Server>>,
    ) {
        let mut recipients = recipients.peekable();
        let Some(first) = recipients.peek() else {
            return;
        };
        let observers = if observe {
            server
                .and_then(PacketObserverHint::capture)
                .or_else(|| first.packet_observer_hint())
        } else {
            None
        };
        match first.serialize_packet(packet) {
            Ok(bytes) => {
                for recipient in recipients {
                    if observe {
                        recipient.try_enqueue_broadcast(bytes.clone(), observers.as_ref());
                    } else {
                        recipient.try_enqueue_packet_data_unobserved(bytes.clone());
                    }
                }
            }
            Err(error) => {
                error!(%error, packet = std::any::type_name::<P>(), "Could not serialize Bedrock broadcast");
            }
        }
    }

    /// Broadcasts a packet to all connected players within the world.
    /// Please avoid this as we want to replace it with `broadcast_editioned`
    ///
    /// Sends the specified packet to every player currently logged in to the world.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_all<P: ClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(packet, players.iter());
    }

    fn broadcast_bedrock_spawned<P: BClientPacket>(&self, packet: &P) {
        self.broadcast_bedrock_spawned_with_observation(packet, true);
    }

    fn broadcast_bedrock_spawned_with_observation<P: BClientPacket>(
        &self,
        packet: &P,
        observe: bool,
    ) {
        let players = self.players.load();
        Self::broadcast_bedrock_grouped_with_observation(
            packet,
            players
                .iter()
                .filter(|player| player.bedrock_spawned.load(Ordering::SeqCst))
                .filter_map(|player| player.client.bedrock()),
            observe,
        );
    }

    pub fn broadcast_bedrock_all<P: BClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_bedrock_grouped(
            packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) => None,
            }),
        );
    }

    pub fn broadcast_system_message(&self, message: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(message, overlay);
        let be_packet = Self::component_to_bedrock_text(message);
        self.broadcast_editioned(&je_packet, &be_packet);
    }

    fn component_to_bedrock_text(message: &TextComponent) -> SText<'static> {
        match &*message.0.content {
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
            _ => SText::system_message(
                message
                    .0
                    .to_bedrock_legacy(sculith_util::translation::Locale::EnUs),
            ),
        }
    }

    pub fn broadcast_message(
        &self,
        message: &TextComponent,
        sender_name: &TextComponent,
        chat_type: u8,
        target_name: Option<&TextComponent>,
    ) {
        let be_packet = SText::new(message.clone().get_text(), sender_name.clone().get_text());
        let je_packet =
            CDisguisedChatMessage::new(message, (chat_type + 1).into(), sender_name, target_name);

        self.broadcast_editioned(&je_packet, &be_packet);
    }

    // This should replace broadcast_packet_all at some point
    pub fn broadcast_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        Self::broadcast_java_players(je_packet, players.iter());
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) => None,
            }),
        );
    }

    pub fn broadcast_chat_message(
        &self,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&Player) -> bool,
        sender_player: Option<&Arc<Player>>,
        chat_type: VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        let tracked = crate::net::chat::OutgoingChatMessage::create(message.clone());
        let mut was_fully_filtered = false;

        let players = self.players.load();
        for player in players.iter() {
            let filtered = is_filtered(player);
            tracked.send_to_player(player, filtered, chat_type, sender_name, target_name);
            was_fully_filtered |= filtered && message.is_fully_filtered();
        }

        if was_fully_filtered && let Some(sender) = sender_player {
            let filter_notice =
                TextComponent::translate(sculith_data::translation::java::CHAT_FILTERED_FULL, [])
                    .color_named(sculith_util::text::color::NamedColor::Red)
                    .italic();
            sender.send_system_message(&filter_notice);
        }
    }

    pub fn broadcast_secure_player_chat(
        &self,
        sender: &Arc<Player>,
        chat_message: &SChatMessage<'_>,
        decorated_message: &TextComponent,
    ) {
        let messages_sent: i32 = sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent;
        let sender_last_seen = {
            let cache = sender
                .signature_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.last_seen.as_ref().to_vec()
        };

        let link = crate::net::chat::SignedMessageLink::new(
            messages_sent,
            sender.gameprofile.id,
            Uuid::nil(),
        );
        let signed_body = crate::net::chat::SignedMessageBody::new(
            chat_message.message.to_string(),
            chat_message.timestamp,
            chat_message.salt,
            sender_last_seen,
        );
        let player_chat_msg = crate::net::chat::PlayerChatMessage::new(
            link,
            chat_message.signature.map(std::convert::Into::into),
            signed_body,
            Some(decorated_message.clone()),
            crate::net::chat::FilterMask::PassThrough,
        );

        self.broadcast_chat_message(
            &player_chat_msg,
            Player::is_text_filtering_enabled,
            Some(sender),
            (RAW + 1).into(),
            &TextComponent::empty(),
            None,
        );

        sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent += 1;
    }

    pub fn broadcast_packet_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        Self::broadcast_java_players(
            je_packet,
            players
                .iter()
                .filter(|p| !except.contains(&p.gameprofile.id)),
        );
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| {
                if except.contains(&p.gameprofile.id) {
                    return None;
                }
                match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) => None,
                }
            }),
        );
    }

    /// Broadcasts a packet to all connected players within the world, excluding the specified players.
    ///
    /// Sends the specified packet to every player currently logged in to the world, excluding the players listed in the `except` parameter.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_except<P: ClientPacket>(&self, except: &[uuid::Uuid], packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(
            packet,
            players
                .iter()
                .filter(|candidate| !except.contains(&candidate.gameprofile.id)),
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
        if let Ok(count) = u32::try_from(particle_count) {
            self.spawn_particles(particle, position, count, offset, max_speed);
        }
    }

    fn broadcast_texture<'a>(&self, packet: CParticle<'a>, texture: ParticleTexture<'a>) {
        if packet.particle_count < 0 {
            return;
        }
        let players = self.players.load();
        // The two palettes may encode the same shared state differently.
        // Group by protocol before serializing and reuse each point's bytes.
        for legacy in [false, true] {
            let mut viewers = players
                .iter()
                .filter_map(|p| p.client.bedrock())
                .filter(|client| {
                    let protocol = client.protocol_version.load(Ordering::Relaxed);
                    (protocol == sculith_world::BEDROCK_26_63_PROTOCOL) == legacy
                })
                .peekable();
            if viewers.peek().is_some() {
                textured_points(&packet, &texture, legacy, |event| {
                    Self::broadcast_bedrock_grouped(event, viewers.clone());
                    true
                });
            }
        }
        Self::broadcast_java_players(&packet.with_texture(texture), players.iter());
    }

    /// Spawns `minecraft:block` particles textured like the given block state.
    pub fn spawn_block_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        state_id: u16,
    ) {
        let Some(state) = sculith_data::BlockStateId::new(state_id) else {
            return;
        };
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            (sculith_data::particle::Particle::Block.to_id() as i32).into(),
            &[],
        );
        self.broadcast_texture(packet, ParticleTexture::Block(state));
    }

    /// Spawns `minecraft:item` particles textured like `stack`.
    pub fn spawn_item_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        stack: &ItemStack,
    ) {
        if stack.is_empty() {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            (sculith_data::particle::Particle::Item.to_id() as i32).into(),
            &[],
        );
        self.broadcast_texture(packet, ParticleTexture::Item(stack));
    }

    pub fn play_sound(&self, sound: Sound, category: SoundCategory, position: &Vector3<f64>) {
        self.play_sound_raw(sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event(
        &self,
        sound: &sculith_data::data_component_impl::IdOr<
            sculith_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_event_fine(sound, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event_fine(
        &self,
        sound: &sculith_data::data_component_impl::IdOr<
            sculith_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_packet_all(&packet);
    }

    pub fn play_sound_event_expect(
        &self,
        player: &Player,
        sound: &sculith_data::data_component_impl::IdOr<
            sculith_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            1.0,
            1.0,
            seed,
        );
        self.broadcast_packet_except(&[player.gameprofile.id], &packet);
    }

    pub fn play_sound_fine(
        &self,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_raw(sound as u16, category, position, volume, pitch);
    }

    /// Play a registered plugin sound in both editions. Simulation code may
    /// already send its own Bedrock level event alongside the Java sound.
    pub fn play_plugin_sound(
        &self,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_fine(sound, category, position, volume, pitch);
        if let Some(name) = crate::resource_pack::sounds::bedrock_event(self, sound.to_name())
            && let Some(packet) =
                sculith_protocol::bedrock::client::CPlaySound::new(name, position, volume, pitch)
        {
            let audible_chunks = f64::from(volume.max(1.0)).ceil() as i32;
            let chunk_pos = BlockPos::floored_v(*position).chunk_position();
            let players = self.players.load();
            let recipients = self.sound_audience(&players, chunk_pos, audible_chunks);
            Self::broadcast_bedrock_grouped(&packet, recipients.filter_map(|p| p.client.bedrock()));
        }
    }

    /// Plays a custom sound event by identifier for all players in range.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::random::<i64>();
        let packet = CSoundEffect::new(
            sculith_protocol::IdOr::Value(sculith_protocol::SoundEvent {
                sound_name: crate::resource_pack::sounds::java_name(sound_name.into()),
                range: None,
            }),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_packet_all(&packet);

        let name = crate::resource_pack::sounds::bedrock_event(self, sound_name)
            .unwrap_or_else(|| sound_name.to_owned());
        if let Some(packet) =
            sculith_protocol::bedrock::client::CPlaySound::new(name, position, volume, pitch)
        {
            self.broadcast_bedrock_all(&packet);
        }
    }

    /// Spawns a cluster of particles in the world for all players in range.
    pub fn spawn_particles(
        &self,
        particle: sculith_data::particle::Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        if !CParticle::supports_plain(particle) {
            return;
        }
        let Ok(count) = i32::try_from(count) else {
            return;
        };
        let packet = CParticle::new(
            false,
            false,
            pos,
            offset,
            max_speed,
            count,
            (particle.to_id() as i32).into(),
            &[],
        );
        self.broadcast_packet_all(&packet);
        broadcast_bedrock(self, particle, &packet);
    }

    /// Plays a Bedrock level sound for players close enough to hear it.
    pub fn play_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
    ) {
        self.send_bedrock_level_sound(sound_id, position, extra_data, true);
    }

    fn send_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
        observe: bool,
    ) {
        let packet = CLevelSoundEvent {
            sound_event: sound_id.to_string(),
            position: Vector3::new(position.x as f32, position.y as f32, position.z as f32),
            data: VarInt(extra_data),
            actor_identifier: String::new(),
            is_baby: false,
            is_global: false,
            actor_unique_id: 0,
            fire_at_position: None,
        };
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        let players = self.players.load();
        for player in self.sound_audience(&players, chunk_pos, 1) {
            if let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && (observe || client.is_current_protocol())
                && let Ok(data) = client.serialize_packet(&packet)
            {
                if observe {
                    client.try_enqueue_packet(data);
                } else {
                    client.try_enqueue_packet_data_unobserved(data);
                }
            }
        }
    }

    pub fn play_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_raw_expect(player, sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_raw(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::rng().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        self.broadcast_nearby_sound(&packet, position, volume, None);
    }

    fn broadcast_nearby_sound(
        &self,
        packet: &impl ClientPacket,
        position: &Vector3<f64>,
        volume: f32,
        except: Option<&Player>,
    ) {
        // Calculate the number of chunks the sound can be heard from based on its volume.
        let audible_chunks = f64::from(volume.max(1.0)).ceil() as i32;
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        let players = self.players.load();
        let recipients = self.sound_audience(&players, chunk_pos, audible_chunks);
        if let Some(player) = except {
            Self::broadcast_java_players(
                packet,
                recipients.filter(|p| p.gameprofile.id != player.gameprofile.id),
            );
        } else {
            Self::broadcast_java_players(packet, recipients);
        }
    }

    pub fn play_sound_raw_expect(
        &self,
        player: &Player,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::rng().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        self.broadcast_nearby_sound(&packet, position, volume, Some(player));
    }

    pub fn play_block_sound(&self, sound: Sound, category: SoundCategory, position: BlockPos) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound(sound, category, &new_vec);
    }

    pub fn play_block_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: BlockPos,
    ) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound_expect(player, sound, category, &new_vec);
    }

    pub(crate) fn process_player_packets(
        self: &Arc<Self>,
        players: &[Arc<Player>],
        commands: Option<&PlayerCommands>,
        allow_owner_commands: bool,
        mut inputs: Option<&mut tick_phases::PlayerInputs>,
    ) {
        let world_owner = allow_owner_commands.then_some(self);
        let commands = commands.map(
            |queue| crate::server::player_commands::PlayerCommandIngress { queue, world_owner },
        );
        // Different players' screens can mutate the same inventory.
        for player in players {
            if !player.can_tick_in(self) {
                continue;
            }
            let sample = inputs.as_ref().map(|_| {
                (
                    player.get_entity().chunk_pos.load(),
                    std::time::Instant::now(),
                )
            });
            player.process_inbound_packets_with_commands(commands, world_owner);
            if let (Some(inputs), Some((before, started))) = (inputs.as_deref_mut(), sample) {
                let timing = match player.client.as_ref() {
                    ClientPlatform::Bedrock(_) => &mut inputs.bedrock,
                    ClientPlatform::Java(_) => &mut inputs.java,
                };
                timing.record(
                    started.elapsed(),
                    before != player.get_entity().chunk_pos.load(),
                );
            }
        }
    }

    pub(crate) fn try_simulation(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.simulation.clone().try_lock_owned().ok()
    }

    pub(crate) fn is_open(&self) -> bool {
        *self
            .player_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn tick(self: &Arc<Self>, server: &Arc<Server>) {
        self.tick_simulation(server, None, None);
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) fn tick_simulation(
        self: &Arc<Self>,
        server: &Arc<Server>,
        deadline: Option<TickDeadline>,
        commands: Option<&PlayerCommands>,
    ) -> std::time::Duration {
        let coordinated = deadline.is_none();
        let start = std::time::Instant::now();
        let profile = tick_phases::profile();
        let record_entity_phases = profile.is_some_and(tick_phases::Profile::records_entity_phases);
        let record_player_phases = profile.is_some_and(tick_phases::Profile::records_player_phases);
        let record_prelude_phases =
            profile.is_some_and(tick_phases::Profile::records_prelude_phases);
        let sample_prelude_phase = || record_prelude_phases.then(std::time::Instant::now);

        self.flush_regional_navigation_updates();
        let navigation_done = sample_prelude_phase();
        self.flush_block_updates();
        let block_updates_done = sample_prelude_phase();
        self.flush_synced_block_events();
        let synced_events_done = sample_prelude_phase();
        self.update_active_chunks();
        let active_chunks_done = sample_prelude_phase();
        self.process_poi_chunks();
        let poi_chunks_done = sample_prelude_phase();
        self.tick_environment();
        let environment_done = sample_prelude_phase();
        raid::Raids::tick_world(self);

        let t_chunks = std::time::Instant::now();
        self.tick_chunks_inner(coordinated);
        let chunk_elapsed = t_chunks.elapsed();

        let players = self.players.load();
        let player_count = players.len();

        let sample_player_phase = || record_player_phases.then(std::time::Instant::now);
        let t_players = std::time::Instant::now();
        // Vanilla handles all packets before any player ticks
        let mut inputs = record_player_phases.then(tick_phases::PlayerInputs::default);
        self.process_player_packets(&players, commands, !coordinated, inputs.as_mut());
        let input_done = sample_player_phase();
        players
            .par_iter()
            .filter(|player| player.can_simulate_in(self))
            .for_each(|player| player.tick_with_deadline(server, deadline));
        let simulation_done = sample_player_phase();
        for cache in self.encoded_chunk_cache.values() {
            cache.clear();
        }
        let cache_clear_done = sample_player_phase();
        // The networking-only tick never enters world simulation.
        {
            let mut pushes = crate::entity::PlayerPushes::default();
            for player in players.iter().filter(|player| player.can_simulate_in(self)) {
                player.push_entities_with(&mut pushes);
            }
        }
        let push_done = sample_player_phase();
        // One player after another, before entities move, like vanilla `doTick` after the
        // level tick
        for player in players.iter().filter(|player| player.can_simulate_in(self)) {
            touch_entities(self, player);
        }
        let player_done = std::time::Instant::now();
        let player_elapsed = player_done.duration_since(t_players);

        // A scan based on an earlier entity list must keep newly registered work.
        let previous_actor_plan = self
            .regional_actors
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let entities_to_tick = self.entities.load();
        let entity_count = entities_to_tick.len();
        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let level_for_entities = self.level.clone();
        let active_dragon = dragon_fight::ActiveDragon::snapshot(self);

        let t_entities = std::time::Instant::now();
        let tickable: Vec<_> = entities_to_tick
            .par_iter()
            .filter_map(|entity| {
                let entity_chunk = entity.get_entity().chunk_pos.load();
                if !active_chunks.contains(&entity_chunk)
                    && !active_dragon
                        .as_ref()
                        .is_some_and(|fight| fight.includes(entity.as_ref(), entity_chunk))
                {
                    return None;
                }
                if !level_for_entities.is_chunk_loaded(&entity_chunk) {
                    return None;
                }
                Some((entity, entity_chunk))
            })
            .collect();
        let selection_done = record_entity_phases.then(std::time::Instant::now);
        let actor_plan =
            self.assign_regional_actors(server, &tickable, !coordinated, &previous_actor_plan);
        drop(previous_actor_plan);
        let assignment_done = record_entity_phases.then(std::time::Instant::now);

        // Entities that can affect each other tick in list order; separate islands run in
        // parallel.
        let islands_config = &server.advanced_config.world.entity_islands;
        let plan_islands = !entity_islands::plugins_observe_entity_ticks(server)
            && self
                .island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .should_plan(tickable.len());
        let islands = if plan_islands {
            let islands = (|| {
                if entity_islands::dense_tail(
                    tickable.iter().map(|(entity, _)| entity.as_ref()),
                    islands_config,
                ) {
                    return None;
                }
                let reports: Vec<_> = tickable
                    .par_iter()
                    .map(|(entity, _)| {
                        entity_islands::EntityReach::of(entity.as_ref(), islands_config)
                    })
                    .collect();
                if entity_islands::has_dominant_tail(&reports) {
                    return None;
                }
                let block_write_checks: Vec<_> = reports
                    .iter()
                    .zip(&tickable)
                    .map(|(report, (entity, _))| report.block_write_check(entity.as_ref()))
                    .collect();
                let mut reaches = entity_islands::resolve(reports, islands_config)?;
                entity_islands::prune_block_writes(self, &mut reaches, &block_write_checks)?;
                let nodes: Vec<_> = tickable
                    .iter()
                    .map(|(entity, _)| entity.get_entity().entity_id)
                    .zip(reaches)
                    .collect();
                let ticking: FxHashSet<i32> = nodes.iter().map(|(id, _)| *id).collect();
                let idle_entities: Vec<_> = entities_to_tick
                    .iter()
                    .map(|entity| entity.get_entity())
                    .filter(|entity| !ticking.contains(&entity.entity_id))
                    .map(|entity| (entity.entity_id, entity.bounding_box.load()))
                    .collect();
                // Includes the vehicle, like the pickup area.
                let player_bodies: Vec<_> = players
                    .iter()
                    .map(|player| (player.get_entity().entity_id, pickup_body(player).0))
                    .collect();
                let mut islands =
                    entity_islands::partition(&nodes, &idle_entities, &player_bodies)?;
                // Start the largest islands first.
                islands
                    .islands
                    .sort_by_key(|island| std::cmp::Reverse(island.len()));
                Some(islands)
            })();
            let parallel = self
                .island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_plan(islands.as_ref().map_or(tickable.len(), |islands| {
                    islands.islands.first().map_or(0, Vec::len)
                }));
            islands.filter(|_| parallel)
        } else {
            None
        };
        let planning_done = record_entity_phases.then(std::time::Instant::now);
        let used_parallel = record_entity_phases && islands.is_some();
        let first_order = self.level.reserve_entity_tick_orders(tickable.len());

        let server_ref = server.as_ref();
        let regional_item_timers = ItemEntity::timers_unobserved(server_ref);
        let tick_entity = |index: usize| {
            let (entity, _) = &tickable[index];
            order::set_entity_order(Some(first_order + index as u64 * order::ORDERS_PER_ENTITY));

            let base = entity.get_entity();
            if let Some(item) = (entity.as_ref() as &dyn std::any::Any).downcast_ref::<ItemEntity>()
            {
                let time = if regional_item_timers && actor_plan.contains(base.entity_id) {
                    ItemTimerStep::Region
                } else {
                    ItemTimerStep::World(deadline)
                };
                item.tick_from_world(entity.as_ref(), server_ref, time, deadline);
            } else if base.entity_type == &EntityType::EXPERIENCE_ORB
                && let Some(orb) =
                    (entity.as_ref() as &dyn std::any::Any).downcast_ref::<ExperienceOrbEntity>()
            {
                orb.tick_from_world(entity.as_ref(), server_ref, deadline);
            } else if let Some(thrown) = regional_thrown_item(entity.as_ref()) {
                thrown.tick_from_world(entity.as_ref(), server_ref, deadline);
            } else {
                base.tick_count.fetch_add(1, Relaxed);
                // Vanilla `rideTick`: a rider starts its tick without motion.
                if base.has_vehicle() {
                    base.velocity.store(Vector3::default());
                }
                if base.entity_type.mob {
                    regional_actors::tick_actor_with_deadline(base.entity_id, deadline, || {
                        entity.tick(entity.as_ref(), server_ref);
                    });
                } else {
                    entity.tick(entity.as_ref(), server_ref);
                }
            }
        };
        if let Some(islands) = islands {
            islands
                .islands
                .par_iter()
                .with_max_len(1)
                .for_each(|island| {
                    for &index in island {
                        #[cfg(debug_assertions)]
                        entity_islands::enter(&islands, tickable[index].0.get_entity().entity_id);
                        tick_entity(index);
                    }
                    order::set_entity_order(None);
                    #[cfg(debug_assertions)]
                    entity_islands::leave();
                });
        } else {
            for index in 0..tickable.len() {
                tick_entity(index);
            }
            order::set_entity_order(None);
        }
        let execution_done = record_entity_phases.then(std::time::Instant::now);
        // Vanilla `rideTick`: riders follow their vehicle's seat once it has moved
        tickable.par_iter().for_each(|(entity, _)| {
            if !entity.is_passenger() && entity.get_entity().has_passengers() {
                crate::entity::ride_tick_riders(entity.as_ref());
            }
        });
        let riders_done = record_entity_phases.then(std::time::Instant::now);
        self.order_tick_spawns();
        let entity_done = std::time::Instant::now();
        let entity_elapsed = entity_done.duration_since(t_entities);

        // Like vanilla `sendChanges`: before the next tick's packets
        entity_tracker::PlayerVelocities::dispatch(self, server, &players);
        let velocity_elapsed =
            tracing::enabled!(target: "sculith::benchmark", tracing::Level::TRACE)
                .then(|| entity_done.elapsed());
        let tracker_phases = self.entity_tracker.update_all_profiled(self, profile);

        let mut block_entities = BlockEntityTicks::default();
        if self.block_entities.len() < active_chunks.len() {
            for shard in self.block_entities.shards() {
                for (chunk_pos, chunk_block_entities) in shard.iter() {
                    if active_chunks.contains(chunk_pos) {
                        block_entities.add_chunk(chunk_block_entities);
                    }
                }
            }
        } else {
            for chunk_pos in active_chunks.iter() {
                if let Some(chunk_block_entities) = self.block_entities.get(chunk_pos) {
                    block_entities.add_chunk(&chunk_block_entities);
                }
            }
        }
        // Resolve inventory links only after releasing every chunk's actor guard.
        let block_entities = block_entities.plan(|pos| self.get_block_state_id_if_loaded(pos));
        let block_entity_count = block_entities.actors().len();

        let t_be = std::time::Instant::now();
        let regional_campfires = !coordinated && CampfireBlockEntity::timers_unobserved(server);
        let regional_outputs =
            regional_campfires && CampfireBlockEntity::outputs_unobserved(server);
        block_entities.for_each(|be| {
            if regional_campfires
                && let Some(campfire) =
                    (be.as_ref() as &dyn std::any::Any).downcast_ref::<CampfireBlockEntity>()
            {
                if !regional_outputs {
                    campfire.finish_regional_cooking(self);
                }
            } else {
                be.tick(self);
            }
        });
        // Drained after all ticks, so changes (hopper -> chest) land in the same tick.
        self.flush_comparator_updates(block_entities.actors());
        let block_entity_elapsed = t_be.elapsed();

        self.level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_change();

        if let Some(ref fight_mutex) = self.dragon_fight {
            dragon_fight::DragonFight::tick(fight_mutex, self);
        }

        let body_elapsed = start.elapsed();
        let movement_ns = self.movement_wake.finish_tick(
            body_elapsed,
            server.tick_rate_manager.nanoseconds_per_tick(),
        );
        if let (Some(profile), Some(tracker)) = (profile, tracker_phases) {
            let prelude_phases = (|| {
                let navigation_done = navigation_done?;
                let block_updates_done = block_updates_done?;
                let synced_events_done = synced_events_done?;
                let active_chunks_done = active_chunks_done?;
                let poi_chunks_done = poi_chunks_done?;
                let environment_done = environment_done?;
                Some(tick_phases::PreludePhases {
                    regional_navigation: navigation_done.duration_since(start),
                    block_updates: block_updates_done.duration_since(navigation_done),
                    synced_block_events: synced_events_done.duration_since(block_updates_done),
                    active_chunks: active_chunks_done.duration_since(synced_events_done),
                    poi_chunks: poi_chunks_done.duration_since(active_chunks_done),
                    environment: environment_done.duration_since(poi_chunks_done),
                    raids: t_chunks.duration_since(environment_done),
                })
            })();
            let player = (|| {
                let input_done = input_done?;
                let simulation_done = simulation_done?;
                let cache_clear_done = cache_clear_done?;
                let push_done = push_done?;
                Some(tick_phases::PlayerPhases {
                    input: input_done.duration_since(t_players),
                    inputs: inputs?,
                    simulation: simulation_done.duration_since(input_done),
                    cache_clear: cache_clear_done.duration_since(simulation_done),
                    push: push_done.duration_since(cache_clear_done),
                    touch: player_done.duration_since(push_done),
                })
            })();
            let entity = (|| {
                let selection_done = selection_done?;
                let assignment_done = assignment_done?;
                let planning_done = planning_done?;
                let execution_done = execution_done?;
                let riders_done = riders_done?;
                Some(tick_phases::EntityPhases {
                    start: t_entities,
                    selection: selection_done.duration_since(t_entities),
                    assignment: assignment_done.duration_since(selection_done),
                    planning: planning_done.duration_since(assignment_done),
                    execution: execution_done.duration_since(planning_done),
                    riders: riders_done.duration_since(execution_done),
                    spawn_order: entity_done.duration_since(riders_done),
                    tickable: tickable.len(),
                    plan_attempted: plan_islands,
                    used_parallel,
                })
            })();
            profile.record_world(tick_phases::WorldTick {
                world: self.uuid,
                tick: self.command_block_tick(),
                movement_ns,
                start,
                end: start + body_elapsed,
                prelude: t_chunks.duration_since(start),
                prelude_phases,
                tracker,
                player,
                entity,
                players: player_count,
                entities: entity_count,
                coordinated,
            });
        }
        let total_elapsed =
            body_elapsed.saturating_add(std::time::Duration::from_nanos(movement_ns));
        if let Some(velocity_elapsed) = velocity_elapsed {
            // The movement charged above ran before the tick, outside these intervals.
            let finish = body_elapsed
                .saturating_sub(t_be.duration_since(start))
                .saturating_sub(block_entity_elapsed);
            let nanos = |duration: std::time::Duration| {
                u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
            };
            tracing::trace!(
                target: "sculith::benchmark",
                "SCULITH_BENCH_WORLD_TICK world={} command_block_tick={} elapsed_ns={} chunk_ns={} player_ns={} entity_ns={} block_entity_ns={} players={} entities={} coordinated={} player_setup_ns={} entity_setup_ns={} velocity_ns={} finish_ns={}",
                self.uuid,
                self.command_block_tick(),
                nanos(total_elapsed),
                nanos(chunk_elapsed),
                nanos(player_elapsed),
                nanos(entity_elapsed),
                nanos(block_entity_elapsed),
                player_count,
                entity_count,
                coordinated,
                nanos(t_players.duration_since(t_chunks).saturating_sub(chunk_elapsed)),
                nanos(t_entities.duration_since(player_done)),
                nanos(velocity_elapsed),
                nanos(finish),
            );
        }
        if total_elapsed.as_millis() > 50 {
            debug!(
                "Slow Tick [{}ms]: Chunks: {:?} | Players({}): {:?} | Entities({}): {:?} | Block Entities({}): {:?}",
                total_elapsed.as_millis(),
                chunk_elapsed,
                player_count,
                player_elapsed,
                entity_count,
                entity_elapsed,
                block_entity_count,
                block_entity_elapsed,
            );
        }
        total_elapsed
    }

    fn send_block_updated(
        &self,
        position: &BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) {
        self.register_block_change(*position, new_state);
        if let Some(sequence) = self.navigation_change_sequence_for(position, old_state, new_state)
        {
            self.notify_navigation_block_changed(position, sequence);
        }
    }

    fn navigation_change_sequence_for(
        &self,
        position: &BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) -> Option<u64> {
        // Extracted collision lists are canonical VoxelShape.toAabbs() geometry.
        if old_state.to_state().collision_shapes == new_state.to_state().collision_shapes {
            return None;
        }
        let ticking = {
            let active = self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active.contains(&position.chunk_position())
        };
        ticking.then(|| {
            self.navigation_change_sequence
                .fetch_add(1, Ordering::AcqRel)
                + 1
        })
    }

    fn notify_navigation_block_changed(&self, position: &BlockPos, sequence: u64) {
        let entities = self.entities.load_full();
        let notify = |entity: &dyn EntityBase| {
            if let Some(mob) = entity.get_mob() {
                mob.get_mob_entity()
                    .on_navigation_block_changed(*position, self.uuid, sequence);
            }
        };
        // Native entities can implement their own get_mob. Built-in classifications
        // are stable for the lifetime of the registry snapshot.
        if let Some(server) = self.server.upgrade()
            && let Some(_native) = server.plugin_manager.try_without_native_code()
            && let Some(slots) = self.entity_index.cached_mob_slots(&entities)
        {
            for &slot in slots.iter() {
                notify(entities[slot].as_ref());
            }
            return;
        }
        for entity in entities.iter() {
            notify(entity.as_ref());
        }
    }

    pub fn register_block_change(&self, position: BlockPos, block_state_id: BlockStateId) {
        self.block_updates.queue_world([(position, block_state_id)]);
    }

    /// Queues block state changes for broadcast to nearby players.
    ///
    /// Call [`flush_block_updates`](Self::flush_block_updates) afterward to send the packets.
    pub fn queue_block_updates(&self, changes: &[(BlockPos, BlockStateId)]) {
        self.block_updates.queue_world(changes.iter().copied());
    }

    pub fn flush_block_updates(&self) {
        let Some(_publishing) = self.block_updates.try_publish() else {
            return;
        };
        let sections = self
            .block_updates
            .take_world_sections(|position| self.get_block_state_id_if_loaded(position));

        // TODO: Send light updates to update the wire directly next to a broken block
        for ((chunk_section, sent), updates) in sections {
            let chunk_pos = Vector2::new(chunk_section.x, chunk_section.z);
            let players = self.players.load();
            let recipients = || {
                players.iter().filter(|player| {
                    player
                        .watched_section
                        .load()
                        .is_within_distance(chunk_pos.x, chunk_pos.y)
                        && !sent.contains(player)
                })
            };
            let java = || recipients().filter_map(|player| player.client.java());
            let bedrock = || recipients().filter_map(|player| player.client.bedrock());
            let mut sent_both_layers = false;
            if let &[(block_pos, block_state_id)] = updates.as_slice() {
                let be_block_id = BlockState::to_be_network_id(block_state_id);
                Self::broadcast_java_clients(
                    &CBlockUpdate::new(block_pos, i32::from(block_state_id.as_u16()).into()),
                    java(),
                );
                Self::broadcast_bedrock_grouped(
                    &sculith_protocol::bedrock::client::CUpdateBlock::new(block_pos, be_block_id),
                    bedrock(),
                );
            } else {
                sent_both_layers = self.try_publish_bedrock_section(&updates, bedrock());
                if !sent_both_layers {
                    self.publish_individual_bedrock_blocks(&updates, bedrock());
                }

                Self::broadcast_java_clients(&CMultiBlockUpdate::new(&updates), java());
            }
            for (block_pos, _) in &updates {
                if let Some(block_entity) = self.get_block_entity(block_pos)
                    && let Some(nbt) = block_entity.chunk_data_nbt()
                {
                    let bytes = sculith_nbt::Nbt::from(nbt).write_unnamed();
                    Self::broadcast_java_clients(
                        &CBlockEntityData::new(
                            *block_pos,
                            VarInt(block_entity.get_id() as i32),
                            bytes.as_ref().into(),
                        ),
                        java(),
                    );
                }
            }
            if let &[(block_pos, block_state_id)] = updates.as_slice()
                && let Some(data) = self.bedrock_block_entity_data(block_state_id, block_pos)
            {
                Self::broadcast_bedrock_grouped(&CBlockActorData::new(block_pos, data), bedrock());
            }

            if sent_both_layers {
                continue;
            }
            let mut bedrock_water_packets = Vec::new();
            for (block_pos, block_state_id) in &updates {
                let water_state = bedrock_water_state(*block_state_id);
                let packet = sculith_protocol::bedrock::client::CUpdateBlock::with_layer(
                    *block_pos,
                    BlockState::to_be_network_id(water_state),
                    1,
                );
                bedrock_water_packets.push(packet);
            }

            for client in bedrock() {
                for packet in &bedrock_water_packets {
                    if let Ok(data) = client.serialize_packet(packet) {
                        client.try_enqueue_packet(data);
                    }
                }
            }
        }
    }

    pub fn tick_environment(self: &Arc<Self>) {
        let (is_night, time_of_day, autosave) = {
            let mut level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let advance_time = self.level_info.load().game_rules.advance_time;
            // The scheduler synchronizes time before this increment.
            level_time.tick(advance_time);

            // Auto-save logic
            if level_time.world_age % 100 == 0 {
                self.level.should_unload.store(true, Relaxed);
                self.queue_entity_chunk_changes(self.level.clean_memory());
                // If autosave is configured and this tick will trigger an autosave, don't double notify
                if self.level.autosave_ticks == 0 {
                    self.level.level_channel.notify();
                } else {
                    let autosave = self.level.autosave_ticks as i64;
                    if autosave == 0 || level_time.world_age % autosave != 0 {
                        self.level.level_channel.notify();
                    }
                }
            }
            let autosave_interval = self.level.autosave_ticks as i64;
            let autosave = autosave_interval > 0
                && self.level.save_enabled.load(Relaxed)
                && level_time.world_age % autosave_interval == 0;
            if autosave {
                self.level
                    .queue_autosave(WorldClockSnapshot::from(&*level_time));
            }
            (level_time.is_night(), level_time.time_of_day, autosave)
        };

        if autosave {
            self.queue_world_metadata_autosave();
        }

        let (should_reset_weather, weather_cycle_enabled) = self.edit_weather(|weather| {
            let cycle_active = weather.cycle_active(self);
            let delta = weather.step(cycle_active);
            ((weather.raining || weather.thundering, cycle_active), delta)
        });

        if is_night && self.should_skip_night() {
            let level_time = {
                let mut guard = self
                    .level_time
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let time = time_of_day + 24000;
                guard.set_time(time - time % 24000);
                guard.clone()
            };
            level_time.send_time(self);

            for player in self.players.load().iter() {
                player.wake_up();
            }

            if weather_cycle_enabled && should_reset_weather {
                self.set_weather_parameters(0, 0, false, false);
            }
        }
    }

    pub fn tick_chunks(self: &Arc<Self>) {
        self.tick_chunks_inner(true);
    }

    pub(crate) fn command_block_tick(&self) -> u64 {
        self.command_block_tick.load(Ordering::Acquire)
    }

    #[expect(clippy::too_many_lines)]
    fn tick_chunks_inner(self: &Arc<Self>, coordinated: bool) {
        self.command_block_tick.fetch_add(1, Ordering::AcqRel);
        let random_tick_speed = self.level_info.load().game_rules.random_tick_speed;

        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let tick_data =
            self.level
                .get_tick_data_with_regions(&active_chunks, random_tick_speed, |scheduled| {
                    // Read membership and its invalidation under the same locks as the writer.
                    let mut tracker = self
                        .active_chunk_tracker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let active = self
                        .active_chunks
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let plan = tracker
                        .tick_regions
                        .schedule_ticks(&active, scheduled, coordinated);
                    let layout = tracker.tick_regions.layout().clone();
                    drop(active);
                    self.publish_region_layout(&layout, coordinated);
                    drop(tracker);
                    plan
                });

        // A scheduled callback may update neighbours, execute commands or invoke a plugin.
        // Only isolated region work can run in parallel before the ordered merge.
        tick_data.run_scheduled(
            |scheduled| {
                let pos = scheduled.position;
                let block = self.get_block(&pos);
                let kind = scheduled.value.id;
                // Bubble column ticks also reconcile source water.
                let reconciles_water =
                    kind == Block::BUBBLE_COLUMN.id && block.id == Block::WATER.id;
                if (block.id == kind || reconciles_water)
                    && let Some(behaviour) = self.block_registry.block_behaviour(block.id)
                {
                    behaviour.on_scheduled_tick(OnScheduledTickArgs {
                        world: self,
                        block,
                        position: &pos,
                    });
                }
            },
            |scheduled| {
                let pos = scheduled.position;
                let fluid = self.get_fluid(&pos);
                // A replacement must wait for its own scheduled tick.
                if fluid.matches_type(scheduled.value)
                    && let Some(behaviour) = self.block_registry.fluid_behaviour(fluid.id)
                {
                    behaviour.on_scheduled_tick(self, fluid, &pos);
                }
            },
        );

        // Independent random samples remain parallel.
        let world = self.clone();
        tick_data
            .random_ticks
            .par_chunks(CHUNK_TICK_BATCH_SIZE)
            .for_each(|batch| {
                let world = world.clone();
                for scheduled_tick in batch {
                    let pos = scheduled_tick.position;
                    let (block, fluid) =
                        match (scheduled_tick.tick_block, scheduled_tick.tick_fluid) {
                            (true, true) => {
                                let (b, f) = world.get_block_and_fluid(&pos);
                                (Some(b), Some(f))
                            }
                            (true, false) => (Some(world.get_block(&pos)), None),
                            (false, true) => (None, Some(world.get_fluid(&pos))),
                            (false, false) => (None, None),
                        };

                    if let Some(block) = block
                        && let Some(sculith_block) = world.block_registry.block_behaviour(block.id)
                    {
                        sculith_block.random_tick(RandomTickArgs {
                            world: &world,
                            block,
                            position: &pos,
                        });
                    }

                    if let Some(fluid) = fluid
                        && let Some(fluid_behaviour) =
                            world.block_registry.fluid_behaviour(fluid.id)
                    {
                        fluid_behaviour.random_tick(fluid, &world, &pos);
                    }
                }
            });

        // 4. Calculate Spawn List (Sequential setup)
        let spawn_state = self.spawn_state.load();
        let (spawn_mobs, spawn_monsters, peaceful) = {
            let lock = self.level_info.load();
            (
                lock.game_rules.spawn_mobs,
                lock.game_rules.spawn_monsters,
                lock.difficulty == Difficulty::Peaceful,
            )
        };
        let spawn_enemies = !peaceful && spawn_monsters && spawn_mobs;
        let spawn_list = spawn_list_for_tick(self, &spawn_state, spawn_mobs, spawn_enemies);

        // 5. Chunk Weather (thunder, ice, snow, cauldron precipitation)
        for &chunk_pos in active_chunks.iter() {
            self.tick_chunk_weather(chunk_pos, random_tick_speed);
        }

        // 6. Sequential Chunk Spawners (vanilla `tickSpawningChunks`)
        if !spawn_list.is_empty() {
            let mut spawning_chunks = Vec::new();
            for pos in active_chunks.iter() {
                if let Some(chunk) = self.level.read_chunk_sync(pos, std::clone::Clone::clone) {
                    spawning_chunks.push((*pos, chunk));
                }
            }

            spawning_chunks.shuffle(&mut rng());

            for (pos, chunk) in spawning_chunks {
                self.tick_spawning_chunk(pos, &chunk, &spawn_list, &spawn_state);
            }
        }

        if spawn_mobs && self.dimension == Dimension::OVERWORLD {
            self.phantom_spawner.tick(self, spawn_enemies);
            self.cat_spawner.tick(self);
            self.village_siege.tick(self, spawn_enemies);
            self.wandering_trader_spawner.tick(self);
        }

        if coordinated {
            const INHABITED_TIME_BATCH_SIZE: usize = 1024;
            let positions: Vec<_> = active_chunks.iter().copied().collect();
            positions
                .into_par_iter()
                .with_min_len(INHABITED_TIME_BATCH_SIZE)
                .for_each(|pos| self.advance_chunk_inhabitation(pos));
        }
    }

    pub(crate) fn invalidate_region_layout(&self) {
        if !self.region_layout.load().is_empty() {
            self.reset_region_layout();
        }
    }

    #[expect(clippy::too_many_lines, reason = "orders regional work in one step")]
    pub(crate) fn advance_region_time(
        self: &Arc<Self>,
        owner: RegionId,
        chunks: &RegionChunks,
        deadline: TickDeadline,
    ) {
        let current = self.region_layout.load();
        let same_extent = current
            .chunks(owner)
            .is_some_and(|current| Arc::ptr_eq(current, chunks));
        let inhabited = owner != RegionLayout::INACTIVE;
        let owns = |pos| {
            let layout = self.region_layout.load();
            layout
                .chunks(owner)
                .is_some_and(|extent| Arc::ptr_eq(extent, chunks))
                && layout.owner(pos) == Some(owner)
        };
        if inhabited && same_extent {
            self.apply_regional_block_edits(&|pos| current.owner(pos) == Some(owner), &owns);
        }
        let region_server = (inhabited && same_extent)
            .then(|| self.server.upgrade())
            .flatten();
        let mut moved = Vec::new();
        if let Some(server) = &region_server {
            if let Some(ready) = current.entity_chunk_work(owner) {
                self.activate_regional_entity_chunks(server, owner, deadline, ready, &owns);
            }
            if let Some(input) = current.input(owner) {
                moved = input.drain(self, server, chunks, deadline, &owns);
            }
        }
        let regional_campfires = region_server
            .as_ref()
            .filter(|server| CampfireBlockEntity::timers_unobserved(server));
        for &pos in chunks.iter() {
            if !same_extent && current.owner(pos) != Some(owner) {
                continue;
            }
            if let Some(server) = regional_campfires {
                self.advance_regional_campfires(server, pos, owner, deadline, &owns);
            }
            if self.level.chunks_with_scheduled_ticks.contains_key(&pos) {
                let Some(chunk) = self.level.loaded_chunks.get_mut(&pos) else {
                    continue;
                };
                if inhabited {
                    chunk.inhabited_time.fetch_add(1, Relaxed);
                }
                let block = chunk.block_ticks.advance_for_batch(CHUNK_TICK_BATCH_SIZE);
                let fluid = chunk.fluid_ticks.advance();
                chunk.mark_dirty(true);
                if !inhabited {
                    continue;
                }
                let regional_block = block
                    .is_some_and(|block| self.block_registry.regional_tick(block.id).is_some());
                let regional_fluid = if block.is_none() {
                    fluid.and_then(|fluid| self.block_registry.regional_fluid(fluid))
                } else {
                    None
                };
                if !regional_block && regional_fluid.is_none() {
                    continue;
                }
                let expected = Arc::clone(&chunk);
                // The operation pins its own map entries. A neighboring chunk
                // can hash to the same shard, so release the write guard first.
                drop(chunk);
                let applied = if regional_block {
                    apply_regional_block_properties(
                        &self.level.loaded_chunks,
                        &expected,
                        CHUNK_TICK_BATCH_SIZE,
                        owns,
                        |block, position, state, read| {
                            self.regional_block_replacement(block.id, position, state, read)
                        },
                    )
                } else if let Some(fluid) = regional_fluid {
                    self.level.apply_regional_fluid_plan(
                        &expected,
                        fluid,
                        CHUNK_TICK_BATCH_SIZE,
                        |pos| owns(pos) && regional_flow_events_unobserved(self),
                        |position, state, read| match fluid {
                            RegionalFluid::Water => {
                                FlowingWater::regional_water_tick(self, position, state, read)
                            }
                            RegionalFluid::Lava => {
                                FlowingLava::regional_lava_tick(self, position, state, read)
                            }
                        },
                    )
                } else {
                    continue;
                };
                let Some(changes) = applied else {
                    continue;
                };
                if !changes.is_empty() {
                    self.queue_regional_block_updates(
                        changes
                            .iter()
                            .map(|&(position, _, state)| (position, state)),
                    );
                }
                for (position, old, new) in changes {
                    if regional_block
                        && let Some(release) = StoneButtonChange::prepare(old, false)
                        && release.state == new
                    {
                        self.play_regional_button_effects(position, &release);
                        tracing::trace!(?position, "Released stone button on its region");
                    }
                    if sculith_world::lighting::LightEngine::has_different_light_properties(
                        old.to_state(),
                        new.to_state(),
                    ) {
                        self.level
                            .light_engine
                            .update_lighting_at(&self.level, position);
                    }
                }
            } else if inhabited {
                self.advance_chunk_inhabitation(pos);
            }
        }
        if inhabited && same_extent {
            if let Some(server) = &region_server {
                self.advance_regional_actors(server, owner, deadline, &owns);
                self.advance_regional_navigation(server, owner, chunks, &owns);
            }
            self.flush_regional_block_updates(&owns);
        }
        if let Some(server) = region_server {
            self.refresh_areas_after_regional_moves(&server, moved);
        }
    }

    fn regional_block_replacement(
        &self,
        block: BlockId,
        position: BlockPos,
        state: BlockStateId,
        read: &dyn Fn(BlockPos) -> Option<BlockStateId>,
    ) -> Option<BlockStateId> {
        if !self.is_in_build_limit(position) {
            return None;
        }
        let read = |position| {
            self.is_in_build_limit(position)
                .then(|| read(position))
                .flatten()
        };
        match self.block_registry.regional_tick(block)? {
            RegionalBlockTick::Lamp => {
                RedstoneLamp::regional_replacement(&self.block_registry, position, state, &read)
            }
            RegionalBlockTick::StoneButton | RegionalBlockTick::PolishedBlackstoneButton => {
                self.regional_button_release(position, state, &read)
            }
            RegionalBlockTick::Target => {
                let replacement = TargetBlock::scheduled_replacement(state);
                if replacement == state {
                    return Some(state);
                }
                if replacement.has_analog_output_signal()
                    || self.server.upgrade().is_some_and(|server| {
                        server.plugin_manager.has_handlers::<BlockPhysicsEvent>()
                    })
                {
                    return None;
                }
                // The usual callback notifies neighbor blocks and their fluids.
                // Leave that work on the world owner whenever it can have an effect.
                for direction in BlockDirection::all() {
                    let neighbor = read(position.offset(direction.to_offset()))?;
                    let fluid = Self::get_fluid_from_state_id(neighbor);
                    if self
                        .block_registry
                        .block_behaviour(neighbor.to_block_id())
                        .is_some()
                        || self.block_registry.fluid_behaviour(fluid.id).is_some()
                    {
                        return None;
                    }
                }
                Some(replacement)
            }
        }
    }

    fn advance_chunk_inhabitation(&self, pos: Vector2<i32>) {
        self.level.read_chunk_sync(&pos, |chunk| {
            chunk.inhabited_time.fetch_add(1, Relaxed);
            chunk.mark_dirty(true);
        });
    }

    pub fn contains_any_liquid(&self, bounding_box: BoundingBox) -> bool {
        let min_x = bounding_box.min.x.floor() as i32;
        let max_x = bounding_box.max.x.ceil() as i32;
        let min_y = bounding_box.min.y.floor() as i32;
        let max_y = bounding_box.max.y.ceil() as i32;
        let min_z = bounding_box.min.z.floor() as i32;
        let max_z = bounding_box.max.z.ceil() as i32;

        for x in min_x..max_x {
            for y in min_y..max_y {
                for z in min_z..max_z {
                    let pos = BlockPos::new(x, y, z);
                    if self.get_fluid_and_fluid_state(&pos).0.id != Fluid::EMPTY.id {
                        return true;
                    }
                }
            }
        }

        false
    }

    // FlowingFluid.getFlow()
    pub fn get_fluid_velocity(
        &self,
        pos0: BlockPos,
        fluid0: &Fluid,
        state0: &FluidState,
    ) -> Vector3<f64> {
        let mut velo = Vector3::default();

        for dir in BlockDirection::horizontal() {
            let offset = dir.to_offset();
            let pos = pos0.offset(offset);

            let (neighbor_fluid, neighbor_state) = self.get_fluid_and_fluid_state(&pos);

            if neighbor_fluid.matches_type(fluid0) {
                let mut neighbor_height = neighbor_state.height;
                let mut amplitude = 0.0;

                if neighbor_height == 0.0 {
                    let state_id = self.get_block_state_id(&pos);
                    let block_id = state_id.to_block_id();
                    let block_state = state_id.to_state();

                    let blocks_movement = blocks_movement(block_state, block_id);

                    if !blocks_movement {
                        let down_pos = pos.down();
                        let (down_fluid, down_state) = self.get_fluid_and_fluid_state(&down_pos);

                        if down_fluid.matches_type(fluid0) {
                            neighbor_height = down_state.height;
                            if neighbor_height > 0.0 {
                                amplitude = f64::from(state0.height)
                                    - (f64::from(neighbor_height) - 0.888_888_9);
                            }
                        }
                    }
                } else if neighbor_height > 0.0 {
                    amplitude = f64::from(state0.height) - f64::from(neighbor_height);
                }

                if amplitude != 0.0 {
                    velo.x += f64::from(offset.x) * amplitude;
                    velo.z += f64::from(offset.z) * amplitude;
                }
            }
        }

        if state0.falling {
            for dir in BlockDirection::horizontal() {
                let pos = pos0.offset(dir.to_offset());

                if self.is_solid_face(fluid0.id, pos, dir.to_block_direction())
                    || self.is_solid_face(fluid0.id, pos.up(), dir.to_block_direction())
                {
                    if velo.length_squared() != 0.0 {
                        velo = velo.normalize();
                    }

                    velo.y -= 6.0;
                    break;
                }
            }
        }

        if velo.length_squared() == 0.0 {
            velo
        } else {
            velo.normalize()
        }
    }

    // FlowingFluid.isSolidFace()
    fn is_solid_face(&self, fluid0_id: u16, pos: BlockPos, direction: BlockDirection) -> bool {
        let id = self.get_block_state_id(&pos);

        let fluid = Fluid::from_state_id(id).unwrap_or(&Fluid::EMPTY);

        if Fluid::same_fluid_type(fluid.id, fluid0_id) {
            return false;
        }

        if direction == BlockDirection::Up {
            return true;
        }

        let block = Block::from_state_id(id);
        let state = BlockState::from_id(id);

        // Doesn't count blue ice or packed ice

        if block == &Block::ICE || block == &Block::FROSTED_ICE {
            return false;
        }

        state.is_side_solid(direction)
    }

    pub fn check_outline<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_outline_shape: bool,
        mut using_outline_shape: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.outline_shapes.is_empty() {
            // Apparently we need this for air and moving pistons

            return true;
        }

        let mut inside = false;
        'shapes: for shape in state.get_block_outline_shapes_at(&pos) {
            let outline_shape = shape.at_pos(pos);

            if outline_shape.intersects(bounding_box) {
                inside = true;

                if !use_outline_shape {
                    break 'shapes;
                }

                using_outline_shape(&outline_shape);
            }
        }

        inside
    }

    pub fn check_collision<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_collision_shape: bool,
        mut on_collision: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.is_air() || !state.is_solid() {
            return false;
        }

        let mut shapes = state
            .get_block_collision_shapes_at(&pos)
            .map(|shape| shape.at_pos(pos));

        if use_collision_shape {
            let mut collided = false;
            for collision_shape in shapes {
                if collision_shape.intersects(bounding_box) {
                    collided = true;
                    // Convert to BB and trigger the callback
                    on_collision(&collision_shape);
                }
            }
            collided
        } else {
            shapes.any(|s| s.intersects(bounding_box))
        }
    }

    pub(crate) fn for_each_non_air_block_in_box(
        &self,
        min: BlockPos,
        max: BlockPos,
        mut visit: impl FnMut(BlockPos, BlockStateId) -> std::ops::ControlFlow<()>,
    ) -> std::ops::ControlFlow<()> {
        let min_x = min.0.x.max(-30_000_000);
        let max_x = max.0.x.min(29_999_999);
        let min_y = min.0.y.max(self.get_bottom_y());
        let max_y = max.0.y.min(self.get_top_y());
        let min_z = min.0.z.max(-30_000_000);
        let max_z = max.0.z.min(29_999_999);
        if min_x > max_x || min_y > max_y || min_z > max_z {
            return std::ops::ControlFlow::Continue(());
        }

        let min_cx = min_x.div_euclid(16);
        let max_cx = max_x.div_euclid(16);
        let min_cz = min_z.div_euclid(16);
        let max_cz = max_z.div_euclid(16);
        for chunk_x in min_cx..=max_cx {
            let chunk_base_x = chunk_x * 16;
            let lx_start = (min_x.max(chunk_base_x) - chunk_base_x) as usize;
            let lx_end = (max_x.min(chunk_base_x + 15) - chunk_base_x) as usize;
            for chunk_z in min_cz..=max_cz {
                let chunk_base_z = chunk_z * 16;
                let lz_start = (min_z.max(chunk_base_z) - chunk_base_z) as usize;
                let lz_end = (max_z.min(chunk_base_z + 15) - chunk_base_z) as usize;
                if self
                    .level
                    .read_chunk_sync(&Vector2::new(chunk_x, chunk_z), |chunk| {
                        chunk.section.for_each_non_air_block_in_local_box(
                            lx_start,
                            lx_end,
                            min_y,
                            max_y,
                            lz_start,
                            lz_end,
                            |lx, y, lz, id| {
                                visit(
                                    BlockPos::new(
                                        chunk_base_x + lx as i32,
                                        y,
                                        chunk_base_z + lz as i32,
                                    ),
                                    id,
                                )
                            },
                        )
                    })
                    == Some(std::ops::ControlFlow::Break(()))
                {
                    return std::ops::ControlFlow::Break(());
                }
            }
        }
        std::ops::ControlFlow::Continue(())
    }

    // For adjusting movement
    pub fn get_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> (Vec<BoundingBox>, Vec<(usize, BlockPos)>) {
        let mut collisions = Vec::new();
        let mut positions = Vec::new();

        let min = BlockPos::floored_v(bounding_box.min.add_raw(0.0, -COLLISION_LOOK_BELOW, 0.0));
        let max = bounding_box.max_block_pos();

        let _ = self.for_each_non_air_block_in_box(min, max, |pos, id| {
            let state = BlockState::from_id(id);
            let block = Block::from_state_id(state.id);
            let mut collided = false;

            if block == &Block::POWDER_SNOW {
                if let Some(shape) =
                    crate::block::blocks::powder_snow::collision_shape_for_entity(entity, &pos)
                {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        collisions.push(shape);
                    }
                }
            } else {
                for shape in state.get_block_collision_shapes_at(&pos) {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        collisions.push(shape);
                    }
                }
            }

            if collided {
                positions.push((collisions.len(), pos));
            }
            std::ops::ControlFlow::Continue(())
        });

        (collisions, positions)
    }

    /// Vanilla `findFreePosition`: the point in `allowed_centers` closest to `preferred_center`
    /// where a box of `size` touches no block inside the world border.
    pub fn find_free_position(
        &self,
        source: &dyn EntityBase,
        allowed_centers: &BoundingBox,
        preferred_center: Vector3<f64>,
        size: Vector3<f64>,
    ) -> Option<Vector3<f64>> {
        let (collisions, _) =
            self.get_block_collisions(allowed_centers.expand(size.x, size.y, size.z), source);
        let border = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::nearest_free_center(allowed_centers, preferred_center, size, collisions, &border)
    }

    pub(crate) fn nearest_free_center(
        allowed_centers: &BoundingBox,
        preferred_center: Vector3<f64>,
        size: Vector3<f64>,
        collisions: Vec<BoundingBox>,
        border: &Worldborder,
    ) -> Option<Vector3<f64>> {
        let mut free_spots = vec![*allowed_centers];
        for shape in collisions {
            if !border.contains(shape.min.x, shape.min.z)
                || !border.contains(shape.max.x - 1.0E-5, shape.max.z - 1.0E-5)
            {
                continue;
            }
            let blocked = shape.expand(size.x / 2.0, size.y / 2.0, size.z / 2.0);
            free_spots = free_spots
                .iter()
                .flat_map(|spot| spot.subtract(&blocked))
                .collect();
        }
        free_spots
            .iter()
            .map(|spot| spot.closest_point_to(preferred_center))
            .min_by(|a, b| {
                (*a - preferred_center)
                    .length_squared()
                    .total_cmp(&(*b - preferred_center).length_squared())
            })
    }

    pub fn is_space_empty(&self, bounding_box: BoundingBox) -> bool {
        let min = bounding_box.min_block_pos();
        let max = bounding_box.max_block_pos();
        self.for_each_non_air_block_in_box(min, max, |pos, id| {
            let state = BlockState::from_id(id);
            if Self::check_collision(&bounding_box, pos, state, false, |_| ()) {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .is_continue()
    }

    /// No other entity that blocks building overlaps `entity`, ignoring its own vehicle group.
    pub fn is_unobstructed(&self, entity: &Entity) -> bool {
        let bounds = entity.bounding_box.load();
        let root_vehicle = entity.root_vehicle_id();
        let unobstructed = |other: &dyn EntityBase| {
            let other = other.get_entity();
            !other.is_alive() || !other.blocks_building || other.root_vehicle_id() == root_vehicle
        };
        self.get_entities_at_box(&bounds)
            .iter()
            .all(|other| unobstructed(other.as_ref()))
            && self
                .get_players_at_box(&bounds)
                .iter()
                .all(|player| player.is_spectator() || unobstructed(player.as_ref()))
    }

    /// A living, non-spectator player is within `range` of `pos`; a negative range matches any.
    pub fn has_nearby_alive_player(&self, pos: Vector3<f64>, range: f64) -> bool {
        self.players.load().iter().any(|player| {
            !player.is_spectator()
                && player.get_entity().is_alive()
                && (range < 0.0
                    || player.get_entity().pos.load().squared_distance_to_vec(&pos) < range * range)
        })
    }

    pub fn no_collision(&self, source: &dyn EntityBase, bounding_box: BoundingBox) -> bool {
        self.is_space_empty(bounding_box)
            && self.no_entity_collision(source, bounding_box)
            && self.no_border_collision(source, bounding_box)
    }

    pub fn no_entity_collision(&self, source: &dyn EntityBase, bounding_box: BoundingBox) -> bool {
        let average_size = ((bounding_box.max.x - bounding_box.min.x)
            + (bounding_box.max.y - bounding_box.min.y)
            + (bounding_box.max.z - bounding_box.min.z))
            / 3.0;
        if average_size < 1.0E-7 {
            return true;
        }

        let area = bounding_box.expand_all(1.0E-7);
        !self.get_all_at_box(&area).iter().any(|entity| {
            let other = entity.get_entity();
            !entity.is_spectator()
                && (other.entity_type == &EntityType::SHULKER
                    || other.entity_type == &EntityType::HAPPY_GHAST
                    || other.entity_type.has_tag(&tag::EntityType::C_BOATS))
                && !source.get_entity().is_passenger_of_same_vehicle(other)
        })
    }

    pub fn no_border_collision(&self, source: &dyn EntityBase, bounding_box: BoundingBox) -> bool {
        let border = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !border.is_inside_close_to_border(source.get_entity(), &bounding_box)
            || border.collision_shape_contains(&bounding_box)
    }

    /// Vanilla's `BlockView.getDismountHeight()`.
    /// Returns the Y surface height for dismounting at the given block position,
    /// or `f64::NEG_INFINITY` if no valid surface exists.
    pub fn get_dismount_height(&self, pos: &BlockPos) -> f64 {
        let state = self.get_block_state(pos);
        let max_y = state
            .get_block_collision_shapes_at(pos)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if max_y != f64::NEG_INFINITY {
            return max_y;
        }
        // No collision at pos — check block below
        let below = BlockPos(Vector3::new(pos.0.x, pos.0.y - 1, pos.0.z));
        let below_state = self.get_block_state(&below);
        let below_max_y = below_state
            .get_block_collision_shapes_at(&below)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if below_max_y >= 1.0 {
            below_max_y - 1.0
        } else {
            f64::NEG_INFINITY
        }
    }

    pub fn tick_spawning_chunk(
        self: &Arc<Self>,
        chunk_pos: Vector2<i32>,
        chunk: &Arc<ChunkData>,
        spawn_list: &Vec<&'static MobCategory>,
        spawn_state: &Arc<SpawnState>,
    ) {
        if spawn_list.is_empty() {
            return;
        }
        // TODO this.level.canSpawnEntitiesInChunk(chunkPos)
        spawn_for_chunk(
            self,
            chunk_pos,
            chunk,
            spawn_state,
            spawn_list,
            self.is_thundering(),
        );
    }

    fn tick_chunk_weather(self: &Arc<Self>, chunk_pos: Vector2<i32>, random_tick_speed: i64) {
        // Check the weather and loaded-chunk map only for positions selected
        // for work. Freezing still gets its normal attempts in clear weather.
        let mut rand_gen = rng();
        if rand_gen.random_range(0..100_000) == 0
            && self.is_raining()
            && self.is_thundering()
            && self.level.is_chunk_loaded(&chunk_pos)
        {
            self.tick_thunder(chunk_pos);
        }
        let samples = random_tick_speed.max(0);
        let min_x = chunk_pos.x << 4;
        let min_z = chunk_pos.y << 4;
        for _ in 0..samples {
            if rand_gen.random_range(0..48) == 0 && self.level.is_chunk_loaded(&chunk_pos) {
                let rand_val = rand_gen.random::<i32>() >> 2;
                let random_pos =
                    BlockPos::new(min_x + (rand_val & 15), 0, min_z + ((rand_val >> 8) & 15));
                self.tick_precipitation(random_pos);
            }
        }
    }

    pub fn tick_precipitation(self: &Arc<Self>, pos: BlockPos) {
        let top_pos = BlockPos::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        );
        let below_pos = top_pos.down();
        let biome = self.get_biome(&top_pos);

        if self.should_freeze_at(biome, &below_pos) {
            let allow = self.server.upgrade().is_none_or(|server| {
                let mut event = crate::plugin::api::events::block::block_form::BlockFormEvent::new(
                    below_pos,
                    &Block::ICE,
                );
                server.plugin_manager.fire_blocking(&server, &mut event);
                !event.cancelled
            });
            if allow {
                self.set_block_state(
                    &below_pos,
                    Block::ICE.default_state.id,
                    BlockFlags::NOTIFY_ALL,
                );
            }
        }

        if !self.is_raining() {
            return;
        }

        let max_snow_height = self
            .level_info
            .load()
            .game_rules
            .max_snow_accumulation_height;
        if max_snow_height > 0 && self.should_snow_at(biome, &top_pos) {
            let (top_block, top_state_id) = self.get_block_and_state_id(&top_pos);
            let next_snow_state = if top_block == &Block::SNOW {
                let mut props =
                    sculith_data::block_properties::SnowLikeProperties::from_state_id(top_state_id);
                let cap = max_snow_height.min(8) as u8;
                (props.layers < cap).then(|| {
                    props.layers += 1;
                    props.to_state_id(&Block::SNOW)
                })
            } else {
                Some(Block::SNOW.default_state.id)
            };
            if let Some(new_state_id) = next_snow_state {
                let allow = self.server.upgrade().is_none_or(|server| {
                    let mut event =
                        crate::plugin::api::events::block::block_form::BlockFormEvent::new(
                            top_pos,
                            &Block::SNOW,
                        );
                    server.plugin_manager.fire_blocking(&server, &mut event);
                    !event.cancelled
                });
                if allow {
                    self.set_block_state(&top_pos, new_state_id, BlockFlags::NOTIFY_ALL);
                }
            }
        }

        let below_biome = self.get_biome(&below_pos);
        if below_biome.weather.has_precipitation() {
            let is_rain = below_biome.weather.warm_enough_to_rain(
                below_pos.0.x,
                below_pos.0.y,
                below_pos.0.z,
                self.sea_level,
            );
            let (below_block, below_state_id) = self.get_block_and_state_id(&below_pos);
            if matches!(
                below_block.id,
                sculith_data::BlockId::CAULDRON
                    | sculith_data::BlockId::WATER_CAULDRON
                    | sculith_data::BlockId::POWDER_SNOW_CAULDRON
            ) {
                crate::block::blocks::cauldron::CauldronBlock::handle_precipitation(
                    self,
                    &below_pos,
                    below_block.id,
                    below_state_id,
                    is_rain,
                );
            }
        }
    }

    fn should_freeze_at(&self, biome: &sculith_data::biome::Biome, pos: &BlockPos) -> bool {
        if biome
            .weather
            .warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        let max_y = self.dimension.min_y + self.dimension.height;
        if pos.0.y < self.dimension.min_y || pos.0.y >= max_y {
            return false;
        }
        if self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        if self.get_block_state_id(pos) != Block::WATER.default_state.id {
            return false;
        }
        let is_water = |neighbor: BlockPos| {
            !self.level.is_chunk_loaded(&neighbor.chunk_position())
                || sculith_data::tag::Taggable::has_tag(
                    self.get_fluid(&neighbor),
                    &sculith_data::tag::Fluid::MINECRAFT_WATER,
                )
        };
        !(is_water(pos.west())
            && is_water(pos.east())
            && is_water(pos.north())
            && is_water(pos.south()))
    }

    fn should_snow_at(&self, biome: &sculith_data::biome::Biome, pos: &BlockPos) -> bool {
        if !biome.weather.has_precipitation()
            || biome
                .weather
                .warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        let max_y = self.dimension.min_y + self.dimension.height;
        if pos.0.y < self.dimension.min_y || pos.0.y >= max_y {
            return false;
        }
        if self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        let (block, state) = self.get_block_and_state(pos);
        (state.is_air() || block == &Block::SNOW)
            && crate::block::blocks::snow::can_place_at(self, pos)
    }

    fn tick_thunder(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let rand_value = rng().random::<i32>() >> 2;
        let random_pos = BlockPos(Vector3::new(
            (chunk_pos.x << 4) + (rand_value & 15),
            (rand_value >> 16) & 15,
            (chunk_pos.y << 4) + ((rand_value >> 8) & 15),
        ));
        let pos = self.find_lightning_target_around(random_pos);
        if !self.is_raining_at(&pos) {
            return;
        }
        let difficulty = crate::entity::mob::equipment::RegionalDifficulty::at(self, pos.to_f64());
        let is_trap = self.level_info.load().game_rules.spawn_mobs
            && rng().random::<f64>() < f64::from(difficulty.effective_difficulty) * 0.01
            && !sculith_data::tag::Taggable::has_tag(
                self.get_block(&pos.down()),
                &sculith_data::tag::Block::MINECRAFT_LIGHTNING_RODS,
            );
        if is_trap {
            let horse = crate::entity::r#type::from_type(
                &EntityType::SKELETON_HORSE,
                Vector3::new(f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z)),
                self,
                uuid::Uuid::new_v4(),
            );
            if let Some(skeleton_horse) =
                horse
                    .cast_any()
                    .downcast_ref::<crate::entity::passive::skeleton_horse::SkeletonHorseEntity>()
            {
                skeleton_horse.set_trap(true);
                crate::entity::ageable::AgeableMob::set_age(skeleton_horse, 0);
            }
            self.spawn_entity(horse);
        }
        let bolt = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos.to_f64().add_raw(0.5, 0.0, 0.5),
            self,
            uuid::Uuid::new_v4(),
        );
        if let Some(lightning) = bolt
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            lightning.set_visual_only(is_trap);
        }
        self.spawn_entity(bolt);
    }

    fn find_lightning_target_around(&self, pos: BlockPos) -> BlockPos {
        let mut center = BlockPos(Vector3::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        ));
        if let Some(rod) = self.find_lightning_rod(center) {
            return rod;
        }
        let max_y = self.dimension.min_y + self.dimension.height - 1;
        let search = BoundingBox::new(
            Vector3::new(
                f64::from(center.0.x),
                f64::from(center.0.y),
                f64::from(center.0.z),
            ),
            Vector3::new(
                f64::from(center.0.x + 1),
                f64::from(max_y + 2),
                f64::from(center.0.z + 1),
            ),
        )
        .expand(3.0, 3.0, 3.0);
        let mut targets: Vec<BlockPos> = self
            .get_entities_at_box(&search)
            .iter()
            .filter_map(|entity| entity.get_living_entity().map(|_| entity.get_entity()))
            .chain(
                self.get_players_at_box(&search)
                    .iter()
                    .map(|player| &player.living_entity.entity),
            )
            .filter(|entity| entity.is_alive() && self.can_see_sky(&entity.block_pos.load()))
            .map(|entity| entity.block_pos.load())
            .collect();
        if !targets.is_empty() {
            return targets.swap_remove(rng().random_range(0..targets.len()));
        }
        if center.0.y == self.dimension.min_y - 1 {
            center = center.up_height(2);
        }
        center
    }

    pub fn sections_to_village(&self, section: SectionPos) -> i32 {
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sections_to_village(section)
    }

    pub fn is_close_to_village(&self, pos: &BlockPos, section_distance: i32) -> bool {
        section_distance <= PoiStorage::MAX_VILLAGE_DISTANCE
            && self.sections_to_village(SectionPos::of(pos)) <= section_distance
    }

    pub fn is_village(&self, pos: &BlockPos) -> bool {
        self.is_close_to_village(pos, 1)
    }

    fn find_lightning_rod(&self, center: BlockPos) -> Option<BlockPos> {
        let (rod, _) = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_closest_where(center, LIGHTNING_ROD_SEARCH_RADIUS, |poi_type, rod_pos| {
                PoiType::from_name(poi_type) == Some(PoiType::LightningRod)
                    && rod_pos.squared_distance(&center)
                        <= LIGHTNING_ROD_SEARCH_RADIUS * LIGHTNING_ROD_SEARCH_RADIUS
                    && rod_pos.0.y
                        == self.get_heightmap_height(WorldSurface, rod_pos.0.x, rod_pos.0.z)
            })?;
        Some(rod.up())
    }

    pub fn get_world_age(&self) -> i64 {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age
    }

    /// Vanilla `MinecraftServer.forceGameTimeSynchronization`.
    ///
    /// Broadcasts current overworld `getGameTime()` with an empty clock map.
    /// Must run before [`crate::world::time::LevelTime::tick`]: the client
    /// already advanced to this number in `ClientLevel.tickTime()`. Sending the
    /// post-increment value, or a clock snapshot, makes `getGameTime()` hold
    /// for two client ticks, so `Entity.limitPistonMovement` does not reset
    /// `pistonDeltas` and clips the second honey/piston step at ±0.51.
    pub fn force_game_time_synchronization(&self, server: &Server) {
        let level_time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        level_time.send_game_time_sync(server);
    }

    pub(crate) fn synchronize_local_time(&self) {
        let time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        time.send_local_time_sync(self);
    }

    pub fn get_time_of_day(&self) -> i64 {
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day
    }

    pub fn set_time_of_day(&self, time: i64) {
        let level_time = {
            let mut guard = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.set_time(time);
            guard.clone()
        };
        level_time.send_time(self);
    }

    pub fn is_raining(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raining
    }

    pub(crate) fn sync_bedrock_weather(&self, client: &Arc<BedrockClient>) {
        self.weather_publications
            .queue_bedrock_sync(client.clone(), &self.weather);
        self.weather_publications.publish(self);
    }

    fn sync_java_weather(&self, player: &Arc<Player>) {
        self.weather_publications
            .queue_java_sync(player.clone(), &self.weather);
        self.weather_publications.publish(self);
    }

    fn edit_weather<T>(
        &self,
        change: impl FnOnce(&mut Weather) -> (T, weather::WeatherDelta),
    ) -> T {
        let (value, queued) = {
            let mut weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (value, delta) = change(&mut weather);
            (value, self.weather_publications.queue_change(delta))
        };
        if queued {
            self.weather_publications.publish(self);
        }
        value
    }

    pub(crate) fn set_weather_parameters(
        &self,
        clear_time: i32,
        rain_time: i32,
        raining: bool,
        thundering: bool,
    ) {
        self.edit_weather(|weather| {
            (
                (),
                weather.update_parameters(clear_time, rain_time, raining, thundering),
            )
        });
    }

    pub fn is_raining_at(&self, pos: &BlockPos) -> bool {
        self.is_raining() && self.rain_reaches(pos)
    }

    /// Test exposure after sampling the weather once for the entire entity.
    pub(crate) fn rain_reaches(&self, pos: &BlockPos) -> bool {
        if self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y {
            return false;
        }
        self.can_see_sky(pos)
            && self
                .get_biome(pos)
                .weather
                .is_rain_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
    }

    pub fn set_raining(&self, raining: bool) {
        if let Some(server) = self.server.upgrade()
            && let Some(world_arc) = self.weak_self().and_then(|world| world.upgrade())
        {
            let mut event =
                crate::plugin::api::events::world::weather_change::WeatherChangeEvent::new(
                    world_arc, raining,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        self.edit_weather(|weather| {
            let delta = if weather.raining == raining {
                weather::WeatherDelta::default()
            } else {
                weather.update_parameters(0, 0, raining, weather.thundering)
            };
            ((), delta)
        });
    }

    pub fn is_thundering(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thundering
    }

    pub fn set_thundering(&self, thundering: bool) {
        if let Some(server) = self.server.upgrade()
            && let Some(world_arc) = self.weak_self().and_then(|world| world.upgrade())
        {
            let mut event =
                crate::plugin::api::events::world::weather_change::ThunderChangeEvent::new(
                    world_arc, thundering,
                );
            server.plugin_manager.fire_blocking(&server, &mut event);
            if event.cancelled {
                return;
            }
        }
        self.edit_weather(|weather| {
            let delta = if weather.thundering == thundering {
                weather::WeatherDelta::default()
            } else {
                weather.update_parameters(0, 0, weather.raining, thundering)
            };
            ((), delta)
        });
    }

    /// Gets the y position of the first non air block from the top down
    pub fn get_top_block(&self, position: Vector2<i32>) -> i32 {
        let chunk_pos = Vector2::new(position.x >> 4, position.y >> 4);
        self.loaded_top_block(position, chunk_pos)
            .unwrap_or(self.dimension.min_y)
    }

    fn loaded_top_block(&self, position: Vector2<i32>, chunk_pos: Vector2<i32>) -> Option<i32> {
        let relative_x = (position.x & 15) as usize;
        let relative_z = (position.y & 15) as usize;

        self.level.read_chunk_sync(&chunk_pos, |chunk| {
            let height = chunk
                .heightmap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(
                    ChunkHeightmapType::WorldSurface,
                    position.x,
                    position.y,
                    self.dimension.min_y,
                );

            if height >= self.dimension.min_y {
                return height;
            }

            for y in (self.dimension.min_y..self.dimension.min_y + self.dimension.height).rev() {
                if let Some(block_id) = chunk
                    .section
                    .get_block_absolute_y(relative_x, y, relative_z)
                    && !is_air(block_id)
                {
                    return y;
                }
            }
            self.dimension.min_y
        })
    }

    /// Resolves a first placement while the world owner can read the current spawn terrain.
    pub(crate) fn initial_player_spawn(&self) -> Result<PlayerSpawnTransform, Vector2<i32>> {
        let info = self.level_info.load();
        let spawn = Vector2::new(info.spawn_x, info.spawn_z);
        let chunk_pos = Vector2::new(spawn.x >> 4, spawn.y >> 4);
        let top = self.loaded_top_block(spawn, chunk_pos).ok_or(chunk_pos)?;
        let y = if top > self.dimension.min_y {
            top + 1
        } else {
            info.spawn_y
        };
        Ok(PlayerSpawnTransform {
            position: Vector3::new(
                f64::from(spawn.x) + 0.5,
                f64::from(y),
                f64::from(spawn.y) + 0.5,
            ),
            yaw: info.spawn_yaw,
            pitch: info.spawn_pitch,
        })
    }

    pub fn get_heightmap_height(&self, height_map: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .unwrap_or(self.min_y)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn spawn_bedrock_player(
        &self,
        base_config: &BasicConfiguration,
        player: Arc<Player>,
        server: &Arc<Server>,
    ) {
        let Some(client) = player.client.bedrock() else {
            return;
        };
        client.send_packet(&CJigsawStructureData).await;
        client.send_packet(&CVoxelShapes).await;

        let level_info = self.level_info.load();
        let (rain_level, lightning_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        let runtime_id = player.entity_id() as u64;
        let PlayerSpawnTransform {
            position,
            yaw,
            pitch,
        } = PlayerSpawnTransform::capture(&player);

        // Todo make the data less spread
        let level_settings = LevelSettings {
            seed: self.level.seed.0,
            spawn_biome_type: 0,
            custom_biome_name: String::new(),
            dimension: VarInt(crate::entity::player::bedrock_dimension_id(&self.dimension)),
            generator_type: VarInt(1),
            world_gamemode: server
                .defaultgamemode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .gamemode
                .into(),
            hardcore: base_config.hardcore,
            difficulty: VarInt(level_info.difficulty as i32),
            spawn_position: BlockPos::new(
                level_info.spawn_x,
                level_info.spawn_y,
                level_info.spawn_z,
            ),
            has_achievements_disabled: false,
            editor_world_type: VarInt(0),
            is_created_in_editor: false,
            is_exported_from_editor: false,
            editor_level_migration_version: 0,
            day_cycle_stop_time: VarInt(-1),
            education_edition_offer: VarUInt(0),
            has_education_features_enabled: false,
            education_product_id: String::new(),
            rain_level,
            lightning_level,
            has_confirmed_platform_locked_content: false,
            was_multiplayer_intended: true,
            was_lan_broadcasting_intended: true,
            xbox_live_broadcast_setting: GamePublishSetting::Public,
            platform_broadcast_setting: GamePublishSetting::Public,
            commands_enabled: level_info.allow_commands,
            is_texture_packs_required: false,
            rule_data: self.bedrock_game_rules(&level_info.game_rules, &server.advanced_config.pvp),
            experiments: Experiments {
                toggles: Vec::new(),
                experiments_ever_toggled: false,
            },
            bonus_chest: false,
            has_start_with_map_enabled: false,
            permission_level: player.bedrock_permission_level() as u8,
            server_simulation_distance: server
                .advanced_config
                .networking
                .bedrock
                .simulation_distance
                .get()
                .into(),
            has_locked_behavior_pack: false,
            has_locked_resource_pack: false,
            is_from_locked_world_template: false,
            is_using_msa_gamertags_only: false,
            is_from_world_template: false,
            is_world_template_option_locked: false,
            is_only_spawning_v1_villagers: false,
            is_disabling_personas: false,
            is_disabling_custom_skins: false,
            emote_chat_muted: false,
            game_version: client.base_game_version().into(),
            limited_world_width: 0,
            limited_world_height: 0,
            new_nether: true,
            edu_shared_uri_button_name: String::new(),
            edu_shared_uri_link_uri: String::new(),
            force_experimental_gameplay: None,
            chat_restriction_level: 0,
            disable_player_interactions: false,
            server_editor_connection_policy: VarInt(0),
            allow_anonymous_block_drops_in_editor_worlds: false,
        };
        let level_name = level_info.level_name.clone();
        drop(level_info);

        let start_game = CStartGame {
            entity_id: VarLong(runtime_id as _),
            runtime_entity_id: VarULong(runtime_id),
            player_gamemode: player.gamemode.load().into(),
            // Bedrock represents the local player at eye height. The engine stores feet position.
            position: Vector3::new(
                position.x as f32,
                position.y as f32 + player.get_entity().entity_type.eye_height,
                position.z as f32,
            ),
            pitch,
            yaw,
            level_settings,
            level_id: String::new(),
            level_name,
            premium_world_template_id: String::new(),
            is_trial: false,
            // Vanilla rewind window so a tick-tagged `SetActorMotion` can replay a jump
            rewind_history_size: VarInt(40),
            server_authoritative_block_breaking: true,
            current_level_time: self.get_world_age() as _,
            enchantment_seed: VarInt(0),
            block_properties: Vec::new(),
            // TODO Make this unique
            multiplayer_correlation_id: Uuid::default().to_string(),
            enable_itemstack_net_manager: true,
            server_version: format!("Sculith {}", env!("CARGO_PKG_VERSION")),
            player_property_data: NbtCompound::new(),
            block_registry_checksum: 0,
            world_template_id: Uuid::nil(),
            enable_clientside_generation: false,
            blocknetwork_ids_are_hashed: true,
            server_auth_sounds: true,
            server_join_information: None,
            telemetry: ServerTelemetryData {
                server_id: String::new(),
                scenario_id: String::new(),
                world_id: String::new(),
                owner_id: String::new(),
            },
        };
        if let Ok(data) = client.serialize_packet(&start_game) {
            client.send_game_packet(data).await;
        }

        {
            use crate::entity::passive::bedrock_variants::{CHICKEN, COW, PIG};
            for (kind, variants) in [
                (&EntityType::COW, &COW),
                (&EntityType::PIG, &PIG),
                (&EntityType::CHICKEN, &CHICKEN),
            ] {
                if server.content.entity(kind) {
                    client.send_packet(&variants.definition).await;
                }
            }
            if server.content.entity(&EntityType::COPPER_GOLEM) {
                client
                    .send_packet(&*crate::entity::passive::copper_golem::GOLEM_PROPERTIES)
                    .await;
            }
            if server.content.entity(&EntityType::BEE) {
                client
                    .send_packet(&*crate::entity::passive::bee::NECTAR_PROPERTY)
                    .await;
            }
        }

        client.send_vanilla_biome_registry().await;

        let actors = CAvailableActorIdentifiers {
            identifiers: server.shared_resources.as_ref().map_or_else(
                || bytes::Bytes::from_static(VANILLA_ACTOR_IDENTIFIERS),
                |resources| resources.actor_identifiers.clone(),
            ),
        };
        client.send_packet(&actors).await;

        client.send_vanilla_item_registry().await;

        client
            .send_packet(&sculith_protocol::bedrock::client::CTrimData)
            .await;

        // Cache per server. Two embedded servers may select different modules.
        let legacy = !client.uses_26_70_layout();
        let block_hash = |id: i32| {
            if legacy {
                sculith_data::BlockState::legacy_bedrock_network_id(id as u32) as i32
            } else {
                id
            }
        };
        let creative = server.creative_content[usize::from(legacy)].get_or_init(|| {
            use crate::net::bedrock::play::player_inventory::{
                creative_item, decode_bedrock_creative_nbt,
            };
            use sculith_protocol::bedrock::client::creative_content::CCreativeContentPayload;

            let groups = sculith_data::bedrock_creative::CREATIVE_GROUPS
                .iter()
                .map(|g| {
                    let creative_category = match g.category {
                        1 => CreativeCategory::Construction,
                        2 => CreativeCategory::Nature,
                        3 => CreativeCategory::Equipment,
                        4 => CreativeCategory::Items,
                        5 => CreativeCategory::ItemCommandOnly,
                        _ => CreativeCategory::Undefined,
                    };
                    let icon_item = if g.icon_item_id != 0 {
                        NetworkItemDescriptor {
                            id: VarInt::from(g.icon_item_id),
                            stack_size: 1,
                            aux_value: VarUInt(g.icon_item_aux_value),
                            block_runtime_id: VarInt(block_hash(g.icon_block_state)),
                            nbt_data: decode_bedrock_creative_nbt(g.icon_nbt_b64),
                            place_on_blocks: Vec::new(),
                            destroy_blocks: Vec::new(),
                            shield_blocking_tick: 0,
                        }
                    } else {
                        NetworkItemDescriptor::default()
                    };

                    CreativeGroupInfoPayload {
                        creative_category,
                        name: g.name.to_string(),
                        group_icon_item: icon_item,
                    }
                })
                .collect::<Vec<_>>();

            let entries = sculith_data::bedrock_creative::CREATIVE_ENTRIES
                .iter()
                .enumerate()
                // Network IDs refer to the original table even when entries are omitted.
                .filter(|(_, entry)| {
                    creative_item(entry, legacy).is_some_and(|item| server.content.item(item))
                })
                .map(|(i, e)| CreativeItemEntryPayload {
                    id: VarUInt((i + 1) as u32),
                    item: NetworkItemDescriptor {
                        id: VarInt::from(e.item_id),
                        stack_size: 1,
                        aux_value: VarUInt(e.item_aux_value),
                        block_runtime_id: VarInt(block_hash(e.block_state)),
                        nbt_data: decode_bedrock_creative_nbt(e.nbt_b64),
                        place_on_blocks: Vec::new(),
                        destroy_blocks: Vec::new(),
                        shield_blocking_tick: 0,
                    },
                    group_index: VarUInt(e.group_index),
                })
                .collect::<Vec<_>>();

            CCreativeContentPayload { groups, entries }
        });
        let creative_content = CCreativeContent {
            groups: &creative.groups,
            entries: &creative.entries,
        };
        if let Ok(data) = client.serialize_packet(&creative_content) {
            client.send_game_packet(data).await;
        }

        let recipe_revision = server.recipe_manager.recipe_revision();
        let crafting_data =
            crate::net::bedrock::recipe::crafting_data(&server.recipe_manager, legacy);
        if let Ok(data) = client.serialize_packet(&crafting_data) {
            client.send_game_packet(data).await;
        }

        player.on_screen_handler_opened(&player.player_screen_handler);

        {
            let mut abilities = player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(player.gamemode.load());
        };

        let entity = &player.get_entity();
        let metadata = entity.bedrock_metadata();

        let actor_data = CSetActorData {
            target_runtime_id: VarULong(runtime_id),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: HashMap::new(),
                float_entries_list: HashMap::new(),
            },
            tick: VarULong(0),
        };
        if let Ok(data) = client.serialize_packet(&actor_data) {
            client.send_game_packet(data).await;
        }
        {
            let command_dispatcher = server.command_dispatcher.load();
            client_suggestions::send_bedrock_commands_packet(&player, server, &command_dispatcher);
        };
        player.send_abilities_update();

        client
            .enqueue_client_packet(&CUpdateAttributes {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: vec![
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.1,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.1,
                        name: "minecraft:movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.02,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.02,
                        name: "minecraft:underwater_movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 1.0,
                        current_value: 0.08,
                        default_min_value: 0.0,
                        default_max_value: 1.0,
                        default_value: 0.08,
                        name: "minecraft:gravity".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 400.0,
                        current_value: 400.0,
                        default_min_value: 0.0,
                        default_max_value: 400.0,
                        default_value: 400.0,
                        name: "minecraft:air".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.living_entity.health.load(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:health".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.hunger_manager.level.load().into(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:player.hunger".to_string(),
                        modifiers: Vec::new(),
                    },
                ],
                tick: VarULong(0),
            })
            .await;

        self.finish_initial_player_spawn(server, &player, recipe_revision)
            .await;
    }

    #[expect(clippy::too_many_lines)]
    pub async fn spawn_java_player(
        &self,
        base_config: &BasicConfiguration,
        player: &Arc<Player>,
        server: &Arc<Server>,
    ) {
        let dimensions: Vec<ResourceLocation> = server
            .dimensions
            .iter()
            .map(|d| ResourceLocation::from(d.minecraft_name))
            .collect();

        // This code follows the vanilla packet order
        let entity_id = player.entity_id();
        let gamemode = player.gamemode.load();
        debug!(
            "spawning player {}, entity id {}",
            player.gameprofile.name, entity_id
        );

        let Some(client) = player.client.java() else {
            return;
        };
        let last_death_location = player
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // Send the login packet for our new player
        client
            .send_packet(&CLogin::new(
                entity_id,
                base_config.hardcore,
                &dimensions,
                server
                    .advanced_config
                    .networking
                    .java
                    .max_players
                    .try_into()
                    .unwrap_or(u16::MAX.into()),
                server
                    .advanced_config
                    .networking
                    .java
                    .view_distance
                    .get()
                    .into(), //  TODO: view distance
                server
                    .advanced_config
                    .networking
                    .java
                    .simulation_distance
                    .get()
                    .into(), // TODO: sim view dinstance
                false,
                true,
                false,
                PlayerSpawnData::new(
                    self.dimension.clone(),
                    biome::hash_seed(self.level.seed.0), // seed
                    gamemode as u8,
                    player
                        .previous_gamemode
                        .load()
                        .map_or(-1, |gamemode| gamemode as i8),
                    false,
                    self.is_flat(),
                    last_death_location,
                    VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                    self.sea_level.into(),
                ),
                server.advanced_config.networking.java.online_mode,
                // This should stay true even when reports are disabled.
                // It prevents the annoying popup when joining the server.
                true,
            ))
            .await;

        // tab list before `level.addNewPlayer`.
        // Java drops a player spawn whose info entry is missing and never retries,
        // so this must precede entity tracking and the first chunks.
        let gameprofile = &player.gameprofile;
        let player_actions = [
            PlayerAction::AddPlayer {
                name: &gameprofile.name,
                properties: &gameprofile.properties.load(),
            },
            PlayerAction::UpdateGameMode(VarInt(gamemode as i32)),
            PlayerAction::UpdateListed(true),
            PlayerAction::UpdateLatency(VarInt(0)),
            PlayerAction::UpdateListOrder(VarInt(0)),
            PlayerAction::UpdateHat(true),
        ];
        let java_player = [sculith_protocol::java::client::play::Player {
            uuid: gameprofile.id,
            actions: &player_actions,
        }];
        let player_info_update = CPlayerInfoUpdate::new(Self::TAB_LIST_ADD_FLAGS, &java_player);

        client.enqueue_client_packet(&player_info_update).await;

        // If the player has a custom tab_list_name, send an update for it
        if let Some(tab_list_name) = player.get_tab_list_name() {
            let actions = [PlayerAction::UpdateDisplayName(Some(&tab_list_name))];
            let java_player = [sculith_protocol::java::client::play::Player {
                uuid: gameprofile.id,
                actions: &actions,
            }];
            client
                .enqueue_client_packet(&CPlayerInfoUpdate::new(
                    PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                    &java_player,
                ))
                .await;
        }

        // Here, we send all the infos of players who already joined.
        let mut players_tab_list_names = Vec::new();
        {
            let players = self.players.load();
            let mut data_to_process = Vec::new();
            for p in players.iter().filter(|p| p.can_simulate_in(self)) {
                let props_guard = p.gameprofile.properties.load();
                data_to_process.push((props_guard, p));
            }

            let mut current_player_data = Vec::new();
            for (properties, player) in &data_to_process {
                let chat_session = player
                    .chat_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let tab_list_name = player.get_tab_list_name();

                let mut player_actions = vec![PlayerAction::AddPlayer {
                    name: &player.gameprofile.name,
                    properties,
                }];

                if base_config.allow_chat_reports {
                    let initialized = chat_session.session_id != uuid::Uuid::nil()
                        && !chat_session.public_key.is_empty()
                        && !chat_session.signature.is_empty();
                    player_actions.push(PlayerAction::InitializeChat(initialized.then(|| {
                        InitChat {
                            session_id: chat_session.session_id,
                            expires_at: chat_session.expires_at,
                            public_key: chat_session.public_key.clone(),
                            signature: chat_session.signature.clone(),
                        }
                    })));
                }

                player_actions.extend([
                    PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
                    PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
                    PlayerAction::UpdateLatency(VarInt(
                        player.tab_list_latency.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateListOrder(VarInt(
                        player.tab_list_order.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateHat(true),
                ]);
                drop(chat_session);

                current_player_data.push((&player.gameprofile.id, player_actions));

                // Collect tab_list_names for sending later
                if tab_list_name.is_some() {
                    players_tab_list_names.push((player.gameprofile.id, tab_list_name));
                }
            }

            let mut action_flags = PlayerInfoFlags::ADD_PLAYER
                | PlayerInfoFlags::UPDATE_LISTED
                | PlayerInfoFlags::UPDATE_LATENCY
                | PlayerInfoFlags::UPDATE_LIST_PRIORITY
                | PlayerInfoFlags::UPDATE_GAME_MODE
                | PlayerInfoFlags::UPDATE_HAT;
            if base_config.allow_chat_reports {
                action_flags |= PlayerInfoFlags::INITIALIZE_CHAT;
            }

            let entries = current_player_data
                .iter()
                .map(|(id, actions)| java::client::play::Player {
                    uuid: **id,
                    actions,
                })
                .collect::<Vec<_>>();

            debug!("Sending player info to {}", player.gameprofile.name);
            client
                .enqueue_client_packet(&CPlayerInfoUpdate::new(action_flags.bits(), &entries))
                .await;

            // Send tab_list_names for existing players with custom names
            for (player_id, tab_list_name) in &players_tab_list_names {
                if let Some(name) = tab_list_name {
                    let actions = [PlayerAction::UpdateDisplayName(Some(name))];
                    let java_player = [sculith_protocol::java::client::play::Player {
                        uuid: *player_id,
                        actions: &actions,
                    }];
                    client
                        .enqueue_client_packet(&CPlayerInfoUpdate::new(
                            PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits(),
                            &java_player,
                        ))
                        .await;
                }
            }
        };

        // Send the current ticking state to the new player so they are in sync.
        server.tick_rate_manager.update_joining_player(player).await;

        // Permissions
        player.send_permission_lvl_update();

        // Difficulty of the world
        player.send_difficulty_update();
        {
            let command_dispatcher = server.command_dispatcher.load();

            client_suggestions::send_c_commands_packet(player, server, &command_dispatcher);
        };
        if client.version.load() < JavaMinecraftVersion::V_1_20_2
            && client.version.load() >= JavaMinecraftVersion::V_1_13
        {
            let version = client.version.load();
            let mut tags = Vec::new();
            for &key in sculith_data::tag::RegistryKey::NETWORK_KEYS {
                if sculith_data::tag::get_registry_key_tags(version, key)
                    .is_some_and(|map| !map.is_empty())
                {
                    tags.push(key);
                }
            }
            let packet = sculith_protocol::java::client::play::CUpdateTagsPlay::new(&tags);
            client.send_packet(&packet).await;
        }

        // Load chunks around the real spawn position before teleporting the client there.
        chunker::update_position(player);
        self.send_center_chunk(player).await;

        debug!("Sending player teleport to {}", player.gameprofile.name);
        player.send_initial_java_position(server).await;

        // A peer's skin and equipment follow its spawn in finish_pairing.
        // A player in the tab list may have no visible entity here yet.
        player.send_client_information();

        player.send_abilities_update();

        // Sync selected slot
        player.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
            player.get_inventory().get_selected_slot() as i8,
        ));

        if client.version.load() >= JavaMinecraftVersion::V_1_20_2 {
            // Start waiting for level chunks. Sets the "Loading Terrain" screen (Added in 1.20.2)
            debug!("Sending waiting chunks to {}", player.gameprofile.name);
            client
                .send_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0))
                .await;
        }

        self.worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .init_client(client);

        // Sends initial time
        player.send_time(self);

        // Sends initial scoreboard state
        player.send_scoreboard();

        let (spawn_block_pos, yaw, pitch) = {
            let level_info_lock = self.level_info.load();
            (
                BlockPos::new(
                    level_info_lock.spawn_x,
                    level_info_lock.spawn_y,
                    level_info_lock.spawn_z,
                ),
                level_info_lock.spawn_yaw,
                level_info_lock.spawn_pitch,
            )
        };

        client
            .send_packet(&CPlayerSpawnPosition::new(
                spawn_block_pos,
                yaw,
                pitch,
                self.dimension.minecraft_name.to_owned(),
            ))
            .await;

        self.sync_java_weather(player);

        let player_bossbars = server
            .bossbars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_player_bars(&player.gameprofile.id)
            .map(|bars| bars.into_iter().cloned().collect::<Vec<_>>());
        if let Some(bossbars) = player_bossbars {
            for bossbar in &bossbars {
                player.send_bossbar(bossbar);
            }
        }

        player.on_screen_handler_opened(&player.player_screen_handler);

        player.send_active_effects();
        player.breath_manager.send_air_supply(player);

        let recipe_revision = server.recipe_manager.recipe_revision();
        if let crate::net::ClientPlatform::Java(java_client) = player.client.as_ref()
            && server.advanced_config.recipe.send_recipes
            && java_client.version.load() >= JavaMinecraftVersion::V_1_21_2
        {
            let settings_packet = CRecipeBookSettings::default_closed();
            if let Ok(data) = java_client.serialize_packet(&settings_packet) {
                java_client.send_packet_now(data).await;
            }
            let book = server.recipe_manager.java_book();
            let add_packet = CRecipeBookAdd::new(true, book.recipes()).with_display_ids(
                |item| server.content.item(item),
                book.ids(),
                true,
            );
            if let Ok(data) = java_client.serialize_packet(&add_packet) {
                java_client.send_packet_now(data).await;
            }
        }
        self.finish_initial_player_spawn(server, player, recipe_revision)
            .await;
    }

    async fn finish_initial_player_spawn(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        recipe_revision: u64,
    ) {
        if !server.publish_initial_player(self, player).await || player.client.closed() {
            return;
        }
        server
            .recipe_manager
            .finish_initial_sync(player, recipe_revision);
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);
        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);

        server.plugin_manager.fire(server, &mut event).await;

        if player.client.closed() {
            return;
        }
        if !event.cancelled {
            player
                .world()
                .broadcast_system_message(&event.join_message, false);
            info!("{}", event.join_message.to_pretty_console());
        }
        server.notify_update_if_op(player);
        if let Some(client) = player.client.bedrock() {
            use crate::net::bedrock::rejoin_respawn::{self, RejoinPhase};
            rejoin_respawn::note(client, player, RejoinPhase::Joined);
        }
    }

    fn send_bedrock_player_equipment(&self, from: &Player) {
        let held_item = from.inventory.held_item();
        let off_hand = from
            .inventory
            .get_slot(sculith_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT);
        from.living_entity.send_bedrock_equipment(
            self,
            &[
                (EquipmentSlot::MAIN_HAND, held_item),
                (EquipmentSlot::OFF_HAND, off_hand),
            ],
            true,
        );
    }

    pub fn send_world_info(&self, player: &Arc<Player>) {
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                self.worldborder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .init_client(client);
                self.sync_java_weather(player);
            }
            ClientPlatform::Bedrock(client) => {
                self.sync_bedrock_game_rules(client);
                self.sync_bedrock_weather(client);
                self.scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send_command_completions(self, client);
                ticking_area_completions::send_current(self, client);
                if let Some(server) = self.server.upgrade() {
                    server.tag_completions.send_current(client);
                }
            }
        }
        player.send_difficulty_update();
        player.send_time(self);

        // TODO: World spawn (compass stuff)

        if let ClientPlatform::Java(client) = player.client.as_ref()
            && client.version.load() >= JavaMinecraftVersion::V_1_20_2
        {
            player.try_send_client_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0));
        }

        player.send_client_information();
        // The client just re-created the player entity (respawn or dimension change), so
        // it dropped its entity data; push it again or things like the second skin layer
        // stay hidden until the next change.
        player.get_entity().refresh_synced_data();

        chunker::update_position(player);
    }

    pub fn explode(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let explosion = Explosion::new(power, position, self.get_block_interaction(interaction));
        self.run_explosion(&explosion);
    }

    /// Explodes at `position` with `source` as the entity that exploded.
    pub fn explode_from(
        self: &Arc<Self>,
        source: &dyn EntityBase,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let explosion = Explosion::new(power, position, self.get_block_interaction(interaction))
            .with_source(source);
        self.run_explosion(&explosion);
    }

    pub fn explode_with_calculator(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    ) {
        let mut explosion =
            Explosion::new(power, position, self.get_block_interaction(interaction));
        if let Some(calc) = damage_calculator {
            explosion = explosion.with_damage_calculator(calc);
        }
        self.run_explosion(&explosion);
    }

    #[must_use]
    pub fn get_block_interaction(&self, interaction: ExplosionInteraction) -> BlockInteraction {
        let game_rules = &self.level_info.load().game_rules;
        match interaction {
            ExplosionInteraction::None => BlockInteraction::Keep,
            ExplosionInteraction::Block => {
                Self::get_destroy_type(game_rules.block_explosion_drop_decay)
            }
            ExplosionInteraction::Mob => {
                if game_rules.mob_griefing {
                    Self::get_destroy_type(game_rules.mob_explosion_drop_decay)
                } else {
                    BlockInteraction::Keep
                }
            }
            ExplosionInteraction::Tnt => {
                Self::get_destroy_type(game_rules.tnt_explosion_drop_decay)
            }
            ExplosionInteraction::Trigger => BlockInteraction::TriggerBlock,
        }
    }

    #[must_use]
    pub const fn get_destroy_type(drop_decay: bool) -> BlockInteraction {
        if drop_decay {
            BlockInteraction::DestroyWithDecay
        } else {
            BlockInteraction::Destroy
        }
    }

    pub fn run_explosion(self: &Arc<Self>, explosion: &Explosion<'_>) {
        self.try_run_explosion(explosion, || true);
    }

    /// Commit the source state only after all explosion vetoes, before the first hit.
    pub(crate) fn try_run_explosion(
        self: &Arc<Self>,
        explosion: &Explosion<'_>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let position = explosion.center();
        let power = explosion.power();
        let mut event = crate::plugin::api::events::entity::entity_explode::EntityExplodeEvent::new(
            explosion
                .source()
                .map_or(0, |source| source.get_entity().entity_id),
            position,
            power,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled || !commit() {
            return false;
        }

        // Evaluate vibration occlusion while the blast's original cover still exists.
        self.emit_game_event_with_context(
            sculith_data::game_event::GameEvent::Explode.name(),
            position,
            &game_event::GameEventContext {
                source_entity: explosion.source(),
            },
        );
        let block_count = explosion.explode(self);
        let packet = CExplosion::new(
            position,
            power,
            block_count as i32,
            None,
            VarInt(explosion.particle() as i32),
            IdOr::<SoundEvent>::Id(explosion.sound() as u16),
        );
        let players = self.players.load();
        let audience = || {
            players.iter().filter(|player| {
                player.initial_spawn_complete.load(Ordering::Acquire)
                    && !player.get_entity().is_removed()
                    && Arc::ptr_eq(&player.get_entity().world.load(), self)
                    && player.position().squared_distance_to_vec(&position) <= 64.0 * 64.0
            })
        };
        Self::broadcast_java_players(&packet, audience());
        if let Some((particles, sound)) = explosion.bedrock_effects() {
            // A packet hook can move a viewer out of range or to another world.
            let viewers = || audience().filter_map(|player| player.client.bedrock());
            Self::broadcast_bedrock_grouped(&particles, viewers());
            Self::broadcast_bedrock_grouped(&sound, viewers());
        }
        true
    }

    pub(crate) fn despawn_dead_java_player_for_bedrock(&self, subject: &Entity) {
        let Some(player) = self.get_player_by_id(subject.entity_id) else {
            return;
        };
        if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
            if let Some(tracked) = self.entity_tracker.get_tracked_entity(subject.entity_id) {
                tracked.retire_bedrock_camera_viewers();
            }
            self.broadcast_to_chunk_bedrock(
                subject.chunk_pos.load(),
                &CRemoveActor::new(VarLong(subject.entity_id.into())),
            );
        }
    }

    pub(crate) fn refresh_java_player_for_bedrock(&self, subject: &Player) {
        if !matches!(subject.client.as_ref(), ClientPlatform::Java(_)) {
            return;
        }

        let remove = CRemoveActor::new(VarLong(subject.entity_id().into()));

        let Some(tracked) = self.entity_tracker.get_tracked_entity(subject.entity_id()) else {
            return;
        };
        for recipient in self.players.load().iter() {
            if tracked.is_seen_by(&recipient.gameprofile.id)
                && let ClientPlatform::Bedrock(client) = recipient.client.as_ref()
            {
                client.retire_camera_attachment(Some(subject.entity_id()));
                client.try_enqueue_client_packet(&remove);
                subject.send_bedrock_spawn_packet(client);
            }
        }
    }

    pub async fn respawn_player(self: &Arc<Self>, player: &Arc<Player>, alive: bool) {
        player.respawn_in(self, alive).await;
    }

    /// Returns true if enough players are sleeping and we should skip the night.
    pub fn should_skip_night(&self) -> bool {
        let players = self.players.load();

        let eligible_players: Vec<_> = players
            .iter()
            .filter(|player| {
                !player
                    .sleeping_ignored
                    .load(std::sync::atomic::Ordering::Relaxed)
            })
            .collect();
        let player_count = eligible_players.len();
        let sleeping_player_count = eligible_players
            .iter()
            .filter(|player| {
                player.is_sleeping() && player.get_sleep_timer() >= Player::FULL_SLEEP_TICKS
            })
            .count();
        drop(players);

        if player_count == 0 {
            return false;
        }

        let sleep_percentage = self
            .level_info
            .load()
            .game_rules
            .players_sleeping_percentage
            .clamp(0, 100);
        let required_sleeping =
            ((player_count as f64 * sleep_percentage as f64) / 100.0).ceil() as usize;
        let required_sleeping = required_sleeping.max(1);

        sleeping_player_count >= required_sleeping
    }

    /// Gets a `Player` by an entity id
    pub fn get_player_by_id(&self, id: i32) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_id(&self.players.load_full(), id)
            .inspect(|_| entity_islands::check_reached(id))
    }

    /// Gets an entity by an entity id
    pub fn get_entity_by_id(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        if let Some(entity) = self.entity_index.by_id(&self.entities.load_full(), id) {
            entity_islands::check_reached(id);
            return Some(entity);
        }
        if let Some(player) = self
            .entity_index
            .player_by_id(&self.players.load_full(), id)
        {
            entity_islands::check_reached(id);
            return Some(player as Arc<dyn EntityBase>);
        }
        None
    }

    /// Gets a `Player` by a username
    pub fn get_player_by_name(&self, name: &str) -> Option<Arc<Player>> {
        for player in self.players.load().iter() {
            if player.gameprofile.name.eq_ignore_ascii_case(name) {
                return Some(player.clone());
            }
        }
        None
    }

    // Gets all entities at a Box
    pub fn get_all_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query(self.entities.load_full(), *aabb)
            .chain(
                self.entity_index
                    .query_players(self.players.load_full(), *aabb)
                    .map(|p| p as Arc<dyn EntityBase>),
            )
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    // Gets all non Player entities at a Box
    pub fn get_entities_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query(self.entities.load_full(), *aabb)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    /// Multi-part actors appear once. Players follow the other targets.
    pub(crate) fn projectile_targets_at_box(
        &self,
        aabb: &BoundingBox,
        skip_arrows: bool,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let actors =
            self.entity_index
                .query_flight_targets(self.entities.load_full(), *aabb, skip_arrows);
        let players = self
            .entity_index
            .query_players(self.players.load_full(), *aabb);
        actors
            .chain(players.map(|player| player as Arc<dyn EntityBase>))
            .inspect(|actor| entity_islands::check_reached(actor.get_entity().entity_id))
    }

    /// Keep the roster typed so a player-only push can skip the list of
    /// filtered trait objects. Pushes use the body of a multi-part actor.
    pub(crate) fn push_candidates_at_box(
        &self,
        aabb: &BoundingBox,
    ) -> (
        impl Iterator<Item = Arc<dyn EntityBase>> + use<>,
        impl Iterator<Item = Arc<Player>> + use<>,
    ) {
        let entities = self
            .entity_index
            .query_projectile_targets(self.entities.load_full(), *aabb)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id));
        let players = self
            .entity_index
            .query_players(self.players.load_full(), *aabb)
            .inspect(|player| entity_islands::check_reached(player.entity_id()));
        (entities, players)
    }

    /// The concrete arrow and trident implementations are never pushable.
    #[cfg(test)]
    pub(crate) fn push_targets_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        let (entities, players) = self.push_candidates_at_box(aabb);
        entities
            .chain(players.map(|player| player as Arc<dyn EntityBase>))
            .collect()
    }

    /// Non-player entities at a box whose type passes `matches`, in list order.
    pub fn get_entities_of_type_at_box(
        &self,
        aabb: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        self.entity_index
            .query_types(self.entities.load_full(), *aabb, matches)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .collect()
    }

    // Gets all Player entities at a Box
    pub fn get_players_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<Player>> {
        self.entity_index
            .query_players(self.players.load_full(), *aabb)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
            .collect()
    }

    /// Retrieves a player by their unique UUID.
    ///
    /// This function searches the world's active player list for a player with the specified UUID.
    /// If found, it returns an `Arc<Player>` reference to the player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the player to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not.
    pub fn get_player_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_uuid(&self.players.load_full(), id)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
    }

    /// Retrieves an entity by their unique UUID.
    ///
    /// This function searches the world's entities for one with the specified UUID.
    /// If found, it returns an `Arc<dyn EntityBase>` reference to that entity. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the entity to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<dyn EntityBase>>` containing the player if found, or `None` if not.
    pub fn get_entity_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<dyn EntityBase>> {
        self.entity_index
            .by_uuid(&self.entities.load_full(), id)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
    }

    /// Gets a list of players whose location equals the given position in the world.
    ///
    /// It iterates through the players in the world and checks their location. If the player's location matches the
    /// given position, it will add this to a `Vec` which it later returns. If no
    /// player was found in that position, it will just return an empty `Vec`.
    ///
    /// # Arguments
    ///
    /// * `position`: The position the function will check.
    pub fn get_players_by_pos(&self, position: BlockPos) -> Vec<Arc<Player>> {
        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_block_pos = player.get_entity().block_pos.load().0;
                (position.0.x == player_block_pos.x
                    && position.0.y == player_block_pos.y
                    && position.0.z == player_block_pos.z)
                    .then(|| Arc::clone(player))
            })
            .collect::<_>()
    }

    /// Gets the nearby players around a given world position.
    /// It "creates" a sphere and checks if whether players are inside
    /// and returns a `HashMap` where the UUID is the key and the `Player`
    /// object is the value.
    ///
    /// # Arguments
    /// * `pos`: The center of the sphere.
    /// * `radius`: The radius of the sphere. The higher the radius, the more area will be checked (in every direction).
    pub fn get_nearby_players(&self, pos: Vector3<f64>, radius: f64) -> Vec<Arc<Player>> {
        let radius_squared = radius.powi(2);

        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_pos = player.get_entity().pos.load();
                (player_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(player.entity_id());
                    player.clone()
                })
            })
            .collect()
    }

    pub fn get_nearby_entities(
        &self,
        pos: Vector3<f64>,
        radius: f64,
    ) -> HashMap<uuid::Uuid, Arc<dyn EntityBase>> {
        let radius_squared = radius.powi(2);

        self.entities
            .load()
            .iter()
            .filter_map(|entity| {
                let entity_pos = entity.get_entity().pos.load();
                (entity_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(entity.get_entity().entity_id);
                    (entity.get_entity().entity_uuid, entity.clone())
                })
            })
            .collect()
    }

    /// Closest player that satisfies `predicate`. Unlike [`Self::get_closest_player`], a nearer
    /// player failing the predicate does not hide a farther one that passes it.
    pub fn get_nearest_player(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        predicate: impl Fn(&Arc<Player>) -> bool,
    ) -> Option<Arc<Player>> {
        self.get_nearby_players(pos, radius)
            .into_iter()
            .filter(|player| predicate(player))
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    /// Closest entity that satisfies `predicate`. See [`Self::get_nearest_player`] for why this is
    /// not [`Self::get_closest_entity`] followed by a check.
    pub fn get_nearest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
        predicate: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearby_entities(pos, radius)
            .into_values()
            .filter(|entity| {
                entity_types.is_none_or(|types| types.contains(&entity.get_entity().entity_type))
                    && predicate(entity)
            })
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    pub fn get_closest_player(&self, pos: Vector3<f64>, radius: f64) -> Option<Arc<Player>> {
        self.get_nearest_player(pos, radius, |_| true)
    }

    /// Gets the closest entity to a position, with optional filtering by entity type.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `entity_types` - Optional array of entity types to filter by. If None, all entity types are included.
    ///
    /// # Returns
    ///
    /// The closest entity that matches the filter criteria, or None if no entities are found.
    pub fn get_closest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearest_entity(pos, radius, entity_types, |_| true)
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition and are
    /// present in the provided [`BoundingBox`].
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `bounding_box`: The bounding box to filter any added entities.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_in_box_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        bounding_box: BoundingBox,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        for player in self
            .entity_index
            .query_players(self.players.load_full(), bounding_box)
        {
            if predicate(player.as_ref()) {
                entity_islands::check_reached(player.entity_id());
                list.push(player);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
        for entity in self
            .entity_index
            .query(self.entities.load_full(), bounding_box)
        {
            if predicate(entity.as_ref()) {
                entity_islands::check_reached(entity.get_entity().entity_id);
                list.push(entity);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition.
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        // Loop the players.
        for player in self.players.load().iter() {
            if !predicate(player.as_ref()) {
                continue;
            }
            entity_islands::check_reached(player.entity_id());
            // We add the player to the list.
            list.push(player.clone());
            // Check if the list is too big.
            if list.len() > max_list_capacity {
                return;
            }
        }
        // Same with entities.
        for entity in self.entities.load().iter() {
            if !predicate(entity.as_ref()) {
                continue;
            }
            entity_islands::check_reached(entity.get_entity().entity_id);
            list.push(entity.clone());
            if list.len() > max_list_capacity {
                return;
            }
            // TODO: Implement ender dragon handling
        }
    }

    /// Adds a player to the world and broadcasts a join message if enabled.
    ///
    /// This function takes a player's UUID and an `Arc<Player>` reference.
    /// It inserts the player into the world's `current_players` map using the UUID as the key.
    /// Additionally, it broadcasts a join message to all connected players in the world.
    ///
    /// # Arguments
    ///
    /// * `player`: An `Arc<Player>` reference to the player object.
    pub fn add_player(&self, player: &Arc<Player>) -> Result<(), String> {
        let admission = self
            .player_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*admission {
            return Err("World is unloading".to_string());
        }
        self.register_player(player);
        Ok(())
    }

    pub(crate) fn register_player(&self, player: &Arc<Player>) {
        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        // Tracking starts after the spawn or arrival has queued its roster entries.
    }

    pub(crate) fn commit_initial_player(&self, player: &Arc<Player>) -> bool {
        let players = self.players.load();
        if !player.can_tick_in(self)
            || !self.is_open()
            || player.initial_spawn_complete.load(Ordering::Acquire)
            || !players
                .iter()
                .any(|registered| Arc::ptr_eq(registered, player))
        {
            return false;
        }

        // Include players who finished joining during this connection's wire setup.
        let peers = || players.iter().filter(|other| other.can_simulate_in(self));
        Self::with_java_player_list_entry(player, |entry| {
            Self::broadcast_java_players(entry, peers());
        });
        for peer in peers() {
            if let Some(bedrock) = peer.client.bedrock() {
                bedrock.ensure_listed(player);
            }
            match player.client.as_ref() {
                ClientPlatform::Bedrock(bedrock) => {
                    bedrock.ensure_listed(peer);
                }
                ClientPlatform::Java(_) => Self::with_java_player_list_entry(peer, |entry| {
                    player.try_send_client_packet(entry);
                }),
            }
        }

        // The roster is world-wide. Pairing supplies skin layers to Java
        // and AddPlayer metadata to Bedrock only after the actor is visible.
        player.has_played_before.store(true, Ordering::Relaxed);
        player.initial_spawn_complete.store(true, Ordering::Release);
        player.get_entity().attach_scoreboard_tags();
        self.pair_new_player_with_tracked_entities(player);
        bedrock_hud::refresh_world_player(self, player, true);
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
        self.send_bedrock_player_equipment(player);
        player
            .living_entity
            .send_current_equipment_attribute_modifiers();
        true
    }

    pub(crate) fn check_player_admission_for_unload(&self, name: &str) -> Result<(), String> {
        let admission = self
            .player_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_unload_admission(*admission, name)
    }

    pub(crate) async fn close_for_unload(&self, name: &str) -> Result<(), String> {
        struct AdmissionRollback<'a> {
            admission: &'a std::sync::Mutex<bool>,
            committed: bool,
        }

        impl Drop for AdmissionRollback<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    *self
                        .admission
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                }
            }
        }

        let writer = self.custom_data_file.lock_files().await;
        self.close_player_admission(name)?;
        // Commands routed from other worlds can edit ticking areas without this world's simulation owner.
        let mut rollback = AdmissionRollback {
            admission: &self.player_admission,
            committed: false,
        };
        self.save_final_dimension_state(writer).await?;
        rollback.committed = true;
        Ok(())
    }

    pub(crate) fn close_player_admission(&self, name: &str) -> Result<(), String> {
        let mut admission = self
            .player_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.check_unload_admission(*admission, name)?;
        *admission = false;
        Ok(())
    }

    fn check_unload_admission(&self, admission: bool, name: &str) -> Result<(), String> {
        if !admission {
            return Err(format!("World '{name}' is already unloading"));
        }
        let player_count = self.players.load().len();
        if player_count > 0 {
            return Err(format!(
                "Cannot unload world '{name}': {player_count} players are still in this world"
            ));
        }
        if self.pending_operations.load(Ordering::Acquire) != 0 {
            return Err(format!("World '{name}' still has pending simulation work"));
        }
        Ok(())
    }

    /// Tab-list add entry for `player` from its stored state, as Java and Bedrock packets.
    fn with_player_list_entry<R>(
        player: &Player,
        f: impl FnOnce(&CPlayerInfoUpdate<'_>, &CPlayerList) -> R,
    ) -> R {
        Self::with_java_player_list_entry(player, |java| f(java, &player.bedrock_player_list()))
    }

    fn with_java_player_list_entry<R>(
        player: &Player,
        f: impl FnOnce(&CPlayerInfoUpdate<'_>) -> R,
    ) -> R {
        let profile = &player.gameprofile;
        let properties = profile.properties.load();
        let tab_name = player.get_tab_list_name();
        let actions = [
            PlayerAction::AddPlayer {
                name: &profile.name,
                properties: &properties,
            },
            PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
            PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
            PlayerAction::UpdateLatency(VarInt(player.tab_list_latency.load(Ordering::Relaxed))),
            PlayerAction::UpdateDisplayName(tab_name.as_ref()),
            PlayerAction::UpdateListOrder(VarInt(player.tab_list_order.load(Ordering::Relaxed))),
            PlayerAction::UpdateHat(true),
        ];
        let entry = [sculith_protocol::java::client::play::Player {
            uuid: profile.id,
            actions: &actions,
        }];
        let flags = Self::TAB_LIST_ADD_FLAGS | PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits();
        f(&CPlayerInfoUpdate::new(flags, &entry))
    }

    /// Publishes a player from another world -> tab list first, Java drops spawns without it.
    pub fn add_arriving_player(&self, player: &Arc<Player>) {
        let id = player.gameprofile.id;
        Self::with_player_list_entry(player, |java, bedrock| {
            self.broadcast_packet_except_editioned(&[id], java, bedrock);
        });
        for existing in self
            .players
            .load()
            .iter()
            .filter(|p| p.gameprofile.id != id)
        {
            Self::with_player_list_entry(existing, |java, bedrock| {
                player.client.try_enqueue_packet_editioned(java, bedrock);
            });
        }

        bedrock_hud::refresh_world_player(self, player, true);
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
    }

    /// Sends the centre chunk ahead of the teleport and records it as held.
    pub async fn send_center_chunk(&self, player: &Player) {
        let ClientPlatform::Java(java_client) = player.client.as_ref() else {
            return;
        };
        if player.chunk_view_publication.load() != chunker::ViewPublication::Ready {
            return;
        }
        let center_chunk = player.get_entity().chunk_pos.load();
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        let chunk = match self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await
        {
            Ok(chunk) => chunk,
            Err(error) => {
                // Leave the request pending for a normal view retry after repair.
                error!(?center_chunk, %error, "Cannot load initial terrain");
                return;
            }
        };
        // A cancelled `ChunkSend` keeps the chunk pending -> the batch path fires it again,
        // and parks it for a later retry if cancelled there too.
        if java_client
            .send_chunks_for_view(&[chunk], Some((self, epoch)))
            .await
            .sent
            .contains(&center_chunk)
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A world change resets the sender under this lock, after bumping the epoch,
            // so the chunk of the old world is not recorded in the new world's sender
            if player.chunk_send_epoch.load(Ordering::Relaxed) == epoch {
                sender.mark_sent_out_of_band(center_chunk);
            }
        }
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player: &Arc<Player>) {
        self.entity_tracker
            .pair_new_player_with_tracked_entities(player, self);
    }

    /// Removes a player from the world and broadcasts a disconnect message if enabled.
    ///
    /// This function removes a player from the world based on their `Player` reference.
    /// It performs the following actions:
    ///
    /// 1. Removes the player from the `current_players` map using their UUID.
    /// 2. Broadcasts a `CRemovePlayerInfo` packet to all connected players to inform them about the player leaving.
    /// 3. Removes the player's entity from the world using its entity ID.
    /// 4. Optionally sends a disconnect message to all other players notifying them about the player leaving.
    ///
    /// # Arguments
    ///
    /// * `player`: A reference to the `Player` object to be removed.
    /// * `fire_event`: A boolean flag indicating whether to fire a `PlayerLeaveEvent` event.
    ///
    /// # Notes
    ///
    /// - This function assumes `broadcast_packet_expect` and `remove_entity` are defined elsewhere.
    /// - The disconnect message sending is currently optional. Consider making it a configurable option.
    pub async fn remove_player(
        &self,
        player: &Arc<Player>,
        fire_event: bool,
    ) -> Option<Arc<Player>> {
        if !self.detach_player(player) {
            return None;
        }
        self.notify_player_departure(player);
        if fire_event {
            self.send_player_leave(player).await;
        }
        player.get_entity().park_scoreboard_tags();
        Some(player.clone())
    }

    pub(crate) async fn send_player_leave(&self, player: &Arc<Player>) {
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_LEFT,
            translation::bedrock::MULTIPLAYER_PLAYER_LEFT,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);
        let mut event = PlayerLeaveEvent::new(player.clone(), msg_comp);

        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;

            if !event.cancelled {
                for player in self.players.load().iter() {
                    player.send_system_message(&event.leave_message);
                }
                info!("{}", event.leave_message.to_pretty_console());
            }
        }
    }

    /// Removes the exact session from the world before its departure is sent to viewers.
    pub(crate) fn detach_player(&self, player: &Arc<Player>) -> bool {
        let mut removed = false;
        self.players.rcu(|current| {
            let position = current.iter().position(|p| Arc::ptr_eq(p, player));
            removed = position.is_some();
            let Some(position) = position else {
                return current.clone();
            };
            let mut players = (**current).clone();
            players.remove(position);
            Arc::new(players)
        });
        removed
    }

    pub(crate) fn notify_player_departure(&self, player: &Player) {
        self.entity_tracker.remove_entity(player, self);
        let uuid = player.gameprofile.id;
        let entity_id = player.entity_id();

        let bedrock_remove_player = CPlayerList {
            action: CPlayerList::ACTION_REMOVE,
            entries: vec![PlayerListEntry {
                uuid,
                entity_unique_id: VarLong(entity_id as i64),
                username: player.gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: Skin::steve(),
                is_teacher: false,
                is_host: false,
                is_sub_client: false,
                player_color: [0, 0, 0, 0],
            }],
        };

        for viewer in self
            .players
            .load()
            .iter()
            .filter(|p| p.gameprofile.id != uuid)
        {
            if let ClientPlatform::Bedrock(client) = viewer.client.as_ref() {
                client.forget_listed(uuid);
            }
        }
        self.broadcast_packet_except_editioned(
            &[uuid],
            &CRemovePlayerInfo::new(&[uuid]),
            &bedrock_remove_player,
        );

        self.broadcast_packet_except_editioned(
            &[uuid],
            &CRemoveEntities::new(&[entity_id.into()]),
            &CRemoveActor::new(VarLong(entity_id as i64)),
        );
        bedrock_hud::refresh_world_player(self, player, false);
    }

    pub(crate) fn allows_entity(&self, kind: &EntityType) -> bool {
        self.server
            .upgrade()
            .is_none_or(|server| server.content.entity(kind))
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn spawn_entity_non_save(&self, entity: Arc<dyn EntityBase>) {
        if !self.allows_entity(entity.get_entity().entity_type) {
            return;
        }
        let Some(_registration) = self.reserve_entity_registration(entity.get_entity().entity_uuid)
        else {
            return;
        };
        self.entity_tracker.add_entity(&entity, self);
        self.spawn_state.load().add_entity(self, entity.as_ref());

        self.append_live_entity(&entity);
        let base = entity.get_entity();
        base.attach_scoreboard_tags();
        self.record_tick_spawn(base.entity_id);
        self.add_pending_riders(&entity);
    }

    /// Records the sequential order of an entity spawned while an entity ticks.
    fn record_tick_spawn(&self, entity_id: i32) {
        if let Some(order) = order::next_entity_order() {
            self.tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((order, entity_id));
        }
    }

    /// Moves entities spawned by islands into sequential order, which is their next tick order.
    fn order_tick_spawns(&self) {
        let mut spawns = std::mem::take(
            &mut *self
                .tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if spawns.len() < 2 {
            return;
        }
        spawns.sort_unstable();
        let rank: FxHashMap<i32, usize> = spawns
            .iter()
            .enumerate()
            .map(|(rank, (_, entity_id))| (*entity_id, rank))
            .collect();
        self.entities.rcu(|current_entities| {
            let (mut spawned, mut kept): (Vec<_>, Vec<_>) = current_entities
                .iter()
                .cloned()
                .partition(|entity| rank.contains_key(&entity.get_entity().entity_id));
            spawned.sort_by_key(|entity| rank[&entity.get_entity().entity_id]);
            kept.append(&mut spawned);
            kept
        });
    }

    /// Adds the riders a mob queued while being finalized (vanilla `addFreshEntityWithPassengers`).
    fn add_pending_riders(&self, vehicle: &Arc<dyn EntityBase>) {
        let Some(mob) = vehicle.get_mob() else {
            return;
        };
        if let Some(own_vehicle) = mob.get_mob_entity().take_pending_vehicle()
            && self.allows_entity(own_vehicle.get_entity().entity_type)
        {
            // Taken first so this mob mounts before the vehicle's other riders.
            let riders = own_vehicle
                .get_mob()
                .map(|vehicle| vehicle.get_mob_entity().take_pending_riders())
                .unwrap_or_default();
            // A jockey can mount a mob that is already in the world.
            if self
                .get_entity_by_id(own_vehicle.get_entity().entity_id)
                .is_none()
            {
                own_vehicle.init_data_tracker();
                self.add_entity_silent(own_vehicle.clone());
            }
            own_vehicle
                .get_entity()
                .add_passenger(own_vehicle.clone(), vehicle.clone());
            for rider in riders {
                if !self.allows_entity(rider.get_entity().entity_type) {
                    continue;
                }
                rider.init_data_tracker();
                self.add_entity_silent(rider.clone());
                own_vehicle
                    .get_entity()
                    .add_passenger(own_vehicle.clone(), rider);
            }
        }
        for rider in mob.get_mob_entity().take_pending_riders() {
            if !self.allows_entity(rider.get_entity().entity_type) {
                continue;
            }
            rider.init_data_tracker();
            self.add_entity_silent(rider.clone());
            vehicle.get_entity().add_passenger(vehicle.clone(), rider);
        }
    }

    /// Returns `false` for inactive content or if a plugin cancels [`EntitySpawnEvent`].
    ///
    /// [`EntitySpawnEvent`]: crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent
    pub fn spawn_entity(self: &Arc<Self>, entity: Arc<dyn EntityBase>) -> bool {
        self.spawn_entity_with_init(entity, || true, EntityBase::init_data_tracker)
    }

    pub(crate) fn spawn_entity_with_init(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        commit: impl FnOnce() -> bool,
        init: impl FnOnce(&dyn EntityBase),
    ) -> bool {
        if !self.approve_spawn(entity.as_ref()) || !commit() {
            return false;
        }
        init(entity.as_ref());
        self.add_entity_silent(entity);
        true
    }

    /// A crafter or trial chamber may eject several items together. A veto
    /// on any one must precede all inventory and reward state changes.
    pub(crate) fn spawn_item_batch(
        self: &Arc<Self>,
        drops: Vec<Arc<ItemEntity>>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        if !drops.iter().all(|item| self.approve_spawn(item.as_ref())) || !commit() {
            return false;
        }
        for item in drops {
            item.init_data_tracker();
            self.add_entity_silent(item);
        }
        true
    }

    fn approve_spawn(self: &Arc<Self>, entity: &dyn EntityBase) -> bool {
        if let Some(server) = self.server.upgrade()
            && (!server.content.entity(entity.get_entity().entity_type)
                || server
                    .plugin_manager
                    .fire_blocking_lazy(&server, || {
                        let base = entity.get_entity();
                        crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent::new(
                            base.entity_id,
                            base.entity_type.id.to_string(),
                            base.pos.load(),
                            self.clone(),
                        )
                    })
                    .is_some_and(|event| event.cancelled))
        {
            return false;
        }

        true
    }

    /// Fires [`CreatureSpawnEvent`], then spawns the entity; `false` if either event is cancelled.
    ///
    /// [`CreatureSpawnEvent`]: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent
    pub fn spawn_creature(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        reason: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason,
        player: Option<Arc<Player>>,
    ) -> bool {
        self.spawn_creature_if(entity, reason, player, || true)
    }

    /// Both spawn hooks must approve a release before the source is consumed.
    pub(crate) fn spawn_creature_if(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        reason: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason,
        player: Option<Arc<Player>>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent;

        let base = entity.get_entity();
        if let Some(server) = self.server.upgrade()
            && (!server.content.entity(base.entity_type)
                || server
                    .plugin_manager
                    .fire_blocking_lazy(&server, || {
                        CreatureSpawnEvent::new(
                            base.entity_id,
                            base.entity_type.resource_name.to_string(),
                            base.pos.load(),
                            self.clone(),
                            reason,
                            player,
                        )
                    })
                    .is_some_and(|event| event.cancelled))
        {
            return false;
        }

        self.spawn_entity_with_init(entity, commit, |entity| {
            use crate::entity::mob::spawn::EntitySpawnReason;
            use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;
            let origin = match reason {
                CreatureSpawnReason::Natural => EntitySpawnReason::Natural,
                CreatureSpawnReason::SpawnerEgg => EntitySpawnReason::SpawnItemUse,
                CreatureSpawnReason::DispenseEgg => EntitySpawnReason::Dispenser,
                CreatureSpawnReason::Bucket => EntitySpawnReason::Bucket,
            };
            origin.record_origin(entity);
            entity.init_data_tracker();
        })
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn add_entity_silent(&self, entity: Arc<dyn EntityBase>) {
        let Some(_registration) = self.reserve_entity_registration(entity.get_entity().entity_uuid)
        else {
            return;
        };

        // The entity stays live-only: it is written to its chunk's saved data on
        // unload (see `save_entity_snapshot`), never at spawn, so it can't be both live and
        // serialized at once (which would double it on the next reload).
        self.track_new_entity(&entity, true);
        self.append_live_entity(&entity);
        self.finish_entity_registration(&entity);
    }

    fn append_live_entity(&self, entity: &Arc<dyn EntityBase>) {
        self.append_live_entities(std::slice::from_ref(entity));
    }

    fn append_live_entities(&self, entities: &[Arc<dyn EntityBase>]) {
        if entities.is_empty() {
            return;
        }
        let mut published = Weak::new();
        let previous = self.entities.rcu(|current_entities| {
            let mut new_entities =
                entity_index::append_registry_buffer(current_entities, entities.len());
            new_entities.extend_from_slice(entities);
            let new_entities = Arc::new(new_entities);
            published = Arc::downgrade(&new_entities);
            new_entities
        });
        entity_index::finish_registry_append(self, previous, published, entities);
    }

    fn track_new_entity(&self, entity: &Arc<dyn EntityBase>, unpublished: bool) {
        self.spawn_state.load().add_entity(self, entity.as_ref());
        self.entity_tracker.track_entity(entity, self, unpublished);
    }

    fn finish_entity_registration(&self, entity: &Arc<dyn EntityBase>) {
        let base = entity.get_entity();
        base.attach_scoreboard_tags();
        if regional_actors::has_mob_work(base) {
            self.offer_mob_regional_work(base);
        }
        self.record_tick_spawn(base.entity_id);
        self.add_pending_riders(entity);
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase) {
        self.remove_entity_into(entity, |claim| {
            claim();
        });
    }

    /// Transfer a live actor into storage only if this removal wins the discard CAS.
    /// The transfer must not wait or call plugins. Tracking callbacks run after it returns.
    pub(crate) fn remove_entity_into(
        &self,
        entity: &dyn EntityBase,
        transfer: impl FnOnce(&mut dyn FnMut() -> bool),
    ) -> bool {
        self.remove_with_notification(entity, transfer, |tracked| tracked.broadcast_removed(self))
    }

    fn remove_with_notification(
        &self,
        entity: &dyn EntityBase,
        transfer: impl FnOnce(&mut dyn FnMut() -> bool),
        notify: impl FnOnce(&entity_tracker::TrackedEntity),
    ) -> bool {
        let mut start = tick_phases::RemovalPhases::start();
        // Entity::remove passes its base projection; retain the registered living owner.
        let id = entity.get_entity().entity_id;
        let registered = self
            .entity_index
            .by_id_for_removal(&self.entities.load_full(), id)
            .inspect(|_| entity_islands::check_reached(id))
            .or_else(|| {
                self.get_player_by_id(id)
                    .map(|player| player as Arc<dyn EntityBase>)
            });
        let lookup = tick_phases::RemovalPhases::lap(&mut start);
        let entity = registered.as_deref().unwrap_or(entity);
        let base_entity = entity.get_entity();
        let _motion = base_entity.hold_actor_motion();
        {
            let _placement = self
                .regional_actors
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut removed = false;
            transfer(&mut || {
                if removed || !base_entity.mark_discarded() {
                    return false;
                }
                removed = true;
                true
            });
            if !removed {
                return false;
            }
        }

        let claim = tick_phases::RemovalPhases::lap(&mut start);
        if let Some(vehicle) = base_entity.get_vehicle() {
            vehicle
                .get_entity()
                .remove_passenger_on_disconnect(base_entity.entity_id);
        }
        let passengers = base_entity
            .passengers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for passenger in passengers {
            base_entity.remove_passenger(passenger.get_entity().entity_id);
        }

        self.spawn_state.load().remove_entity(self, entity);
        let links = tick_phases::RemovalPhases::lap(&mut start);
        self.entity_tracker.remove_and_notify(entity, self, notify);
        let split = start.map(|_| std::time::Instant::now());
        entity_index::remove_from_registry(self, base_entity.entity_uuid);
        tick_phases::RemovalPhases::record(start, split, |totals, tracker, registry| {
            totals.actors += 1;
            totals.lookup += lookup;
            totals.claim += claim;
            totals.links += links;
            totals.tracker += tracker;
            totals.registry += registry;
        });
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().finish_removal(mob);
        }
        true
    }

    pub async fn remove_entities_in_chunks(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) -> io::Result<()> {
        let chunks: FxHashSet<_> = chunks.into_iter().map(|c| *c.borrow()).collect();
        if chunks.is_empty() {
            return Ok(());
        }
        let snapshot = self.entity_chunk_changes.snapshot.write().await;
        let current = self.entities.load_full();
        let mut retiring = Vec::new();
        let mut retained = Vec::new();
        let mut columns = Vec::new();
        for actor in current.iter() {
            let pos = saved_chunk_pos(actor.as_ref());
            if chunks.contains(&pos) {
                retiring.push(actor.clone());
                columns.push(pos);
            } else {
                retained.push(actor.clone());
            }
        }
        let writes =
            entity_chunks::EntityWrites::prepare(self, &retiring, chunks.iter().copied()).await?;

        // Do not detach an actor before I/O has finished. Cancellation, a read
        // error or a concurrent roster change must leave it available for retry.
        {
            let _placement = self
                .regional_actors
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retiring.iter().zip(columns).any(|(actor, pos)| {
                actor.get_entity().is_removed() || saved_chunk_pos(actor.as_ref()) != pos
            }) || retained
                .iter()
                .any(|actor| chunks.contains(&saved_chunk_pos(actor.as_ref())))
            {
                return Err(io::Error::other("Entity moved during chunk unload"));
            }
            let retained = Arc::new(retained);
            let previous = self.entities.rcu(|live| {
                if Arc::ptr_eq(live, &current) {
                    retained.clone()
                } else {
                    live.clone()
                }
            });
            if !Arc::ptr_eq(&previous, &current) {
                return Err(io::Error::other("Entity list changed during chunk unload"));
            }
            for actor in &retiring {
                actor.get_entity().mark_unloaded_to_chunk();
            }
        }
        writes.commit(self, entity_chunks::SnapshotMode::Unload);
        drop(snapshot);
        self.finish_chunk_entity_removal(retiring);
        Ok(())
    }

    fn finish_chunk_entity_removal(&self, entities: Vec<Arc<dyn EntityBase>>) {
        for entity in entities {
            self.entity_tracker.remove_entity(entity.as_ref(), self);
            self.spawn_state.load().remove_entity(self, entity.as_ref());
            if let Some(mob) = entity.get_mob() {
                if let Some(raider) = mob.as_raider() {
                    self.raider_unloaded(raider);
                }
                mob.get_mob_entity().finish_removal(mob);
            }
        }
    }

    pub(crate) fn set_block_breaking(
        &self,
        from: &Entity,
        location: BlockPos,
        progress: BlockBreakingProgress,
    ) {
        let chunk_pos = location.chunk_position();
        let (je_packet, bedrock_event) = Self::block_breaking_packets(from, location, progress);

        if let Some(be_packet) = bedrock_event {
            if let Some(player) = self.get_player_by_uuid(from.entity_uuid)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(packet_data) = client.serialize_packet(&be_packet)
            {
                client.try_enqueue_packet(packet_data);
            }

            self.broadcast_to_chunk_except_editioned(
                chunk_pos,
                &[from.entity_uuid],
                &je_packet,
                &be_packet,
            );
        } else {
            self.broadcast_to_chunk_except(chunk_pos, &[from.entity_uuid], &je_packet);
        }
    }

    pub(crate) fn try_publish_regional_block_breaking(
        &self,
        from: &Player,
        location: BlockPos,
        progress: BlockBreakingProgress,
        destroyed: Option<BlockStateId>,
        commit: impl FnOnce() -> Option<()>,
    ) -> Option<()> {
        use crate::plugin::server::packet::PacketSentEvent;
        use sculith_protocol::packet::Packet;

        let server = self.server.upgrade()?;
        let players = self.players.load();
        if server.plugin_manager.has_handlers::<PacketSentEvent>()
            || !players
                .iter()
                .any(|player| std::ptr::eq(player.as_ref(), from))
        {
            return None;
        }
        let chunk = location.chunk_position();
        let (java, bedrock) = Self::block_breaking_packets(from.get_entity(), location, progress);
        let recipients: Vec<_> = players
            .iter()
            .filter(|player| {
                player.can_simulate_in(self)
                    && (bedrock.is_some()
                        || matches!(player.client.as_ref(), ClientPlatform::Java(_)))
                    && (std::ptr::eq(player.as_ref(), from)
                        || player
                            .watched_section
                            .load()
                            .is_within_distance(chunk.x, chunk.y))
            })
            .collect();
        if recipients.is_empty() {
            return commit();
        }
        if recipients
            .iter()
            .any(|player| match player.client.as_ref() {
                ClientPlatform::Java(client) => !client.version.load().uses_26_4_layout(),
                ClientPlatform::Bedrock(client) => !client.is_current_protocol(),
            })
        {
            return None;
        }
        let java = JavaClient::serialize_packet_for_version(&java, CURRENT_MC_VERSION).ok()?;
        let mut payload = Vec::new();
        if let Some(event) = &bedrock {
            event.write_packet(&mut payload).ok()?;
        }
        let mut particles = Vec::new();
        let extra_java = if let Some(state) = destroyed {
            let (event, bedrock) = Self::destroy_block_particles_packets(&location, state);
            bedrock.write_packet(&mut particles).ok()?;
            JavaClient::serialize_packet_for_version(&event, CURRENT_MC_VERSION).ok()?
        } else {
            bytes::Bytes::new()
        };
        let java_packets = [java, extra_java];
        let java_count = 1 + usize::from(destroyed.is_some());
        commit()?;
        for player in recipients {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    if client.try_enqueue_current_packet_batch(&java_packets[..java_count]) {
                        client.flush_channel();
                    }
                }
                ClientPlatform::Bedrock(client) if bedrock.is_some() => {
                    client.try_enqueue_raw_packet_direct(CLevelEvent::PACKET_ID as u16, &payload);
                    if destroyed.is_some() {
                        client.try_enqueue_raw_packet_direct(
                            CLevelEvent::PACKET_ID as u16,
                            &particles,
                        );
                    }
                }
                ClientPlatform::Bedrock(_) => {}
            }
        }
        Some(())
    }

    fn block_breaking_packets(
        from: &Entity,
        location: BlockPos,
        progress: BlockBreakingProgress,
    ) -> (CSetBlockDestroyStage, Option<CLevelEvent>) {
        let (stage, bedrock_event) = match progress {
            BlockBreakingProgress::Start { stage, speed } => (
                stage,
                Some((
                    LevelEvent::BlockStartBreak,
                    bedrock_block_breaking_rate(speed),
                )),
            ),
            BlockBreakingProgress::Update { stage, speed } => (
                stage,
                speed.map(|speed| {
                    (
                        LevelEvent::BlockUpdateBreak,
                        bedrock_block_breaking_rate(speed),
                    )
                }),
            ),
            BlockBreakingProgress::Stop => (-1, Some((LevelEvent::BlockStopBreak, 0))),
        };
        (
            CSetBlockDestroyStage::new(from.entity_id.into(), location, stage as i8),
            bedrock_event.map(|(event_id, data)| CLevelEvent {
                event_id: VarInt(event_id as i32),
                position: Vector3::new(
                    location.0.x as f32,
                    location.0.y as f32,
                    location.0.z as f32,
                ),
                data: VarInt(data),
            }),
        )
    }

    fn destroy_block_particles_packets(
        position: &BlockPos,
        state: BlockStateId,
    ) -> (CWorldEvent, CLevelEvent) {
        (
            CWorldEvent::new(
                WorldEvent::ParticlesDestroyBlock as i32,
                *position,
                state.as_u16().into(),
                false,
            ),
            CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(state) as i32),
            },
        )
    }

    pub fn set_block_state(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        self.set_block_state_with_lighting(position, block_state_id, flags, None)
    }

    fn set_block_state_with_lighting(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        lights: Option<&mut Vec<BlockPos>>,
    ) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }
        let replaced_block_state_id = self
            .write_block_state_if(position, block_state_id, |_, _| true)
            .unwrap_or(Block::AIR.default_state.id);
        self.finish_block_change(
            position,
            replaced_block_state_id,
            block_state_id,
            flags,
            lights,
        )
    }

    /// `set_block_state`, but only when `condition` accepts the current state. The check and
    /// the write are atomic, so a block another task placed in between is never overwritten.
    /// Returns the replaced state, or `None` when nothing was written.
    pub fn set_block_state_if(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        condition: impl Fn(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_block_with_access_if(
            position,
            block_state_id,
            flags,
            BuildAccess::Unrestricted,
            condition,
        )
    }

    pub(crate) fn set_block_with_access_if(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        access: BuildAccess,
        condition: impl Fn(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }
        let replaced_block_state_id =
            self.write_block_with_access_if(position, block_state_id, access, |_, state| {
                condition(state)
            })?;
        Some(self.on_block_state_set(position, replaced_block_state_id, block_state_id, flags))
    }

    /// Writes the state into the loaded chunk
    pub(crate) fn write_block_state_if(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
        condition: impl FnOnce(&SyncChunk, BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.write_block_with_access_if(
            position,
            block_state_id,
            BuildAccess::Unrestricted,
            condition,
        )
    }

    fn write_block_with_access_if(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
        access: BuildAccess,
        condition: impl FnOnce(&SyncChunk, BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let replaced_block_state_id = chunk.set_block_with_access_if(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                    block_state_id,
                    access,
                    |state| condition(chunk, state),
                )?;
                // Mark chunk dirty if it isn't already
                if replaced_block_state_id != block_state_id && !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
                Some(replaced_block_state_id)
            })
            .flatten()
    }

    /// Everything `set_block_state` does after the chunk write: callbacks, neighbour updates,
    /// client sync, POI and lighting.
    fn update_poi(
        &self,
        position: &BlockPos,
        old_state_id: BlockStateId,
        new_state_id: BlockStateId,
    ) {
        let old = PoiType::from_state_id(old_state_id.as_u16());
        let new = PoiType::from_state_id(new_state_id.as_u16());
        if old == new {
            return;
        }
        let mut poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if old.is_some() {
            poi.remove(position);
        }
        if let Some(poi_type) = new {
            poi.add_poi(*position, poi_type);
        }
    }

    pub(crate) fn on_block_state_set(
        self: &Arc<Self>,
        position: &BlockPos,
        replaced_block_state_id: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        self.finish_block_change(
            position,
            replaced_block_state_id,
            block_state_id,
            flags,
            None,
        )
    }

    fn finish_block_change(
        self: &Arc<Self>,
        position: &BlockPos,
        replaced_block_state_id: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        lights: Option<&mut Vec<BlockPos>>,
    ) -> BlockStateId {
        if !flags.contains(BlockFlags::FORCE_STATE) && replaced_block_state_id == block_state_id {
            return block_state_id;
        }

        let old_block = Block::from_state_id(replaced_block_state_id);
        let new_block = Block::from_state_id(block_state_id);
        let is_new_block = old_block != new_block;
        let block_moved = flags.contains(BlockFlags::MOVED);

        if is_new_block
            // Beds carry Bedrock dye actors outside the Java type table.
            && (crate::block::blocks::bed::is_bed(old_block)
                || (old_block.default_state.block_entity_type != u16::MAX
                    && old_block.default_state.block_entity_type != new_block.default_state.block_entity_type))
            && let Some(entity) = self.get_block_entity(position)
        {
            if !flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK) {
                entity.on_block_replaced_with_state(self, position, replaced_block_state_id);
            }
            self.remove_block_entity(position);
        }

        if is_new_block && (flags.contains(BlockFlags::NOTIFY_NEIGHBORS) || block_moved) {
            self.block_registry.on_state_replaced(
                self,
                old_block,
                position,
                replaced_block_state_id,
                block_moved,
                flags,
            );
        }

        if !flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK) && is_new_block {
            self.on_block_placed(
                position,
                new_block,
                block_state_id,
                replaced_block_state_id,
                block_moved,
            );
        } else if flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK)
            && is_new_block
            && new_block.default_state.block_entity_type != u16::MAX
            && self.get_block_entity(position).is_none()
            && let Some(entity) =
                crate::block::entities::create_block_entity_for_state(block_state_id, *position)
        {
            self.add_block_entity(entity);
        }

        // Level.java setBlock
        if self.get_block_state_id(position) == block_state_id {
            if flags.contains(BlockFlags::NOTIFY_LISTENERS) {
                self.send_block_updated(position, replaced_block_state_id, block_state_id);
            }

            if flags.contains(BlockFlags::NOTIFY_NEIGHBORS) {
                self.update_neighbors_at(position, old_block, None);
                if block_state_id.has_analog_output_signal() {
                    self.update_neighbour_for_output_signal(position, new_block);
                }
            }

            if !flags.intersects(BlockFlags::MOVED | BlockFlags::UPDATE_KNOWN_SHAPE) {
                let mut neighbour_update_flags = flags;
                neighbour_update_flags.remove(BlockFlags::NOTIFY_NEIGHBORS);
                neighbour_update_flags.remove(BlockFlags::SKIP_DROPS);
                self.block_registry.prepare(
                    self,
                    position,
                    old_block,
                    replaced_block_state_id,
                    neighbour_update_flags,
                );
                self.block_registry
                    .update_neighbors(self, position, neighbour_update_flags);
                self.block_registry.prepare(
                    self,
                    position,
                    new_block,
                    block_state_id,
                    neighbour_update_flags,
                );
            }

            self.update_poi(position, replaced_block_state_id, block_state_id);
        }

        let old_state = replaced_block_state_id.to_state();
        let new_state = block_state_id.to_state();
        if sculith_world::lighting::LightEngine::has_different_light_properties(
            old_state, new_state,
        ) {
            if let Some(lights) = lights {
                lights.push(*position);
            } else {
                self.level
                    .light_engine
                    .update_lighting_at(&self.level, *position);
            }
        }

        replaced_block_state_id
    }

    /// Runs the placed callbacks for a block and its fluid, like vanilla `BlockState.onPlace`.
    pub(crate) fn on_block_placed(
        self: &Arc<Self>,
        position: &BlockPos,
        new_block: &Block,
        block_state_id: BlockStateId,
        replaced_block_state_id: BlockStateId,
        moved: bool,
    ) {
        self.block_registry.on_placed(
            self,
            new_block,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
        let new_fluid = self.get_fluid(position);
        self.block_registry.on_placed_fluid(
            self,
            new_fluid,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
    }

    pub fn break_block(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        self.break_block_if_current(position, cause, flags, None)
    }

    pub(crate) fn commit_player_block_pair(
        self: &Arc<Self>,
        player: &Player,
        mut changes: [BlockChange; 2],
        flags: [BlockFlags; 2],
    ) -> bool {
        if !Arc::ptr_eq(self, &player.world()) {
            return false;
        }
        // A plugin callback can change a marker or revoke a bypass. Recheck
        // both cells before the level verifies the states under the chunk locks.
        for change in &mut changes {
            let Some(access) = self.item_build_access(player, change.position) else {
                return false;
            };
            change.access = access;
        }
        self.commit_block_pair(changes, flags)
    }

    /// Validate both expected states and build access under the chunk locks.
    /// Player edits go through `commit_player_block_pair` to refresh permissions.
    pub(crate) fn commit_block_pair(
        self: &Arc<Self>,
        changes: [BlockChange; 2],
        flags: [BlockFlags; 2],
    ) -> bool {
        if !self.level.try_change_block_pair(changes) {
            return false;
        }
        for (change, flags) in changes.into_iter().zip(flags) {
            self.on_block_state_set(&change.position, change.expected, change.replacement, flags);
        }
        true
    }

    fn prepare_block_break(
        &self,
        position: BlockPos,
        cause: Option<&Arc<Player>>,
        mut flags: BlockFlags,
        state: BlockStateId,
    ) -> Option<(BlockFlags, Option<BreakPartner>, bool)> {
        let mut partner = None;
        if let Some(player) = cause {
            // An unloaded half cannot be validated. A loaded orphan can be
            // removed without modifying an unrelated neighbor.
            if let Some(other) = crate::block::blocks::bed::companion(position, state) {
                let other_state = self.get_block_state_id_if_loaded(&other)?;
                if crate::block::blocks::bed::matched_halves(state, other_state) {
                    partner = Some(BreakPartner::Bed(BlockChange {
                        position: other,
                        expected: other_state,
                        replacement: BlockStateId::AIR,
                        access: self.item_build_access(player, other)?,
                    }));
                }
            } else if let Some(other) = vertical::companion(position, state) {
                let other_state = self.get_block_state_id_if_loaded(&other)?;
                if state.to_block_id() == other_state.to_block_id()
                    && vertical::companion(other, other_state) == Some(position)
                {
                    partner = Some(BreakPartner::Vertical(BlockChange {
                        position: other,
                        expected: other_state,
                        replacement: Self::replacement_after_break(other_state),
                        access: self.item_build_access(player, other)?,
                    }));
                }
            } else if let Some(link) =
                crate::block::blocks::chests::ChestLink::for_half(position, state)
            {
                let expected = self.get_block_state_id_if_loaded(&link.position)?;
                if let Some(replacement) = link.split(expected) {
                    partner = Some(BreakPartner::Chest(BlockChange {
                        position: link.position,
                        expected,
                        replacement,
                        access: self.item_build_access(player, link.position)?,
                    }));
                }
            }
        }

        if flags.contains(BlockFlags::SKIP_DROPS)
            && cause.is_some_and(|p| p.gamemode.load() == sculith_util::GameMode::Creative)
            && self
                .get_block_entity(&position)
                .is_some_and(|entity| entity.drops_for_creative_player())
        {
            flags.remove(BlockFlags::SKIP_DROPS);
        }

        let Some(server) = self.server.upgrade() else {
            return Some((flags, partner, false));
        };
        let mut ran_hooks = false;
        // A veto on either half prevents the whole break. A second callback
        // cannot re-enable a drop suppressed by the first.
        let removed = partner.and_then(BreakPartner::removed);
        for (target, before) in
            std::iter::once((position, state)).chain(removed.map(|p| (p.position, p.expected)))
        {
            let Some(event) = server.plugin_manager.fire_blocking_lazy(&server, || {
                BlockBreakEvent::new(
                    cause.cloned(),
                    before.to_block(),
                    target,
                    0,
                    !flags.contains(BlockFlags::SKIP_DROPS),
                )
            }) else {
                continue;
            };
            ran_hooks = true;
            if event.cancelled || self.get_block_state_id(&target) != before {
                return None;
            }
            if target == position || !event.drop {
                flags.set(BlockFlags::SKIP_DROPS, !event.drop);
            }
        }
        Some((flags, partner, ran_hooks))
    }

    fn commit_block_removal(
        self: &Arc<Self>,
        clicked: BlockChange,
        partner: Option<BreakPartner>,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        let Some(partner) = partner else {
            return self.set_block_with_access_if(
                &clicked.position,
                clicked.replacement,
                flags,
                clicked.access,
                |current| current == clicked.expected && current != clicked.replacement,
            );
        };
        let (other, other_flags) = match partner {
            BreakPartner::Bed(other) | BreakPartner::Vertical(other) => (other, flags),
            BreakPartner::Chest(other) => (other, BlockFlags::NOTIFY_LISTENERS),
        };
        if !self.commit_player_block_pair(cause?, [clicked, other], [flags, other_flags]) {
            return None;
        }
        if let Some(removed) = partner.removed() {
            self.broadcast_destroy_block_particles(
                &removed.position,
                removed.expected,
                removed.replacement,
                cause,
            );
        }
        Some(clicked.expected)
    }

    pub(crate) fn break_block_if_current(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
        expected: Option<BlockStateId>,
    ) -> Option<BlockStateId> {
        self.break_block_guarded(position, cause, flags, expected, |_| true)
    }

    /// The guard runs just before removal. Its argument indicates whether any
    /// block-break listeners ran, including those for a removed companion.
    pub(crate) fn break_block_guarded(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
        expected: Option<BlockStateId>,
        can_commit: impl FnOnce(bool) -> bool,
    ) -> Option<BlockStateId> {
        self.break_block_as(position, cause, flags, expected, None, can_commit)
    }

    /// The shooter supplies permissions and the break event's player. Loot
    /// sees the projectile, never a tool the shooter selected after firing.
    pub(crate) fn break_block_from_projectile(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        projectile: &dyn EntityBase,
    ) -> Option<BlockStateId> {
        use crate::entity::projectile::{may_break, may_interact};

        let actor = projectile.get_entity();
        if !self.allows_entity(actor.entity_type) {
            return None;
        }
        let owner = projectile.get_projectile_owner()?;
        let id = owner.uuid();
        let shooter = owner.get_player(self);
        let allowed = || {
            if actor.is_removed() || !Arc::ptr_eq(self, &actor.world.load()) || owner.uuid() != id {
                return false;
            }
            if let Some(player) = &shooter {
                if !player.can_tick_in(self)
                    || !player.living_entity.is_alive()
                    || player.is_spectator()
                    || !self
                        .get_player_by_uuid(player.gameprofile.id)
                        .is_some_and(|live| Arc::ptr_eq(&live, player))
                {
                    return false;
                }
            } else if let Some(uuid) = id
                && !self
                    .get_entity_by_uuid(uuid)
                    .is_some_and(|mob| mob.get_player().is_none() && !mob.get_entity().is_removed())
            {
                // An unresolved owner is not an ownerless dispenser shot.
                return false;
            }
            may_interact(projectile, self, position) && may_break(projectile, self)
        };
        if !allowed() {
            return None;
        }
        self.break_block_as(
            position,
            shooter.as_ref(),
            BlockFlags::NOTIFY_ALL,
            Some(expected),
            Some(projectile),
            |ran_hooks| !ran_hooks || allowed(),
        )
    }

    fn block_break_access(
        &self,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        from_projectile: bool,
    ) -> Option<BuildAccess> {
        let Some(player) = cause else {
            return Some(if from_projectile {
                BuildAccess::Player
            } else {
                BuildAccess::Unrestricted
            });
        };
        if self.is_in_spawn_protection(player, position) {
            player.send_system_message(&TextComponent::translate_cross(
                sculith_data::translation::java::BUILD_SPAWN_PROTECTION,
                sculith_data::translation::java::BUILD_SPAWN_PROTECTION,
                [TextComponent::text(player.gameprofile.name.clone())],
            ));
            return None;
        }
        self.player_build_access(player, *position)
    }

    fn break_block_as(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
        expected: Option<BlockStateId>,
        projectile: Option<&dyn EntityBase>,
        can_commit: impl FnOnce(bool) -> bool,
    ) -> Option<BlockStateId> {
        use crate::block::blocks::container_loot::{PendingRemoval, pending_removal};

        let access = self.block_break_access(position, cause, projectile.is_some())?;
        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air()
            || expected.is_some_and(|state| state != broken_block_state.id)
        {
            return None;
        }

        let (flags, partner, ran_hooks) =
            self.prepare_block_break(*position, cause, flags, broken_block_state.id)?;

        let new_state_id = Self::replacement_after_break(broken_block_state.id);

        // Bed tables match the head. Door and plant tables match the lower
        // half even when the player hits the upper one.
        let (drop_at, drop_state) = partner
            .and_then(|pair| pair.loot_source(*position))
            .map_or((*position, broken_block_state), |other| {
                (other.position, other.expected.to_state())
            });
        // Custom loot tables can read the terrain and block entity. Roll
        // while the original block is present, then publish only on commit.
        let miner = cause.filter(|_| projectile.is_none());
        let drops = (!flags.contains(BlockFlags::SKIP_DROPS)).then(|| {
            let tool = miner
                .map(|player| player.inventory().held_item())
                .filter(|item| !item.is_empty());
            let loot_state = crate::block::blocks::decorated_pot::DecoratedPotBlock::loot_state(
                broken_block,
                drop_state,
                miner,
            );
            let params = crate::world::loot::LootContextParameters {
                world: Some(self),
                tool,
                block_state: Some(loot_state),
                position: Some(drop_at.to_f64()),
                killed_by_player: Some(miner.is_some()),
                this_entity: projectile
                    .or_else(|| miner.map(|player| player.as_ref() as &dyn EntityBase)),
                ..Default::default()
            };
            let items = crate::block::roll_block_drops(self, broken_block, &params);
            let block_entity = (!items.is_empty())
                .then(|| self.get_block_entity(&drop_at))
                .flatten();
            (params, items, block_entity)
        });

        let actor = pending_removal(self, position, broken_block, flags);
        let pending = match &actor {
            Some(actor) => Some(PendingRemoval::prepare(self, actor, miner)?),
            None => None,
        };
        let ran_hooks = ran_hooks || pending.is_some();
        // Paired commits already refresh access for both cells. For a single
        // cell a listener may have revoked spawn or marker bypass permission.
        let access = if ran_hooks
            && partner.is_none()
            && let Some(player) = cause
        {
            self.item_build_access(player, *position)?
        } else {
            access
        };
        let clicked = BlockChange {
            position: *position,
            expected: broken_block_state.id,
            replacement: new_state_id,
            access,
        };
        if !can_commit(ran_hooks) {
            return None;
        }
        let flags = match &pending {
            Some(loot) if !loot.current(self) => return None,
            Some(_) => flags | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
            None => flags,
        };
        let broken_state_id = self.commit_block_removal(clicked, partner, cause, flags)?;
        if let Some(loot) = pending {
            loot.scatter(self, position);
        }
        if let Some((params, items, block_entity)) = drops {
            crate::block::publish_block_drops(
                self,
                broken_block,
                &drop_at,
                true,
                &params,
                items,
                || block_entity,
            );
        }
        self.broadcast_destroy_block_particles(position, broken_state_id, new_state_id, miner);
        if let Some(player) = miner {
            self.emit_player_block_event(
                sculith_data::game_event::GameEvent::BlockDestroy,
                *position,
                broken_block,
                player,
            );
        }

        Some(broken_state_id)
    }

    pub(crate) fn broadcast_destroy_block_particles(
        &self,
        position: &BlockPos,
        broken_state_id: BlockStateId,
        new_state_id: BlockStateId,
        cause: Option<&Arc<Player>>,
    ) {
        let broken_block = Block::from_state_id(broken_state_id);
        if !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let (je_packet, be_packet) =
                Self::destroy_block_particles_packets(position, broken_state_id);
            let chunk_pos = position.chunk_position();
            if let Some(player) = cause {
                // Java predicts its own break effect; Bedrock needs the server event.
                if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                    client.try_enqueue_client_packet(&be_packet);
                }
                self.broadcast_to_chunk_except_editioned(
                    chunk_pos,
                    &[player.get_entity().entity_uuid],
                    &je_packet,
                    &be_packet,
                );
            } else {
                self.broadcast_to_chunk_editioned(chunk_pos, &je_packet, &be_packet);
            }
        }
    }

    #[must_use]
    pub fn get_block_drops(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        entity: Option<&dyn EntityBase>,
    ) -> Vec<ItemStack> {
        let (block, state) = self.get_block_and_state(position);
        if state.is_air() {
            return Vec::new();
        }
        if state.tool_required()
            && !tool
                .as_ref()
                .is_some_and(|stack| stack.is_correct_for_drops(block))
        {
            return Vec::new();
        }
        let Some(loot_table) = block.loot_table.and_then(|key| self.get_loot_table(key)) else {
            return Vec::new();
        };
        let seed: i64 = rand::random();
        let params = crate::world::loot::LootContextParameters {
            world: Some(self),
            tool: Some(tool.unwrap_or_else(|| ItemStack::EMPTY.clone())),
            block_state: Some(state),
            position: Some(position.to_f64()),
            this_entity: entity,
            ..Default::default()
        };
        let mut items = crate::world::loot::generate_loot_from_handle(&loot_table, seed, &params);
        if !items.is_empty()
            && let Some(block_entity) = self.get_block_entity(position)
        {
            for stack in &mut items {
                if Block::from_item_id(stack.item.id) == Some(block) {
                    block_entity.collect_item_components(stack);
                }
            }
        }
        items
    }

    pub fn break_block_naturally(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        trigger_effect: bool,
        mut flags: BlockFlags,
    ) -> bool {
        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air() {
            return false;
        }

        let can_harvest = !broken_block_state.tool_required()
            || tool
                .as_ref()
                .is_none_or(|stack| stack.is_correct_for_drops(broken_block));

        if !flags.contains(BlockFlags::SKIP_DROPS) && can_harvest {
            let params = crate::world::loot::LootContextParameters {
                world: Some(self),
                tool: tool.filter(|item| !item.is_empty()),
                block_state: Some(broken_block_state),
                position: Some(position.to_f64()),
                ..Default::default()
            };
            crate::block::drop_loot(self, broken_block, position, true, &params);
        }

        flags.insert(BlockFlags::SKIP_DROPS);
        let new_state_id = Self::replacement_after_break(broken_block_state.id);

        let broken_state_id = self.set_block_state(position, new_state_id, flags);
        let broken_block = Block::from_state_id(broken_state_id);
        if trigger_effect
            && !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let je_packet = CWorldEvent::new(
                WorldEvent::ParticlesDestroyBlock as i32,
                *position,
                broken_state_id.as_u16().into(),
                false,
            );
            let be_packet = CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(broken_state_id) as i32),
            };
            self.broadcast_to_chunk_editioned(position.chunk_position(), &je_packet, &be_packet);
        }

        broken_state_id != new_state_id || !broken_block.is_air()
    }

    #[must_use]
    pub const fn environment_attributes(&self) -> EnvironmentAttributes<'_> {
        EnvironmentAttributes::new(self)
    }

    #[must_use]
    pub fn get_sky_darken(&self) -> i32 {
        let sky_light_level = self.environment_attributes().get_dimension_value_f32(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplaySkyLightLevel,
        );
        (15.0 - sky_light_level).clamp(0.0, 15.0) as i32
    }

    #[must_use]
    pub fn is_bright_outside(&self) -> bool {
        !self.dimension.has_fixed_time && self.get_sky_darken() < 4
    }

    #[must_use]
    pub fn is_dark_outside(&self) -> bool {
        !self.dimension.has_fixed_time && !self.is_bright_outside()
    }

    /// Checks if daylight burns undead monsters (`EnvironmentAttributes.MONSTERS_BURN`).
    #[must_use]
    pub fn monsters_burn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplayMonstersBurn,
            pos,
        )
    }

    /// Checks if bees should stay inside beehives/nests (`EnvironmentAttributes.BEES_STAY_IN_HIVE`).
    #[must_use]
    pub fn bees_stay_in_hive(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplayBeesStayInHive,
            pos,
        )
    }

    /// Checks if a creaking heart is active (`EnvironmentAttributes.CREAKING_ACTIVE`).
    #[must_use]
    pub fn creaking_active(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplayCreakingActive,
            pos,
        )
    }

    /// Checks if an eyeblossom flower should be open (`EnvironmentAttributes.EYEBLOSSOM_OPEN`).
    #[must_use]
    pub fn eyeblossom_open(&self, pos: &BlockPos) -> Option<bool> {
        self.environment_attributes().get_value_tri_state(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplayEyeblossomOpen,
            pos,
        )
    }

    #[must_use]
    pub fn get_effective_sky_brightness(&self, pos: &BlockPos) -> i32 {
        self.effective_sky_brightness_from(self.get_sky_light_level(pos))
    }

    fn effective_sky_brightness_from(&self, sky_light: u8) -> i32 {
        i32::from(sky_light) - self.get_sky_darken()
    }

    #[must_use]
    pub fn get_sun_angle(&self, pos: &BlockPos) -> f32 {
        let sun_angle_deg = self.environment_attributes().get_value_f32(
            sculith_data::environment_attribute::EnvironmentAttribute::VisualSunAngle,
            pos,
        );
        sun_angle_deg * (std::f32::consts::PI / 180.0)
    }

    #[must_use]
    pub fn get_moon_phase(&self) -> MoonPhase {
        self.environment_attributes()
            .get_dimension_value_moon_phase()
    }

    #[must_use]
    pub fn get_moon_brightness(&self, pos: &BlockPos) -> f32 {
        let moon_phase = self.environment_attributes().get_value_moon_phase(pos);
        MOON_BRIGHTNESS_PER_PHASE[usize::from(moon_phase.index())]
    }

    #[must_use]
    pub fn can_pillager_patrol_spawn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplayCanPillagerPatrolSpawn,
            pos,
        )
    }

    #[must_use]
    pub fn surface_slime_spawn_chance(&self, pos: &BlockPos) -> f32 {
        self.environment_attributes().get_value_f32(
            sculith_data::environment_attribute::EnvironmentAttribute::GameplaySurfaceSlimeSpawnChance,
            pos,
        )
    }

    #[must_use]
    pub fn villager_activity(&self, pos: &BlockPos, baby: bool) -> Activity {
        self.environment_attributes().get_value_activity(baby, pos)
    }

    pub fn get_raw_brightness(&self, pos: &BlockPos, sky_darken: u8) -> u8 {
        self.level
            .light_engine
            .get_raw_brightness(&self.level, pos, sky_darken)
    }

    pub fn get_max_local_raw_brightness(&self, pos: &BlockPos) -> u8 {
        self.get_raw_brightness(pos, self.get_sky_darken() as u8)
    }

    /// local brightness through the dimension curve.
    #[must_use]
    pub fn get_light_level_dependent_magic_value(&self, pos: &BlockPos) -> f32 {
        brightness::light_level_curve(
            self.get_max_local_raw_brightness(pos),
            self.dimension.ambient_light,
        )
    }

    #[must_use]
    pub fn get_pathfinding_cost_from_light_levels(&self, pos: &BlockPos) -> f32 {
        self.get_light_level_dependent_magic_value(pos) - 0.5
    }

    /// [`Self::get_light_level_dependent_magic_value`] for a sky light the caller already read.
    #[must_use]
    pub fn light_level_dependent_magic_value_with_sky(&self, pos: &BlockPos, sky_light: u8) -> f32 {
        let sky_light = sky_light.saturating_sub(self.get_sky_darken() as u8);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        brightness::light_level_curve(sky_light.max(block_light), self.dimension.ambient_light)
    }

    pub fn get_block_light_level(&self, position: &BlockPos) -> Option<u8> {
        self.level
            .light_engine
            .get_block_light_level(&self.level, position)
    }

    pub fn get_sky_light_level(&self, position: &BlockPos) -> u8 {
        self.level
            .light_engine
            .get_sky_light_level(&self.level, position)
    }

    #[must_use]
    pub fn can_see_sky(&self, position: &BlockPos) -> bool {
        self.is_within_build_height(position)
            && self.get_sky_light_level(position) >= MAX_LIGHT_LEVEL
    }

    /// [`Self::can_see_sky`] for a sky light the caller already read.
    #[must_use]
    pub const fn can_see_sky_with_light(&self, position: &BlockPos, sky_light: u8) -> bool {
        self.is_within_build_height(position) && sky_light >= MAX_LIGHT_LEVEL
    }

    const fn is_within_build_height(&self, position: &BlockPos) -> bool {
        position.0.y >= self.dimension.min_y
            && position.0.y < self.dimension.min_y + self.dimension.height
    }

    pub fn set_block_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_block_light_level(&self.level, position, light_level);
    }

    pub fn set_sky_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_sky_light_level(&self.level, position, light_level);
    }

    /// Enqueue a revised column in the normal delivery budget. This avoids
    /// re-entering a plugin's outbound packet callback from a biome edit.
    pub fn refresh_biome_chunk(&self, chunk: &SyncChunk) {
        self.refresh_biome_viewers(&[Vector2::new(chunk.x, chunk.z)], false);
    }

    /// Java commands can send an immediate biomes-only packet. Bedrock
    /// needs the whole column with the client override bit set.
    pub(crate) fn refresh_biome_viewers(&self, changed: &[Vector2<i32>], bedrock_only: bool) {
        if changed.is_empty() {
            return;
        }
        for player in self.players.load().iter() {
            let bedrock = player.client.bedrock().is_some();
            if bedrock_only && !bedrock {
                continue;
            }
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !std::ptr::eq(self, player.world().as_ref()) {
                continue;
            }
            let view = player.watched_section.load();
            for &pos in changed {
                let visible = if bedrock {
                    chunker::bedrock_column_in_view(view, pos)
                } else {
                    view.is_within_distance(pos.x, pos.y)
                };
                if visible && sender.is_chunk_sent(&pos) {
                    sender.enqueue_chunk(pos);
                }
            }
        }
    }

    pub fn get_biome(&self, position: &BlockPos) -> &'static Biome {
        let chunk_pos = position.chunk_position();
        if let Some(chunk) = self.level.loaded_chunks.get(&chunk_pos) {
            let id = chunk
                .section
                .get_rough_biome_absolute_y(
                    (position.0.x & 15) as usize,
                    position.0.y,
                    (position.0.z & 15) as usize,
                )
                .unwrap_or(0);
            Biome::from_id(id).unwrap_or(&Biome::PLAINS)
        } else {
            &Biome::PLAINS
        }
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.level
            .schedule_block_tick(block, block_pos, delay, priority);
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.level
            .schedule_fluid_tick(fluid, block_pos, delay, priority);
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.level.is_block_tick_scheduled(block_pos, block)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.level.is_fluid_tick_scheduled(block_pos, fluid)
    }

    /// Close container screens for all players who have a container open at the given block position.
    pub fn close_container_screens_at(&self, position: &BlockPos) {
        let players = self.players.load();
        for player in players.iter() {
            if player.open_container_pos.load() == Some(*position) {
                player.close_handled_screen();
            }
        }
    }

    fn block_drop_position(pos: &BlockPos) -> Vector3<f64> {
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;
        let mut random = rand::rng();
        Vector3::new(
            f64::from(pos.0.x) + 0.5 + random.random_range(-0.25..0.25),
            f64::from(pos.0.y) + 0.5 + random.random_range(-0.25..0.25) - half_height,
            f64::from(pos.0.z) + 0.5 + random.random_range(-0.25..0.25),
        )
    }

    pub fn drop_stack(self: &Arc<Self>, pos: &BlockPos, stack: ItemStack) {
        self.try_drop_stack(pos, stack, || true);
    }

    /// Commit the source change only after both cancellable spawn hooks.
    pub(crate) fn try_drop_stack(
        self: &Arc<Self>,
        pos: &BlockPos,
        stack: ItemStack,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let Some(item_entity) = self.prepare_block_drop(pos, stack) else {
            return false;
        };
        self.spawn_entity_with_init(item_entity, commit, EntityBase::init_data_tracker)
    }

    /// Approve an individual stack before committing a batch transfer.
    pub(crate) fn prepare_block_drop(
        self: &Arc<Self>,
        pos: &BlockPos,
        stack: ItemStack,
    ) -> Option<Arc<ItemEntity>> {
        if stack.is_empty() {
            return None;
        }

        let entity = self.prepare_drop_entity(Self::block_drop_position(pos), &stack)?;
        Some(Arc::new(ItemEntity::new(entity, stack)))
    }

    /// Reserve the ID and run the item hook at the actual drop position. The
    /// general entity hook runs later, before publishing or debiting a slot.
    pub(crate) fn prepare_drop_entity(
        self: &Arc<Self>,
        position: Vector3<f64>,
        stack: &ItemStack,
    ) -> Option<Entity> {
        if stack.is_empty() {
            return None;
        }
        let entity = Entity::new(self.clone(), position, &EntityType::ITEM);
        if let Some(server) = self.server.upgrade()
            && server
                .plugin_manager
                .fire_blocking_lazy(&server, || {
                    crate::plugin::api::events::entity::item_spawn::ItemSpawnEvent::new(
                        entity.entity_id,
                        position,
                        stack.item.registry_key.to_owned(),
                    )
                })
                .is_some_and(|event| event.cancelled)
        {
            return None;
        }
        Some(entity)
    }

    pub fn drop_stack_from_face(
        self: &Arc<Self>,
        pos: &BlockPos,
        face: BlockDirection,
        stack: ItemStack,
    ) {
        if stack.is_empty() {
            return;
        }

        let offset = face.to_offset();
        let step_x = offset.x;
        let step_y = offset.y;
        let step_z = offset.z;

        let half_width = f64::from(EntityType::ITEM.dimension[0]) / 2.0;
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;

        let (spawn_pos, velocity) = {
            let mut r = rand::rng();
            let x = f64::from(pos.0.x)
                + 0.5
                + if step_x == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_x) * (0.5 + half_width)
                };
            let y = f64::from(pos.0.y)
                + 0.5
                + if step_y == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_y) * (0.5 + half_height)
                }
                - half_height;
            let z = f64::from(pos.0.z)
                + 0.5
                + if step_z == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_z) * (0.5 + half_width)
                };

            let delta_x = if step_x == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step_x) * 0.1
            };
            let delta_y = if step_y == 0 {
                r.random_range(0.0..0.1)
            } else {
                f64::from(step_y) * 0.1 + 0.1
            };
            let delta_z = if step_z == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step_z) * 0.1
            };

            (
                Vector3::new(x, y, z),
                Vector3::new(delta_x, delta_y, delta_z),
            )
        };

        let Some(entity) = self.prepare_drop_entity(spawn_pos, &stack) else {
            return;
        };
        let item_entity = Arc::new(ItemEntity::new_with_velocity(entity, stack, velocity, 10));
        self.spawn_entity(item_entity);
    }

    pub fn strike_lightning(self: &Arc<Self>, pos: Vector3<f64>, effect_only: bool) {
        use sculith_data::entity::EntityType;
        use uuid::Uuid;
        let server_ref = self.server.upgrade();
        if let Some(server_ref) = server_ref {
            let mut event =
                crate::plugin::api::events::world::lightning_strike::LightningStrikeEvent::new(
                    pos,
                    effect_only,
                );
            server_ref
                .plugin_manager
                .fire_blocking(&server_ref, &mut event);
            if event.cancelled {
                return;
            }
        }

        let lightning = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos,
            self,
            Uuid::new_v4(),
        );

        if let Some(bolt) = lightning
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            bolt.set_visual_only(effect_only);
        }

        self.spawn_entity(lightning);
    }

    /* ItemScatterer.java */
    pub fn scatter_inventory(
        self: &Arc<Self>,
        position: &BlockPos,
        inventory: &Arc<dyn Inventory>,
    ) {
        self.scatter_inventory_with_maps(position, inventory, &mut []);
    }

    pub(crate) fn scatter_inventory_with_maps(
        self: &Arc<Self>,
        position: &BlockPos,
        inventory: &Arc<dyn Inventory>,
        maps: &mut [map::PendingExplorer],
    ) {
        for i in 0..inventory.size() {
            self.scatter_stack_with_maps(
                f64::from(position.0.x),
                f64::from(position.0.y),
                f64::from(position.0.z),
                inventory.remove_stack(i),
                maps,
            );
        }
    }

    pub fn scatter_stack(self: &Arc<Self>, x: f64, y: f64, z: f64, stack: ItemStack) {
        self.scatter_stack_with_maps(x, y, z, stack, &mut []);
    }

    fn scatter_stack_with_maps(
        self: &Arc<Self>,
        x: f64,
        y: f64,
        z: f64,
        mut stack: ItemStack,
        maps: &mut [map::PendingExplorer],
    ) {
        const TRIANGULAR_DEVIATION: f64 = 0.114_850_001_711_398_36;

        const XZ_MODE: f64 = 0.0;
        const Y_MODE: f64 = 0.2;

        let width = f64::from(EntityType::ITEM.dimension[0]);
        let half_width = width / 2.0;
        let spawn_area = 1.0 - width;

        let mut rng = Xoroshiro::from_seed(get_seed());

        // TODO: Use world random here: world.random.nextDouble()
        let x = rng.next_f64().mul_add(spawn_area, x.floor()) + half_width;
        let y = rng.next_f64().mul_add(spawn_area, y.floor());
        let z = rng.next_f64().mul_add(spawn_area, z.floor()) + half_width;

        while !stack.is_empty() {
            let item = stack.split((rng.next_bounded_i32(21) + 10) as u8);
            let velocity = Vector3::new(
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(Y_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
            );

            let entity = Entity::new(self.clone(), Vector3::new(x, y, z), &EntityType::ITEM);
            let has_map = !maps.is_empty()
                && item
                    .get_data_component::<sculith_data::data_component_impl::MapIdImpl>()
                    .is_some();
            let entity = Arc::new(ItemEntity::new_with_velocity(entity, item, velocity, 10));
            if !has_map {
                self.spawn_entity(entity);
                continue;
            }
            // Splits can share one reservation. The first accepted drop
            // publishes it before the item becomes visible to viewers.
            self.spawn_entity_with_init(
                entity.clone(),
                || {
                    let item = entity
                        .get_item_stack()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map::PendingExplorer::publish_for(maps, &item);
                    true
                },
                EntityBase::init_data_tracker,
            );
        }
    }
    /* End ItemScatterer.java */

    pub fn sync_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        let chunk_pos = position.chunk_position();
        self.broadcast_to_chunk(
            chunk_pos,
            &CWorldEvent::new(world_event as i32, position, data, false),
        );
    }

    pub fn sync_global_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        self.broadcast_packet_all(&CWorldEvent::new(world_event as i32, position, data, true));
    }

    pub fn set_block_destroy_stage(&self, entity_id: i32, location: BlockPos, stage: i8) {
        let chunk_pos = location.chunk_position();
        let packet = CSetBlockDestroyStage::new(entity_id.into(), location, stage);
        self.broadcast_to_chunk(chunk_pos, &packet);
    }
    #[must_use]
    pub fn is_valid(dest: BlockPos) -> bool {
        Self::is_valid_horizontally(dest) && Self::is_valid_vertically(dest.0.y)
    }
    #[must_use]
    pub fn is_valid_horizontally(dest: BlockPos) -> bool {
        // Note: 30_000_000 is not valid, but -30_000_000 is.
        (-30_000_000..30_000_000).contains(&dest.0.x)
            && (-30_000_000..30_000_000).contains(&dest.0.z)
    }
    #[must_use]
    pub fn is_valid_vertically(y: i32) -> bool {
        // Note: 20_000_000 is not valid, but -20_000_000 is.
        (-20_000_000..20_000_000).contains(&y)
    }
    #[must_use]
    pub fn is_in_build_limit(&self, dest: BlockPos) -> bool {
        self.is_in_height_limit(dest.0.y) && Self::is_valid_horizontally(dest)
    }
    #[must_use]
    pub fn is_in_height_limit(&self, y: i32) -> bool {
        (self.get_bottom_y()..=self.get_top_y()).contains(&y)
    }
    pub const fn get_bottom_y(&self) -> i32 {
        self.dimension.min_y
    }
    pub const fn get_top_y(&self) -> i32 {
        self.dimension.min_y + self.dimension.height - 1
    }
    /// Gets a `Block` from the block registry. Returns `Block::AIR` if the block was not found.
    pub fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }

    #[must_use]
    pub fn get_block_state_id_if_loaded(&self, position: &BlockPos) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk
                .section
                .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
        })?
    }

    #[must_use]
    pub fn get_block_state_if_loaded(&self, position: &BlockPos) -> Option<&'static BlockState> {
        self.get_block_state_id_if_loaded(position)
            .map(BlockState::from_id)
    }

    #[must_use]
    pub fn is_loaded(&self, position: &BlockPos) -> bool {
        self.get_block_state_id_if_loaded(position).is_some()
    }

    /// Whether every chunk touching the block rectangle is loaded.
    #[must_use]
    pub fn has_chunks_at(&self, x0: i32, z0: i32, x1: i32, z1: i32) -> bool {
        (x0 >> 4..=x1 >> 4).all(|chunk_x| {
            (z0 >> 4..=z1 >> 4)
                .all(|chunk_z| self.level.is_chunk_loaded(&Vector2::new(chunk_x, chunk_z)))
        })
    }

    /// Whether `pos` lies in a piece of a generated structure from the `structures` tag.
    #[must_use]
    pub fn has_structure_piece_at(
        &self,
        pos: BlockPos,
        structures: &sculith_data::tag::Tag,
    ) -> bool {
        let wanted: Vec<_> = structures
            .0
            .iter()
            .filter_map(|name| sculith_data::structures::StructureKeys::from_name(name))
            .collect();
        self.level
            .world_gen
            .load()
            .has_structure_piece_at(pos, &wanted)
    }

    /// A random living player in this world.
    #[must_use]
    pub fn get_random_player(&self) -> Option<Arc<Player>> {
        let players: Vec<_> = self
            .players
            .load()
            .iter()
            .filter(|player| player.living_entity.entity.is_alive())
            .cloned()
            .collect();
        players.choose(&mut rng()).cloned()
    }

    const fn contains_embedded_water(id: BlockStateId) -> bool {
        // These blocks contain source water without a `waterlogged` property.
        matches!(
            id.to_block_id(),
            sculith_data::BlockId::KELP
                | sculith_data::BlockId::KELP_PLANT
                | sculith_data::BlockId::SEAGRASS
                | sculith_data::BlockId::TALL_SEAGRASS
                | sculith_data::BlockId::BUBBLE_COLUMN
        ) || id.is_waterlogged()
    }

    // Preserve water inside a broken block, but never recreate a removed fluid.
    pub(crate) const fn replacement_after_break(id: BlockStateId) -> BlockStateId {
        if Self::contains_embedded_water(id) {
            Block::WATER.default_state.id
        } else {
            BlockStateId::AIR
        }
    }

    pub(crate) fn get_fluid_from_state_id(id: BlockStateId) -> &'static sculith_data::fluid::Fluid {
        if let Some(fluid) = Fluid::from_state_id(id) {
            return fluid.to_flowing();
        }
        if Self::contains_embedded_water(id) {
            &Fluid::FLOWING_WATER
        } else {
            &Fluid::EMPTY
        }
    }

    pub(crate) fn fluid_state_from_block_state(id: BlockStateId) -> (&'static Fluid, FluidState) {
        let fluid = Self::get_fluid_from_state_id(id);
        let source = if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            &Fluid::EMPTY
        };
        let mut state = source.states[source.default_state_index as usize].clone();

        if matches!(
            id.to_block_id(),
            sculith_data::BlockId::WATER | sculith_data::BlockId::LAVA
        ) {
            // LiquidBlock#getFluidState: source, amounts 7..1, then falling amount 8.
            // The fluid family's first state is not the state of the actual block.
            let level =
                sculith_data::block_properties::WaterLikeProperties::from_state_id(id).level;
            let amount = if level == 0 || level >= 8 {
                8
            } else {
                8 - level
            };
            state.height = f32::from(amount) / 9.0;
            state.level = i16::from(amount);
            state.is_source = level == 0;
            state.is_still = state.is_source;
            state.falling = level >= 8;
            state.block_state_id = sculith_data::block_properties::WaterLikeProperties {
                level: level.min(8),
            }
            .to_state_id(id.to_block());
        }

        // Keep the normalized family used by fluid callbacks, independently of source state.
        (fluid, state)
    }

    pub fn get_fluid(&self, position: &BlockPos) -> &'static sculith_data::fluid::Fluid {
        let id = self.get_block_state_id(position);
        Self::get_fluid_from_state_id(id)
    }

    pub fn get_block_and_fluid(
        &self,
        position: &BlockPos,
    ) -> (
        &'static sculith_data::Block,
        &'static sculith_data::fluid::Fluid,
    ) {
        let id = self.get_block_state_id(position);
        (id.to_block(), Self::get_fluid_from_state_id(id))
    }

    pub fn get_fluid_and_fluid_state(&self, position: &BlockPos) -> (&'static Fluid, FluidState) {
        let id = self.get_block_state_id(position);
        Self::fluid_state_from_block_state(id)
    }

    /// Whether the fluid at `position` is in `tag`, with a source counting as the still fluid.
    pub fn fluid_state_has_tag(
        &self,
        position: &BlockPos,
        tag: &'static sculith_data::tag::Tag,
    ) -> bool {
        use sculith_data::tag::Taggable;
        let (fluid, state) = self.get_fluid_and_fluid_state(position);
        let fluid = if !state.is_source {
            fluid
        } else if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            fluid
        };
        fluid.has_tag(tag)
    }

    /// `FluidState#getHeight` includes the full block when the same fluid is above.
    /// Keep `state.height` as the own height used by flow-velocity calculations.
    pub fn get_fluid_height(&self, position: &BlockPos, fluid: &Fluid, state: &FluidState) -> f32 {
        if state.is_empty {
            0.0
        } else if fluid.matches_type(self.get_fluid(&position.up())) {
            1.0
        } else {
            state.height
        }
    }

    pub fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Gets the `BlockState` from the block registry. Returns Air if the block state was not found.
    pub fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id(position);
        BlockState::from_id(id)
    }

    /// Gets the Block + Block state from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state(
        &self,
        position: &BlockPos,
    ) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state_id(position);
        BlockState::from_id_with_block(id)
    }

    /// Gets the Block + state id from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state_id(&self, position: &BlockPos) -> (&'static Block, BlockStateId) {
        let id = self.get_block_state_id(position);
        (Block::from_state_id(id), id)
    }

    /// Updates neighboring blocks of a block with a specified source block
    pub fn update_neighbors_at(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        source_block: &Block,
        except: Option<BlockDirection>,
    ) {
        neighbor_updater::update_neighbors_at(self, block_pos, source_block, except);
    }

    /// Updates neighboring blocks of a block
    pub fn update_neighbors(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        except: Option<BlockDirection>,
    ) {
        let source_block = self.get_block(block_pos);
        self.update_neighbors_at(block_pos, source_block, except);
    }

    pub fn update_neighbor(self: &Arc<Self>, neighbor_block_pos: &BlockPos, source_block: &Block) {
        neighbor_updater::update_neighbor(self, neighbor_block_pos, source_block);
    }

    fn execute_neighbor_update(
        self: &Arc<Self>,
        position: &BlockPos,
        source_position: &BlockPos,
        source_block: &Block,
        include_fluid: bool,
    ) {
        let (block, fluid) = if include_fluid {
            let (block, fluid) = self.get_block_and_fluid(position);
            (block, Some(fluid))
        } else {
            (self.get_block(position), None)
        };

        let mut event = BlockPhysicsEvent::new(*position, *source_position);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        if event.cancelled {
            return;
        }

        if let Some(sculith_block) = self.block_registry.block_behaviour(block.id) {
            sculith_block.on_neighbor_update(OnNeighborUpdateArgs {
                world: self,
                block,
                position,
                source_block,
                notify: false,
            });
        }

        if let Some(fluid) = fluid
            && let Some(fluid_behaviour) = self.block_registry.fluid_behaviour(fluid.id)
        {
            fluid_behaviour.on_neighbor_update(self, fluid, position, false);
        }
    }

    pub fn update_neighbour_for_output_signal(
        self: &Arc<Self>,
        pos: &BlockPos,
        changed_block: &Block,
    ) {
        for direction in BlockDirection::horizontal() {
            let mut relative_pos = pos.offset(direction.to_offset());
            if self.is_loaded(&relative_pos) {
                let state = self.get_block_state(&relative_pos);
                if state.id.to_block() == &Block::COMPARATOR {
                    self.update_neighbor(&relative_pos, changed_block);
                } else if state.is_solid_block() {
                    relative_pos = relative_pos.offset(direction.to_offset());
                    if self.is_loaded(&relative_pos) {
                        let second_state = self.get_block_state(&relative_pos);
                        if second_state.id.to_block() == &Block::COMPARATOR {
                            self.update_neighbor(&relative_pos, changed_block);
                        }
                    }
                }
            }
        }
    }

    /// Sends output-signal updates for block entities changed this tick, in list order.
    fn flush_comparator_updates(self: &Arc<Self>, block_entities: &[Arc<dyn BlockEntity>]) {
        for be in block_entities {
            // Vanilla `BlockEntity.setChanged` -> `Level.updateNeighbourForOutputSignal`.
            if !be.is_comparator_dirty() {
                continue;
            }
            be.clear_comparator_dirty();
            let pos = be.get_position();
            // The list is a snapshot, so the chunk may be gone by now.
            if let Some(state_id) = self.get_block_state_id_if_loaded(&pos) {
                self.update_neighbour_for_output_signal(&pos, state_id.to_block());
            }
        }
    }

    pub fn update_from_neighbor_shapes(
        self: &Arc<Self>,
        state_id: BlockStateId,
        pos: &BlockPos,
    ) -> BlockStateId {
        let mut current_state_id = state_id;
        for direction in BlockDirection::all() {
            let block = Block::from_state_id(current_state_id);
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = self.get_block_state_id(&neighbor_pos);
            current_state_id = self.block_registry.get_state_for_neighbor_update(
                self,
                block,
                current_state_id,
                pos,
                direction,
                &neighbor_pos,
                neighbor_state_id,
            );
        }
        current_state_id
    }

    /// Mirrors `ServerLevel.updateNeighboursOnBlockSet(pos, oldState)`.
    pub fn update_neighbours_on_block_set(
        self: &Arc<Self>,
        pos: &BlockPos,
        old_state_id: BlockStateId,
    ) {
        let current_state_id = self.get_block_state_id(pos);
        let current_block = Block::from_state_id(current_state_id);
        let old_block = Block::from_state_id(old_state_id);
        if old_block != current_block {
            self.block_registry.on_state_replaced(
                self,
                old_block,
                pos,
                old_state_id,
                false,
                BlockFlags::NOTIFY_NEIGHBORS,
            );
        }
        self.update_neighbors_at(pos, current_block, None);
        if current_state_id.has_analog_output_signal() {
            self.update_neighbour_for_output_signal(pos, current_block);
        }
    }

    /// Loads custom NBT into the block entity at `pos` while preserving its `id` and coordinates.
    /// Returns `None` if no block entity exists at `pos`, or `Some(changed)` indicating whether
    /// the serialized block-entity fields changed.
    pub fn load_block_entity_nbt(
        self: &Arc<Self>,
        pos: BlockPos,
        tag: &NbtCompound,
    ) -> Option<bool> {
        let existing = self.get_block_entity(&pos)?;
        let mut before = NbtCompound::new();
        existing.write_nbt(&mut before);

        let mut load_nbt = tag.clone();
        load_nbt.child_tags.remove(REPEAT_COUNTDOWN_TAG);
        load_nbt.child_tags.remove(PENDING_COMMANDS_TAG);
        load_nbt.put_string("id", existing.resource_location().to_string());
        load_nbt.put_int("x", pos.0.x);
        load_nbt.put_int("y", pos.0.y);
        load_nbt.put_int("z", pos.0.z);
        let reloaded = crate::block::entities::block_entity_from_nbt(&load_nbt)?;

        let mut after = NbtCompound::new();
        reloaded.write_nbt(&mut after);
        let changed = before != after;

        if let Some(current) = existing.as_any().downcast_ref::<CommandBlockEntity>()
            && current.timing.has_delay()
            && let Some(command) = after.get_string("Command")
            && before.child_tags.len() == after.child_tags.len()
            && before.child_tags.iter().all(|(key, value)| {
                key.as_ref() == "Command" || after.child_tags.get(key) == Some(value)
            })
        {
            // Retain the actor that already owns the pending scheduler callbacks.
            current.set_command_text(command);
            self.update_block_entity(&existing);
        } else {
            reloaded.set_world(Arc::downgrade(self));
            self.add_block_entity(reloaded.clone());
            let full_nbt = self.block_entity_save_data(reloaded.as_ref());
            self.add_block_entity_nbt(pos, &full_nbt);
            reloaded.on_nbt_loaded(self, Some(existing.as_ref()));
        }
        let current_state_id = self.get_block_state_id(&pos);
        self.send_block_updated(&pos, current_state_id, current_state_id);
        if current_state_id.has_analog_output_signal() {
            self.update_neighbour_for_output_signal(&pos, Block::from_state_id(current_state_id));
        }

        Some(changed)
    }

    /// Mirrors `BlockInput.place(level, pos, update)`.
    pub fn place_block_input(
        self: &Arc<Self>,
        pos: &BlockPos,
        input: &crate::command::argument_types::block::BlockInput,
        flags: BlockFlags,
    ) -> bool {
        self.place_block_input_with_lighting(pos, input, flags, None)
    }

    // A fill still runs ordinary placement, block-entity and neighbour callbacks.
    // Only the final lighting propagation can be shared between its writes.
    pub(crate) fn place_block_input_with_lighting(
        self: &Arc<Self>,
        pos: &BlockPos,
        input: &crate::command::argument_types::block::BlockInput,
        flags: BlockFlags,
        lights: Option<&mut Vec<BlockPos>>,
    ) -> bool {
        let mut state_id = if flags.contains(BlockFlags::UPDATE_KNOWN_SHAPE) {
            input.state_id
        } else {
            let shaped = self.update_from_neighbor_shapes(input.state_id, pos);
            if sculith_data::block_properties::is_air(shaped) {
                input.state_id
            } else {
                shaped
            }
        };
        state_id = input.overwrite_defined_properties(state_id);

        let replaced_state_id = self.set_block_state_with_lighting(pos, state_id, flags, lights);
        let nbt_affected = input
            .nbt
            .as_ref()
            .is_some_and(|tag| self.load_block_entity_nbt(*pos, tag) == Some(true));

        replaced_state_id != state_id || nbt_affected
    }

    pub fn replace_with_state_for_neighbor_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        flags: BlockFlags,
    ) {
        neighbor_updater::update_shape(self, block_pos, direction, flags);
    }

    fn execute_shape_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        neighbor_pos: &BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    ) {
        let (block, block_state_id) = self.get_block_and_state_id(block_pos);

        if flags.contains(BlockFlags::SKIP_REDSTONE_WIRE_STATE_REPLACEMENT)
            && *block == Block::REDSTONE_WIRE
        {
            return;
        }

        let new_state_id = self.block_registry.get_state_for_neighbor_update(
            self,
            block,
            block_state_id,
            block_pos,
            direction,
            neighbor_pos,
            neighbor_state_id,
        );

        if new_state_id != block_state_id {
            if is_air(new_state_id) {
                self.break_block(block_pos, None, flags | BlockFlags::NOTIFY_ALL);
            } else {
                self.set_block_state(block_pos, new_state_id, flags);
            }
        }
    }

    /// Returns whether monsters can be spawned in the world
    pub fn should_spawn_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs
            && level_data.game_rules.spawn_monsters
            && level_data.difficulty != Difficulty::Peaceful
    }

    /// The saved NBT of the block entity at the position, if any.
    pub fn get_block_entity_nbt(&self, block_pos: &BlockPos) -> Option<NbtCompound> {
        self.get_block_entity(block_pos)
            .map(|be| block_entity_nbt(be.as_ref()))
    }

    /// Like [`Self::get_block_entity_nbt`], for a caller already inside `read_chunk_sync`
    /// of the chunk holding `block_pos`. Reading that chunk again could deadlock.
    pub fn get_block_entity_nbt_in_chunk(
        &self,
        chunk: &ChunkData,
        block_pos: &BlockPos,
    ) -> Option<NbtCompound> {
        if let Some(nbt) = self
            .block_entities
            .get(&block_pos.chunk_position())
            .and_then(|m| m.get(block_pos).map(|be| block_entity_nbt(be.as_ref())))
        {
            return Some(nbt);
        }
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(block_pos)
            .cloned()
    }

    fn weak_self(&self) -> Option<Weak<Self>> {
        self.server.upgrade().and_then(|server| {
            server
                .worlds
                .load()
                .iter()
                .find(|world| world.uuid == self.uuid)
                .map(Arc::downgrade)
        })
    }

    /// Updates the slot and the sensor count under the same shard guard, including
    /// when a lazy load races another installation. Returns whether a slot existed.
    fn replace_live_block_entity(
        &self,
        pos: BlockPos,
        replacement: Option<Arc<dyn BlockEntity>>,
    ) -> bool {
        let chunk = pos.chunk_position();
        let mut entries = if replacement.is_some() {
            self.block_entities.entry(chunk).or_default()
        } else {
            let Some(entries) = self.block_entities.get_mut(&chunk) else {
                return false;
            };
            entries
        };
        let new_sensor = replacement.as_deref().and_then(sensor_listener).is_some();
        let previous = match replacement {
            Some(actor) => {
                // Capture registration (not construction) order, including across chunk edges.
                if let Some(hopper) = actor
                    .as_any()
                    .downcast_ref::<crate::block::entities::hopper::HopperBlockEntity>(
                ) && !entries
                    .get(&pos)
                    .is_some_and(|old| Arc::ptr_eq(old, &actor))
                {
                    hopper.tick_order.store(
                        self.hopper_order.fetch_add(1, Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                }
                entries.insert(pos, actor)
            }
            None => entries.shift_remove(&pos),
        };
        let old_sensor = previous.as_deref().and_then(sensor_listener).is_some();
        if new_sensor && !old_sensor {
            self.live_sensor_count.fetch_add(1, Ordering::Release);
        } else if old_sensor && !new_sensor {
            self.live_sensor_count.fetch_sub(1, Ordering::Release);
        }
        drop(entries);
        previous.is_some()
    }

    pub fn get_block_entity(&self, block_pos: &BlockPos) -> Option<Arc<dyn BlockEntity>> {
        let chunk_pos = block_pos.chunk_position();
        if let Some(entity) = self
            .block_entities
            .get(&chunk_pos)
            .and_then(|m| m.get(block_pos).cloned())
        {
            return Some(entity);
        }

        let nbt = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(block_pos)
                    .cloned()
            })
            .flatten()?;
        if let Some(custom_data) = nbt
            .get_compound(BLOCK_ENTITY_CUSTOM_DATA_TAG)
            .or_else(|| nbt.get_compound("PumpkinCustomData"))
            .or_else(|| nbt.get_compound("BukkitValues"))
        {
            self.custom_block_entity_data
                .insert(*block_pos, custom_data.clone());
        }
        let entity = block_entity_from_nbt(&nbt)?;
        if let Some(weak) = self.weak_self() {
            entity.set_world(weak);
        }
        self.replace_live_block_entity(*block_pos, Some(entity.clone()));
        Some(entity)
    }

    pub(crate) fn bedrock_block_entity_data(
        &self,
        state_id: BlockStateId,
        position: BlockPos,
    ) -> Option<NbtCompound> {
        self.get_block_entity(&position)?
            .bedrock_block_actor_data(state_id)
    }

    /// Block actor tags can change without advancing either terrain palette generation.
    pub(crate) fn chunk_has_block_entities(&self, chunk: &ChunkData) -> bool {
        self.block_entities
            .get(&Vector2::new(chunk.x, chunk.z))
            .is_some_and(|entries| !entries.is_empty())
            || !chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    /// Builds Bedrock block actor tags that are not represented by Java block states alone.
    pub fn bedrock_chunk_block_actors(&self, chunk: &ChunkData) -> Vec<NbtCompound> {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let live_entities: FxHashMap<_, _> = self
            .block_entities
            .get(&chunk_pos)
            .map(|entities| {
                entities
                    .iter()
                    .map(|(position, entity)| (*position, entity.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let pending = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        live_entities
            .iter()
            .filter_map(|(position, entity)| {
                let relative = position.chunk_relative_position();
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .and_then(|state_id| {
                        let name = entity.get_custom_name().map(TextComponent::get_text);
                        bedrock_chest_block_actor(state_id, *position, name.as_deref())
                            .or_else(|| entity.bedrock_block_actor_data(state_id))
                    })
            })
            .chain(
                pending
                    .iter()
                    .filter(|(position, _)| !live_entities.contains_key(position))
                    .filter_map(|(position, nbt)| {
                        let relative = position.chunk_relative_position();
                        let state_id = chunk.section.get_block_absolute_y(
                            relative.x as usize,
                            relative.y,
                            relative.z as usize,
                        )?;
                        let name = nbt
                            .get_string("CustomName")
                            .or_else(|| nbt.get_string("custom_name"));
                        bedrock_chest_block_actor(state_id, *position, name).or_else(|| {
                            let actor = block_entity_from_nbt(nbt)?;
                            if matches!(
                                actor.resource_location(),
                                TrialSpawnerBlockEntity::ID | VaultBlockEntity::ID
                            ) && let Some(world) = self.weak_self()
                            {
                                actor.set_world(world);
                            }
                            actor.bedrock_block_actor_data(state_id)
                        })
                    }),
            )
            .collect()
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "keep the owned native block entity API"
    )]
    pub fn add_block_entity(&self, block_entity: Arc<dyn BlockEntity>) {
        if let Some(weak) = self.weak_self() {
            block_entity.set_world(weak);
        }
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        let install = || {
            self.replace_live_block_entity(block_pos, Some(block_entity.clone()));
        };
        if self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.edit_block_actors(|_| {
                    install();
                    true
                })
            })
            .is_none()
        {
            install();
        }
        self.update_block_entity(&block_entity);
    }

    pub fn add_block_entity_nbt(&self, block_pos: BlockPos, nbt: &NbtCompound) {
        let chunk_pos = block_pos.chunk_position();
        if self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.edit_block_actors(|pending| {
                    pending.insert(block_pos, nbt.clone());
                    true
                })
            })
            .is_some()
        {
            self.pending_block_entity_migrations.push(chunk_pos);
        }
    }

    pub fn remove_block_entity(&self, block_pos: &BlockPos) {
        let chunk_pos = block_pos.chunk_position();
        let remove_live = || self.replace_live_block_entity(*block_pos, None);
        let removed = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.edit_block_actors(|pending| {
                    // The NBT also serves lazy loading; leaving it revives removed entities.
                    let removed_pending = pending.remove(block_pos).is_some();
                    remove_live() || removed_pending
                })
            })
            .unwrap_or_else(remove_live);
        if removed {
            self.custom_block_entity_data.remove(block_pos);
            // Drop the chunk's map once its last block entity is gone.
            self.block_entities
                .remove_if(&chunk_pos, |_, entities| entities.is_empty());
        }
    }

    fn migrate_pending_block_entities(&self, chunk_pos: Vector2<i32>) {
        let positions: Vec<BlockPos> = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        for pos in positions {
            let live = self
                .block_entities
                .get(&chunk_pos)
                .and_then(|entities| entities.get(&pos).cloned());
            let Some(entity) = live.or_else(|| {
                let entity = self.get_block_entity(&pos)?;
                if let Some(brush) = entity.as_any().downcast_ref::<BrushableBlockBlockEntity>()
                    && brush.progress().hits > 0
                {
                    self.schedule_block_tick(self.get_block(&pos), pos, 2, TickPriority::Normal);
                }
                self.update_block_entity(&entity);
                Some(entity)
            }) else {
                continue;
            };
            if let Some(command) = entity.as_any().downcast_ref::<CommandBlockEntity>() {
                CommandBlock::restore_scheduled_tick(self, command);
            }
        }
    }

    /// Saves timers and command results without publishing an actor update.
    pub(crate) fn persist_command_block_timers(&self, command: &CommandBlockEntity) -> bool {
        let pos = command.position;
        let chunk_pos = pos.chunk_position();
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(saved) = pending.get_mut(&pos) else {
                    return false;
                };
                let Some(entities) = self.block_entities.get(&chunk_pos) else {
                    return false;
                };
                let current = entities
                    .get(&pos)
                    .and_then(|entity| entity.as_any().downcast_ref::<CommandBlockEntity>());
                if !current.is_some_and(|current| std::ptr::eq(current, command)) {
                    return false;
                }
                command.write_timers(saved);
                let powered = command.powered.load(Relaxed);
                if saved.get_bool("powered") != Some(powered) {
                    saved.put_bool("powered", powered);
                }
                let condition_met = command.condition_met.load(Relaxed);
                if saved.get_bool("conditionMet") != Some(condition_met) {
                    saved.put_bool("conditionMet", condition_met);
                }
                let success = command.success_count.load(Relaxed).cast_signed();
                if saved.get_int("SuccessCount") != Some(success) {
                    saved.put_int("SuccessCount", success);
                }
                chunk.mark_dirty(true);
                true
            })
            .unwrap_or(false)
    }

    pub fn update_block_entity(&self, block_entity: &Arc<dyn BlockEntity>) {
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();

        if let Some(nbt) = block_entity.chunk_data_nbt() {
            let bytes = sculith_nbt::Nbt::from(nbt.clone()).write_unnamed();
            // The client sees a preview. Loot, claims, timers and participants stay on disk.
            let mut full_nbt = if block_entity.as_any().is::<BrushableBlockBlockEntity>()
                || block_entity.as_any().is::<TrialSpawnerBlockEntity>()
                || block_entity.as_any().is::<VaultBlockEntity>()
            {
                self.block_entity_save_data(block_entity.as_ref())
            } else {
                nbt
            };
            full_nbt.put_string("id", block_entity.resource_location().to_string());
            full_nbt.put_int("x", block_pos.0.x);
            full_nbt.put_int("y", block_pos.0.y);
            full_nbt.put_int("z", block_pos.0.z);
            if let Some(command) = block_entity.as_any().downcast_ref::<CommandBlockEntity>() {
                command.write_timers(&mut full_nbt);
            }
            self.add_block_entity_nbt(block_pos, &full_nbt);
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_pos,
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        } else {
            self.level.read_chunk_sync(&chunk_pos, |chunk| {
                chunk.edit_block_actors(|_| true);
            });
        }

        let state = self.get_block_state(&block_pos);
        let name = block_entity.get_custom_name().map(TextComponent::get_text);
        if let Some(data) = bedrock_chest_block_actor(state.id, block_pos, name.as_deref())
            .or_else(|| block_entity.bedrock_block_actor_data(state.id))
        {
            self.broadcast_to_chunk_bedrock(chunk_pos, &CBlockActorData::new(block_pos, data));
        }
    }

    #[must_use]
    pub fn intersects_aabb_with_hit(
        from: Vector3<f64>,
        to: Vector3<f64>,
        min: Vector3<f64>,
        max: Vector3<f64>,
    ) -> Option<(f64, BlockDirection, Vector3<f64>)> {
        let dir = to.sub(&from);
        let mut tmin: f64 = 0.0;
        let mut tmax: f64 = 1.0;

        let mut hit_axis = None;
        let mut hit_is_min = false;

        macro_rules! check_axis {
            ($axis:ident, $dir_axis:ident, $min_axis:ident, $max_axis:ident) => {{
                if dir.$dir_axis.abs() < 1e-8 {
                    if from.$dir_axis < min.$min_axis || from.$dir_axis > max.$max_axis {
                        return None;
                    }
                } else {
                    let inv_d = 1.0 / dir.$dir_axis;
                    let t_near = (min.$min_axis - from.$dir_axis) * inv_d;
                    let t_far = (max.$max_axis - from.$dir_axis) * inv_d;

                    let (t_entry, t_exit, is_min_face) = if inv_d >= 0.0 {
                        (t_near, t_far, true)
                    } else {
                        (t_far, t_near, false)
                    };

                    if t_entry > tmin {
                        tmin = t_entry;
                        hit_axis = Some(stringify!($axis));
                        hit_is_min = is_min_face;
                    }
                    tmax = tmax.min(t_exit);
                    if tmax < tmin {
                        return None;
                    }
                }
            }};
        }

        check_axis!(x, x, x, x);
        check_axis!(y, y, y, y);
        check_axis!(z, z, z, z);

        if tmax < 0.0 || tmin > 1.0 {
            return None;
        }

        let direction = match (hit_axis, hit_is_min) {
            (Some("x"), true) => BlockDirection::West,
            (Some("x"), false) => BlockDirection::East,
            (Some("y"), true) => BlockDirection::Down,
            (Some("y"), false) => BlockDirection::Up,
            (Some("z"), true) => BlockDirection::North,
            (Some("z"), false) => BlockDirection::South,
            _ => {
                if dir.y < 0.0 {
                    BlockDirection::Up
                } else if dir.y > 0.0 {
                    BlockDirection::Down
                } else {
                    BlockDirection::North
                }
            }
        };

        let t_hit = tmin.max(0.0);
        let hit_pos = from + dir * t_hit;
        Some((t_hit, direction, hit_pos))
    }

    /// Clips the segment against the outline shapes of `state`. A shapeless block,
    /// air above all, cannot be hit.
    fn clip_outline_shapes(
        state: &BlockState,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        let mut closest_hit: Option<(f64, BlockDirection, Vector3<f64>)> = None;

        for shape in state.get_block_outline_shapes_at(block_pos) {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            if let Some((t, dir, hit_pos)) =
                Self::intersects_aabb_with_hit(from, to, world_min, world_max)
                && closest_hit
                    .as_ref()
                    .is_none_or(|(closest_t, _, _)| t < *closest_t)
            {
                closest_hit = Some((t, dir, hit_pos));
            }
        }

        closest_hit.map(|(_, dir, hit_pos)| (dir, hit_pos))
    }

    pub fn ray_outline_check_detailed(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        Self::clip_outline_shapes(self.get_block_state(block_pos), block_pos, from, to)
    }

    fn ray_outline_check(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> (bool, Option<BlockDirection>) {
        if let Some((dir, _)) = self.ray_outline_check_detailed(block_pos, from, to) {
            (true, Some(dir))
        } else {
            let state = self.get_block_state(block_pos);
            if state.outline_shapes.is_empty() {
                (true, None)
            } else {
                (false, None)
            }
        }
    }

    /// Traces a ray through the world, testing blocks and fluids according to `context`.
    /// Vanilla: `BlockGetter.clip(ClipContext)`.
    pub fn clip(
        &self,
        context: &sculith_world::clip::ClipContext,
    ) -> sculith_world::clip::BlockHitResult {
        sculith_world::clip::clip(self, context)
    }

    /// Like [`Self::clip`], but a ray leaving the world border stops at it. The flag says whether
    /// the hit is the border rather than a block.
    pub fn clip_including_border(
        &self,
        context: &sculith_world::clip::ClipContext,
    ) -> (sculith_world::clip::BlockHitResult, bool) {
        let hit = self.clip(context);
        let Ok(border) = self.worldborder.lock() else {
            return (hit, false);
        };
        let from = context.from;
        if !border.is_within_bounds(from.x, from.z, 0.0)
            || border.is_within_bounds(hit.location.x, hit.location.z, 0.0)
        {
            return (hit, false);
        }
        let delta = hit.location - from;
        let location = border.clamp_to_bounds(hit.location);
        let border_hit = sculith_world::clip::BlockHitResult::hit(
            location,
            BlockDirection::get_nearest(delta.x, delta.y, delta.z),
            BlockPos::floored(location.x, location.y, location.z),
            false,
        );
        (border_hit, true)
    }

    pub fn ray_trace_block(
        &self,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        include_fluids: bool,
    ) -> Option<(BlockPos, BlockDirection, Vector3<f64>)> {
        let fluid = if include_fluids {
            sculith_world::clip::ClipFluid::Any
        } else {
            sculith_world::clip::ClipFluid::None
        };
        let hit = self.clip(&sculith_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            sculith_world::clip::ClipBlock::Outline,
            fluid,
        ));
        if hit.is_miss {
            None
        } else {
            Some((hit.block_pos, hit.direction, hit.location))
        }
    }

    pub fn ray_trace_entities(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Vec<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        if start == end {
            return Vec::new();
        }

        let min_x = start.x.min(end.x) - 1.0;
        let max_x = start.x.max(end.x) + 1.0;
        let min_y = start.y.min(end.y) - 1.0;
        let max_y = start.y.max(end.y) + 1.0;
        let min_z = start.z.min(end.z) - 1.0;
        let max_z = start.z.max(end.z) + 1.0;
        let ray_box = BoundingBox::new(
            Vector3::new(min_x, min_y, min_z),
            Vector3::new(max_x, max_y, max_z),
        );

        let mut hits = Vec::new();

        for entity in self.entity_index.query(self.entities.load_full(), ray_box) {
            let bb = entity.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((entity, hit_pos, distance, t));
            }
        }

        for player in self
            .entity_index
            .query_players(self.players.load_full(), ray_box)
        {
            let bb = player.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((player as Arc<dyn EntityBase>, hit_pos, distance, t));
            }
        }

        hits.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
        hits.into_iter()
            .map(|(ent, hit_pos, dist, _)| (ent, hit_pos, dist))
            .collect()
    }

    /// Returns the closest entity the segment from `start` to `end` hits, or
    /// `None`. Convenience wrapper over [`Self::ray_trace_entities`].
    pub fn ray_trace_entity(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Option<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        self.ray_trace_entities(start, end).into_iter().next()
    }

    /// Traces the block grid from `start_pos` to `end_pos` (vanilla
    /// `Block.clip` semantics) and returns the first block the ray actually
    /// passes through whose outline collides and whose `hit_check` returns
    /// true, together with the direction reported for that hit. The start
    /// block is tested like any other; since the ray begins inside it, the
    /// reported direction there is a fallback rather than a true entry face.
    /// Returns `None` when nothing is hit or the ray starts and ends in the
    /// same block.
    pub fn raycast(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
    ) -> Option<(BlockPos, BlockDirection)> {
        if start_pos == end_pos {
            return None;
        }

        let adjust = -1.0e-7f64;
        let to = end_pos.lerp(&start_pos, adjust);
        let from = start_pos.lerp(&end_pos, adjust);

        let mut block = BlockPos::floored(from.x, from.y, from.z);

        if hit_check(&block, self) {
            let (collision, direction) = self.ray_outline_check(&block, from, to);
            if let Some(dir) = direction
                && collision
            {
                return Some((block, dir));
            }
        }

        let difference = to.sub(&from);

        let step = difference.sign();

        let delta = Vector3::new(
            if step.x == 0 {
                f64::MAX
            } else {
                (f64::from(step.x)) / difference.x
            },
            if step.y == 0 {
                f64::MAX
            } else {
                (f64::from(step.y)) / difference.y
            },
            if step.z == 0 {
                f64::MAX
            } else {
                (f64::from(step.z)) / difference.z
            },
        );

        let mut next = Vector3::new(
            delta.x
                * (if step.x > 0 {
                    1.0 - (from.x - from.x.floor())
                } else {
                    from.x - from.x.floor()
                }),
            delta.y
                * (if step.y > 0 {
                    1.0 - (from.y - from.y.floor())
                } else {
                    from.y - from.y.floor()
                }),
            delta.z
                * (if step.z > 0 {
                    1.0 - (from.z - from.z.floor())
                } else {
                    from.z - from.z.floor()
                }),
        );

        while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
            let block_direction = match (next.x, next.y, next.z) {
                (x, y, z) if x < y && x < z => {
                    block.0.x += step.x;
                    next.x += delta.x;
                    if step.x > 0 {
                        BlockDirection::West
                    } else {
                        BlockDirection::East
                    }
                }
                (_, y, z) if y < z => {
                    block.0.y += step.y;
                    next.y += delta.y;
                    if step.y > 0 {
                        BlockDirection::Down
                    } else {
                        BlockDirection::Up
                    }
                }
                _ => {
                    block.0.z += step.z;
                    next.z += delta.z;
                    if step.z > 0 {
                        BlockDirection::North
                    } else {
                        BlockDirection::South
                    }
                }
            };

            if hit_check(&block, self) {
                let (collision, direction) = self.ray_outline_check(&block, from, to);
                if collision {
                    if let Some(dir) = direction {
                        return Some((block, dir));
                    }
                    return Some((block, block_direction));
                }
            }
        }

        None
    }

    /// Broadcasts a packet to all players who currently have the target chunk loaded.
    pub fn broadcast_to_chunk<P: ClientPacket>(&self, chunk_pos: Vector2<i32>, packet: &P) {
        let players = self.players.load();

        let recipients = players.iter().filter_map(|player| {
            let client = player.client.java()?;
            player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                .then_some(client)
        });

        Self::broadcast_java_clients_with_server(packet, recipients, Some(&self.server));
    }

    pub fn broadcast_to_chunk_bedrock<P: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        packet: &P,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter_map(|player| {
            if player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
            {
                return Some(client);
            }
            None
        });
        Self::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn broadcast_to_chunk_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.broadcast_to_chunk_filtered_editioned(chunk_pos, je_packet, be_packet, |_| true);
    }

    fn broadcast_to_chunk_filtered_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        je_packet: &J,
        be_packet: &B,
        filter: impl Fn(&Player) -> bool,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        let recipients = players.iter().filter(|p| {
            filter(p)
                && p.watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to chunk watchers, excluding specific players.
    pub fn broadcast_to_chunk_except<P: ClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        packet: &P,
    ) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn broadcast_to_chunk_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    pub fn emit_game_event(&self, event_key: impl Into<String>, position: Vector3<f64>) {
        self.emit_game_event_with_context(
            event_key,
            position,
            &game_event::GameEventContext {
                source_entity: None,
            },
        );
    }

    pub fn emit_game_event_with_context(
        &self,
        event_key: impl Into<String>,
        position: Vector3<f64>,
        context: &game_event::GameEventContext<'_>,
    ) {
        let mut event = GenericGameEvent::new(event_key.into(), position);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
        self.post_plugin_game_event(&event, context);
    }

    /// Keep native events typed unless a plugin needs the editable key and position.
    pub(crate) fn emit_known_game_event_with_context(
        &self,
        kind: sculith_data::game_event::GameEvent,
        position: Vector3<f64>,
        context: &game_event::GameEventContext<'_>,
    ) {
        let event = self.server.upgrade().and_then(|server| {
            server.plugin_manager.fire_blocking_lazy(&server, || {
                GenericGameEvent::new(kind.name().into(), position)
            })
        });
        let Some(event) = event else {
            self.post_game_event(kind, position, context);
            return;
        };
        self.post_plugin_game_event(&event, context);
    }

    fn post_plugin_game_event(
        &self,
        event: &GenericGameEvent,
        context: &game_event::GameEventContext<'_>,
    ) {
        if event.cancelled {
            return;
        }
        if let Some(kind) = sculith_data::game_event::GameEvent::from_name(&event.event_key) {
            self.post_game_event(kind, event.position, context);
        }
    }

    pub async fn unload(self: &Arc<Self>) {
        let mut event =
            crate::plugin::api::events::world::world_load::WorldUnloadEvent::new(self.clone());
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut event).await;
        }
    }

    pub async fn save(&self) -> Result<(), String> {
        self.save_after_checkpoint(FxHashSet::default()).await
    }

    pub(crate) async fn save_after_checkpoint(
        &self,
        checkpoint_chunks: FxHashSet<Vector2<i32>>,
    ) -> Result<(), String> {
        let writer = self.custom_data_file.lock_files().await;
        if !self.is_open() {
            return Err(format!("World '{}' is closed", self.get_world_name()));
        }
        let snapshot = self.entity_chunk_changes.snapshot.write().await;
        self.save_entity_snapshot()
            .await
            .map_err(|error| format!("Failed to save entities: {error}"))?;

        let chunks = self
            .block_entities
            .filter_map(|pos, _| (!checkpoint_chunks.contains(pos)).then_some(*pos));
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }

        let portal_result = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_all()
            .map_err(|err| format!("Failed to save portal POI: {err}"));

        let (writer, custom_data_result) = self
            .custom_data_file
            .save(&self.custom_data, writer)
            .await?;
        let ticking_areas_result = self.save_ticking_areas().await;

        let save = {
            let time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.level
                .queue_region_save(checkpoint_chunks, Some(WorldClockSnapshot::from(&*time)))
        };
        let regions_result = save.await;
        drop(snapshot);
        let dimension_result = if regions_result.is_ok() {
            self.save_dimension_state(writer).await.map(drop)
        } else {
            Ok(())
        };
        portal_result
            .and(custom_data_result)
            .and(ticking_areas_result)
            .and(regions_result)
            .and(dimension_result)?;

        let mut save_event = crate::plugin::api::events::world::world_save::WorldSaveEvent::new(
            format!("{:?}", self.dimension),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, &mut save_event).await;
        }
        Ok(())
    }

    // A shutdown or explicit unload may be the only save since the last
    // chest was opened. Flush world-owned data under the same ordered writer.
    async fn save_final_dimension_state(&self, writer: OwnedMutexGuard<()>) -> Result<(), String> {
        let ticking = self.save_ticking_areas().await;
        let (writer, custom) = self
            .custom_data_file
            .save(&self.custom_data, writer)
            .await?;
        let state = self.save_dimension_state(writer).await.map(drop);
        ticking.and(custom).and(state)
    }

    async fn save_dimension_state(
        &self,
        writer: OwnedMutexGuard<()>,
    ) -> Result<OwnedMutexGuard<()>, String> {
        let board = self
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fight = self.dragon_fight.as_ref().map(|state| {
            let state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            dragon_fight::Snapshot::from(&*state)
        });
        let raids = raid::Snapshot::capture(self);
        let folder = self.level.level_folder.dim_folder.clone();
        tokio::task::spawn_blocking(move || {
            // Keep dimension files ordered even when the caller drops the save future.
            let board = scoreboard::persistence::write(&folder, &board)
                .map_err(|err| format!("Failed to save scoreboard in {}: {err}", folder.display()));
            let raids = raids
                .and_then(|saved| saved.map_or(Ok(()), |state| state.write(&folder)))
                .map_err(|err| format!("Failed to save raids in {}: {err}", folder.display()));
            if let Some(state) = fight {
                state.write(&folder).map_err(|err| {
                    format!(
                        "Failed to save End dragon fight in {}: {err}",
                        folder.display()
                    )
                })?;
            }
            board?;
            raids?;
            Ok(writer)
        })
        .await
        .map_err(|err| format!("Dimension save task failed: {err}"))?
    }

    fn queue_world_metadata_autosave(self: &Arc<Self>) {
        let (Some(server), Some(writer)) = (
            self.server.upgrade(),
            self.custom_data_file.try_lock_files(),
        ) else {
            return;
        };
        let world = self.clone();
        let autosave = server.clone();
        server.spawn_task(async move {
            if !world.is_open() || !world.level.save_enabled.load(Relaxed) {
                return;
            }
            if let Err(err) = autosave.autosave_world_info(&world).await {
                error!(%err, world = %world.level.level_folder.root_folder.display(), "Failed to autosave world metadata");
            }
            if let Err(err) = world.save_ticking_areas().await {
                error!(%err, world = %world.level.level_folder.root_folder.display(), "Failed to autosave ticking areas");
            }
            if let Err(err) = world.save_dimension_state(writer).await {
                error!(%err, dimension = world.dimension.minecraft_name, "Failed to autosave dimension state");
            }
        });
    }

    /// Called at the tick boundary while the region writer is paused.
    pub(crate) fn capture_storage_chunks(&self) -> Vec<(Vector2<i32>, bytes::Bytes)> {
        self.block_entities
            .keys()
            .into_iter()
            .filter_map(|pos| {
                let chunk = self.level.loaded_chunks.get(&pos)?.value().clone();
                Some((pos, self.capture_storage_chunk(&chunk)))
            })
            .collect()
    }

    pub(crate) fn capture_storage_chunk(&self, chunk: &ChunkData) -> bytes::Bytes {
        self.save_block_entities(Vector2::new(chunk.x, chunk.z));
        chunk.internal_to_pump_bytes()
    }

    /// Captures live chunks, including those whose last actor was removed.
    pub(crate) fn try_capture_storage_entities(
        &self,
    ) -> Option<Vec<(Vector2<i32>, EntityChunkImage)>> {
        let _snapshot = self.entity_chunk_changes.snapshot.try_read().ok()?;
        let mut grouped = entity_save_records(self, &self.entities.load());
        let mut images: Vec<_> = self
            .level
            .entity_chunks_for_checkpoint()
            .into_iter()
            .map(|(pos, chunk)| {
                let live = chunk.live.load(Relaxed);
                let records = grouped.remove(&pos).unwrap_or_default();
                let mut previous = {
                    let data = chunk
                        .data
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if live {
                        self.server.upgrade().map_or_else(Vec::new, |server| {
                            data.iter()
                                .filter(|entry| !self.can_restore_actor(&server, entry))
                                .cloned()
                                .collect()
                        })
                    } else {
                        data.clone()
                    }
                };
                let records = if previous.is_empty() {
                    records
                } else {
                    ChunkEntityData::merge_records(&mut previous, false, records);
                    previous
                };
                (
                    pos,
                    EntityChunkImage {
                        replace: true,
                        records,
                        ..EntityChunkImage::default()
                    },
                )
            })
            .collect();
        images.extend(grouped.into_iter().map(|(pos, records)| {
            // A destination that never went live can still hold unloaded actors on disk.
            (
                pos,
                EntityChunkImage {
                    replace: false,
                    records,
                    ..EntityChunkImage::default()
                },
            )
        }));
        Some(images)
    }

    pub(crate) fn entity_storage_path(&self) -> Option<&Path> {
        let folder = &self.level.level_folder;
        folder.dim_folder.strip_prefix(&folder.root_folder).ok()
    }

    pub(crate) fn try_entity_snapshot(&self) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        self.entity_chunk_changes.snapshot.try_read().ok()
    }

    /// Records the edited container in the chunk that owned it when the transfer started.
    pub(crate) fn record_storage_transfer(&self, chunk: &ChunkData, entity: &dyn BlockEntity) {
        let nbt = self.block_entity_save_data(entity);
        let pos = entity.get_position();
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pos, nbt);
        chunk.mark_dirty(true);
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: sculith_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                sculith_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            sculith_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<sculith_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(sculith_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                sculith_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }

    pub fn set_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        value: sculith_nbt::tag::NbtTag,
    ) {
        let mut entry = self.custom_block_entity_data.entry(*pos).or_default();
        let mut namespace_data = entry
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                sculith_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        entry.child_tags.insert(
            namespace.into(),
            sculith_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
    ) -> Option<sculith_nbt::tag::NbtTag> {
        self.custom_block_entity_data
            .get(pos)?
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) {
        if let Some(mut entry) = self.custom_block_entity_data.get_mut(pos) {
            let Some(sculith_nbt::tag::NbtTag::Compound(mut namespace_data)) =
                entry.child_tags.remove(namespace)
            else {
                return;
            };

            namespace_data.child_tags.remove(key);
            if !namespace_data.is_empty() {
                entry.child_tags.insert(
                    namespace.into(),
                    sculith_nbt::tag::NbtTag::Compound(namespace_data),
                );
            }
        }
    }

    pub fn has_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) -> bool {
        self.get_block_entity_custom_data(pos, namespace, key)
            .is_some()
    }

    pub fn populate_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut populate_event =
            crate::plugin::api::events::world::chunk_populate::ChunkPopulateEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut populate_event);
        }
    }

    pub fn unload_chunk(&self, chunk_pos: Vector2<i32>) {
        let mut unload_event =
            crate::plugin::api::events::world::chunk_unload::ChunkUnloadEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    pub fn load_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut load_event =
            crate::plugin::api::events::world::entities_load::EntitiesLoadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut load_event);
        }
    }

    pub fn unload_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let mut unload_event =
            crate::plugin::api::events::world::entities_unload::EntitiesUnloadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut unload_event);
        }
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<crate::world::loot::LootTableHandle> {
        self.server.upgrade().map_or_else(
            || {
                let full_key = if key.contains(':') {
                    key.to_string()
                } else {
                    format!("minecraft:{key}")
                };
                sculith_data::loot_table::get_loot_table(key)
                    .or_else(|| sculith_data::loot_table::get_loot_table(&full_key))
                    .map(crate::world::loot::LootTableHandle::Static)
            },
            |server| server.datapack_manager.get_loot_table(key),
        )
    }

    pub fn generate_loot(&self, loot_table: String) {
        let mut loot_event =
            crate::plugin::api::events::world::loot_generate::LootGenerateEvent::new(loot_table);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut loot_event);
        }
    }

    pub fn skip_time(&self, skip_amount: i64) {
        let mut time_event =
            crate::plugin::api::events::world::time_skip::TimeSkipEvent::new(skip_amount);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut time_event);
        }
    }

    pub fn trigger_raid(&self, pos: BlockPos) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_trigger::RaidTriggerEvent::new(pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn spawn_raid_wave(&self, wave: u32, pos: BlockPos) {
        let mut wave_event =
            crate::plugin::api::events::raid::raid_spawn_wave::RaidSpawnWaveEvent::new(wave, pos);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut wave_event);
        }
    }

    pub fn finish_raid(&self, victory: bool) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_finish::RaidFinishEvent::new(victory);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn stop_raid(&self, reason: String) {
        let mut raid_event =
            crate::plugin::api::events::raid::raid_stop::RaidStopEvent::new(reason);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire_blocking(&server, &mut raid_event);
        }
    }

    pub fn async_structure_generate(
        &self,
        world_name: String,
        structure_name: String,
        pos: BlockPos,
    ) {
        let mut event = crate::plugin::api::events::world::async_structure_generate::AsyncStructureGenerateEvent::new(
            world_name,
            structure_name,
            pos,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }

    pub fn async_structure_spawn(&self, world_name: String, structure_name: String, pos: BlockPos) {
        let mut event =
            crate::plugin::api::events::world::async_structure_spawn::AsyncStructureSpawnEvent::new(
                world_name,
                structure_name,
                pos,
            );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, &mut event);
        }
    }
}

impl BlockAccessor for World {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }
    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state_id_if_loaded(position)
            .map_or(Block::AIR.default_state, BlockState::from_id)
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self
            .get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id);
        BlockState::from_id_with_block(id)
    }
}

fn bedrock_block_breaking_rate(speed: f32) -> i32 {
    (speed.clamp(0.0, 1.0) * f32::from(u16::MAX)) as i32
}

/// Fixed radius-8 spawning footprint around every player that loads chunks,
/// independent of simulation distance.
fn natural_spawn_chunk_count(sorted_centers: &[Vector2<i32>]) -> i32 {
    debug_assert!(sorted_centers.is_sorted_by_key(|center| center.x));
    let radius = i32::from(natural_spawner::SPAWN_DISTANCE_CHUNK);
    let width = 2 * radius + 1;
    if sorted_centers.len() == 1 {
        return width * width;
    }

    // Each Z row sees equal-width intervals in increasing X order. The last
    // center on that row has the rightmost edge, so only the advance (at most
    // one full width) adds new chunks, even when several squares overlap.
    let mut last_x = FxHashMap::default();
    let mut count: i32 = 0;
    for center in sorted_centers {
        for dz in -radius..=radius {
            let row = i64::from(center.y) + i64::from(dz);
            let added = last_x.insert(row, center.x).map_or(width, |previous| {
                center.x.saturating_sub(previous).min(width)
            });
            count = count.saturating_add(added);
        }
    }
    count
}

#[derive(Default)]
struct NaturalSpawnChunkCache {
    player_chunks: Vec<Vector2<i32>>,
    count: i32,
}

impl NaturalSpawnChunkCache {
    fn count(&mut self, mut player_chunks: Vec<Vector2<i32>>) -> i32 {
        player_chunks.sort_unstable_by_key(|pos| (pos.x, pos.y));
        player_chunks.dedup();
        if self.player_chunks != player_chunks {
            self.count = natural_spawn_chunk_count(&player_chunks);
            self.player_chunks = player_chunks;
        }
        self.count
    }
}

/// Vanilla `ServerChunkCache.tickChunks` gates persistent categories on game
/// time, so daylight changes do not shift the 400-tick schedule.
fn spawn_persistent(world: &World) -> bool {
    world.get_world_age() % 400 == 0
}

fn spawn_list_for_tick(
    world: &World,
    spawn_state: &SpawnState,
    spawn_mobs: bool,
    spawn_enemies: bool,
) -> Vec<&'static MobCategory> {
    let spawn_passives = spawn_persistent(world) && spawn_mobs;
    let mut categories = natural_spawner::get_filtered_spawning_categories(
        spawn_state,
        spawn_mobs,
        spawn_enemies,
        spawn_passives,
    );
    if !categories.is_empty()
        && let Some(server) = world.server.upgrade()
    {
        categories.retain(|category| natural_spawner::supports_spawns(&server.content, category));
    }
    categories
}

pub struct WorldPortal(pub Arc<World>);

// Pure Beauty :cap:
impl WorldPortalExt for WorldPortal {
    fn generation_seed(&self) -> u64 {
        self.0.level.seed.0
    }

    fn save_evicted_block_entities(&self, pos: Vector2<i32>, chunk: &ChunkData) {
        let Some((_, live)) = self.0.block_entities.remove(&pos) else {
            return;
        };
        // Detaching a whole chunk bypasses individual slot removals.
        let mut sensors = 0;
        let saved: Vec<_> = live
            .into_iter()
            .map(|(pos, entity)| {
                sensors += usize::from(sensor_listener(entity.as_ref()).is_some());
                (pos, self.0.block_entity_save_data(entity.as_ref()))
            })
            .collect();
        if sensors != 0 {
            self.0
                .live_sensor_count
                .fetch_sub(sensors, Ordering::Release);
        }
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(saved);
        chunk.mark_dirty(true);
    }

    fn can_place_at(
        &self,
        block: &sculith_data::Block,
        state: &BlockState,
        block_accessor: &dyn BlockAccessor,
        block_pos: &BlockPos,
    ) -> bool {
        self.0.block_registry.can_place_at(
            None,
            None,
            block_accessor,
            None,
            block,
            state,
            block_pos,
            None,
            None,
        )
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        self.0.block_registry.mirror(block, state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        self.0.block_registry.rotate(block, state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        cache: &mut dyn GenerationCache,
        biome: &'static Biome,
        chunk_x: i32,
        chunk_z: i32,
    ) {
        natural_spawner::spawn_mobs_for_chunk_generation(&self.0, cache, biome, chunk_x, chunk_z);
    }

    fn spawn_structure_entities(&self, entities: Vec<(NbtCompound, &'static Biome)>) {
        for (mut nbt, biome) in entities {
            nbt.child_tags.remove("UUID");
            if matches!(
                nbt.get_string("id"),
                Some(
                    "minecraft:item_frame"
                        | "minecraft:glow_item_frame"
                        | "item_frame"
                        | "glow_item_frame"
                )
            ) {
                structure_frames::spawn(&self.0, nbt);
                continue;
            }
            if let Some(entity) = load_static_entity_from_nbt(&nbt, Vector3::default(), &self.0) {
                if let Some(mob) = entity.get_mob() {
                    mob.finalize_spawn_in_biome(biome);
                }
                // Template actors are distinct from natural structure-area spawns.
                crate::entity::mob::spawn::EntitySpawnReason::Structure
                    .record_origin(entity.as_ref());
                self.0.spawn_entity(entity);
            }
        }
    }
}

struct CubicCurve {
    a: f32,
    b: f32,
    c: f32,
}

impl CubicCurve {
    fn new(v1: f32, v2: f32) -> Self {
        Self {
            a: 3.0 * v1 - 3.0 * v2 + 1.0,
            b: -6.0 * v1 + 3.0 * v2,
            c: 3.0 * v1,
        }
    }

    fn sample(&self, t: f32) -> f32 {
        ((self.a * t + self.b) * t + self.c) * t
    }

    fn sample_gradient(&self, t: f32) -> f32 {
        (3.0 * self.a * t + 2.0 * self.b) * t + self.c
    }
}

/// Calculates the celestial (sun) angle fraction in `[0.0, 1.0]`.
/// Matches vanilla 26.2 `EnvironmentAttributes.SUN_ANGLE` easing with `symmetricCubicBezier(0.362, 0.241)`.
#[must_use]
pub fn calculate_celestial_angle(time_of_day: i64) -> f32 {
    let ticks = time_of_day.rem_euclid(24000);
    let alpha = if ticks < 6000 {
        (ticks + 18000) as f32 / 24000.0
    } else {
        (ticks - 6000) as f32 / 24000.0
    };

    let x_curve = CubicCurve::new(0.362, 0.638);
    let y_curve = CubicCurve::new(0.241, 0.759);

    let mut t = alpha;
    let mut solved = false;
    for _ in 0..4 {
        let error = x_curve.sample(t) - alpha;
        if error.abs() < 1e-5 {
            solved = true;
            break;
        }
        let gradient = x_curve.sample_gradient(t);
        if gradient < 1e-5 {
            break;
        }
        t -= (error / gradient).clamp(-0.25, 0.25);
    }

    if !solved {
        let mut t0 = 0.0f32;
        let mut t1 = 1.0f32;
        for _ in 0..64 {
            if t0 >= t1 {
                break;
            }
            let error = x_curve.sample(t) - alpha;
            if error.abs() < 1e-5 {
                break;
            }
            if error < 0.0 {
                t0 = t;
            } else {
                t1 = t;
            }
            t = f32::midpoint(t1, t0);
        }
    }

    y_curve.sample(t)
}

fn entity_save_records(
    world: &World,
    entities: &[Arc<dyn EntityBase>],
) -> FxHashMap<Vector2<i32>, Vec<NbtCompound>> {
    let mut groups: FxHashMap<_, Vec<_>> = FxHashMap::default();
    let items: FxHashMap<_, _> = entities
        .iter()
        .filter_map(|actor| {
            actor
                .get_item_entity()
                .map(|item| (item.get_entity().entity_uuid, item))
        })
        .collect();
    let storage = world.entity_storage_path();
    for entity in entities {
        let base = entity.get_entity();
        if base.is_removed() || is_saved_as_passenger(entity.as_ref()) {
            continue;
        }
        let mut record = NbtCompound::new();
        entity.write_nbt(&mut record);
        // Movement can continue after serializing Pos. Use the chunk that will
        // own this record when it is read, even if the live actor has moved.
        let pos = Entity::saved_position(&record).map_or_else(
            || base.chunk_pos.load(),
            |position| BlockPos::floored_v(position).chunk_position(),
        );
        if let Some(storage) = storage
            && !items.is_empty()
        {
            crate::entity::item::storage::annotate_saved_item_records(
                &mut record,
                &items,
                storage,
                pos,
            );
        }
        groups.entry(pos).or_default().push(record);
    }
    groups
}

fn saving_vehicle(entity: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    entity
        .get_entity()
        .get_vehicle()
        .filter(|vehicle| vehicle.get_player().is_none() && !vehicle.get_entity().is_removed())
}

fn is_saved_as_passenger(entity: &dyn EntityBase) -> bool {
    saving_vehicle(entity).is_some()
}

fn saved_chunk_pos(entity: &dyn EntityBase) -> Vector2<i32> {
    saving_vehicle(entity).map_or_else(
        || entity.get_entity().chunk_pos.load(),
        |vehicle| saved_chunk_pos(vehicle.as_ref()),
    )
}

fn block_entity_nbt(block_entity: &dyn BlockEntity) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    block_entity.write_internal(&mut nbt);
    nbt
}

#[cfg(test)]
mod regional_block_tests;

#[cfg(test)]
mod regional_fluid_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, PoisonError};

    use sculith_data::{
        Block,
        block_properties::{ChestLikeProperties, ChestType, HorizontalFacing, WaterLikeProperties},
        fluid::Fluid,
    };
    use sculith_nbt::compound::NbtCompound;
    use sculith_util::math::position::BlockPos;
    use sculith_util::math::vector2::Vector2;
    use uuid::Uuid;

    use super::{
        ChunkEntityData, NaturalSpawnChunkCache, World, bedrock_block_breaking_rate,
        bedrock_chest_block_actor, natural_spawn_chunk_count, spawn_list_for_tick,
    };

    fn record(uuid: Option<Uuid>, id: &str) -> NbtCompound {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", id.to_string());
        if let Some(uuid) = uuid {
            nbt.put_uuid("UUID", uuid);
        }
        nbt
    }

    fn ids(data: &[NbtCompound]) -> Vec<&str> {
        data.iter()
            .filter_map(|record| record.get_string("id"))
            .collect()
    }

    #[tokio::test]
    async fn active_areas_follow_same_size_player_replacements() -> std::io::Result<()> {
        use crate::entity::EntityBase;
        use sculith_util::GameMode;

        let folder = tempfile::tempdir()?;
        let (server, world, [bedrock, java], client) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        world.level_info.rcu(|current| {
            let mut updated = (**current).clone();
            updated.game_rules.spectators_generate_chunks = false;
            updated
        });
        let check = |expected: &[(Uuid, Vector2<i32>)], centers: &[Vector2<i32>]| {
            world.update_active_chunks();
            {
                let tracker = world
                    .active_chunk_tracker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                assert_eq!(tracker.players.len(), expected.len());
                for (id, center) in expected {
                    assert_eq!(
                        tracker.players.get(id).map(|area| area.center),
                        Some(*center)
                    );
                }
            }
            let cache = world
                .natural_spawn_chunk_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert_eq!(cache.player_chunks, centers);
            assert_eq!(cache.count, natural_spawn_chunk_count(centers));
        };
        let first = bedrock.gameprofile.id;
        let next = java.gameprofile.id;
        let origin = Vector2::new(0, 0);
        let other = Vector2::new(-23, 19);
        bedrock.gamemode.store(GameMode::Survival);
        bedrock.get_entity().chunk_pos.store(origin);
        java.get_entity().chunk_pos.store(other);
        java.gamemode.store(GameMode::Spectator);
        check(&[(first, origin)], &[origin]);
        check(&[(first, origin)], &[origin]);
        bedrock.gamemode.store(GameMode::Spectator);
        java.gamemode.store(GameMode::Survival);
        check(&[(next, other)], &[other]);
        bedrock.gamemode.store(GameMode::Survival);
        check(&[(first, origin), (next, other)], &[other, origin]);
        java.get_entity().chunk_pos.store(origin);
        check(&[(first, origin), (next, origin)], &[origin]);
        world.players.store(Arc::default());
        check(&[], &[]);
        client.close().await;
        world.level.shutdown().await;
        server.stop();
        Ok(())
    }

    #[tokio::test]
    async fn a_world_step_keeps_the_same_snapshot_when_active_chunks_are_stable()
    -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let pos = Vector2::new(1, 0);
        world.set_force_loaded_chunks([pos], true);
        let read_active = || {
            world
                .active_chunks
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        let snapshot = read_active();
        assert!(snapshot.contains(&pos));
        world.update_active_chunks();
        assert!(Arc::ptr_eq(&snapshot, &read_active()));

        world.set_force_loaded_chunks([pos], false);
        assert!(!read_active().contains(&pos));
        assert!(snapshot.contains(&pos));
        Ok(())
    }

    #[test]
    fn merge_entity_records_replaces_everything_in_a_live_chunk() {
        let stale = Uuid::from_u128(1);
        let fresh = Uuid::from_u128(2);
        let mut data = vec![record(Some(stale), "minecraft:piglin")];

        ChunkEntityData::merge_records(
            &mut data,
            true,
            vec![record(Some(fresh), "minecraft:zombie")],
        );

        assert_eq!(ids(&data), ["minecraft:zombie"]);
        assert_eq!(data[0].get_uuid("UUID"), Some(fresh));
    }

    #[test]
    fn merge_entity_records_empties_a_live_chunk_with_no_entities_left() {
        let mut data = vec![
            record(Some(Uuid::from_u128(1)), "minecraft:piglin"),
            record(Some(Uuid::from_u128(2)), "minecraft:zombie"),
        ];

        ChunkEntityData::merge_records(&mut data, true, Vec::new());

        assert!(data.is_empty());
    }

    #[test]
    fn merge_entity_records_keeps_unspawned_records_of_a_dormant_chunk() {
        let dormant = Uuid::from_u128(1);
        let mut data = vec![record(Some(dormant), "minecraft:piglin")];

        ChunkEntityData::merge_records(
            &mut data,
            false,
            vec![record(Some(Uuid::from_u128(2)), "minecraft:zombie")],
        );

        assert_eq!(ids(&data), ["minecraft:piglin", "minecraft:zombie"]);
    }

    #[test]
    fn merge_entity_records_replaces_a_same_uuid_record_of_a_dormant_chunk() {
        let shared = Uuid::from_u128(1);
        let mut data = vec![
            record(Some(shared), "minecraft:piglin"),
            record(Some(Uuid::from_u128(2)), "minecraft:zombie"),
        ];

        ChunkEntityData::merge_records(
            &mut data,
            false,
            vec![record(Some(shared), "minecraft:hoglin")],
        );

        assert_eq!(ids(&data), ["minecraft:zombie", "minecraft:hoglin"]);
        assert_eq!(
            data.iter()
                .filter(|r| r.get_uuid("UUID") == Some(shared))
                .count(),
            1
        );
    }

    #[test]
    fn merge_entity_records_never_matches_a_record_without_a_uuid() {
        let mut data = vec![record(None, "minecraft:piglin")];

        ChunkEntityData::merge_records(&mut data, false, vec![record(None, "minecraft:zombie")]);

        assert_eq!(ids(&data), ["minecraft:piglin", "minecraft:zombie"]);
    }

    #[test]
    fn merge_entity_records_is_idempotent_on_a_dormant_chunk() {
        let uuid = Uuid::from_u128(1);
        let mut data = Vec::new();

        for _ in 0..3 {
            ChunkEntityData::merge_records(
                &mut data,
                false,
                vec![record(Some(uuid), "minecraft:piglin")],
            );
        }

        assert_eq!(ids(&data), ["minecraft:piglin"]);
    }

    #[test]
    fn liquid_block_states_preserve_source_flow_and_falling_depths() {
        // Liquid block level and fluid amount are different: all falling levels
        // resolve to amount 8, rather than wrapping through the fluid state array.
        let amounts = [8, 7, 6, 5, 4, 3, 2, 1, 8, 8, 8, 8, 8, 8, 8, 8];
        for (block, expected_fluid) in [
            (&Block::WATER, &Fluid::FLOWING_WATER),
            (&Block::LAVA, &Fluid::FLOWING_LAVA),
        ] {
            for (level, amount) in amounts.into_iter().enumerate() {
                let id = WaterLikeProperties { level: level as u8 }.to_state_id(block);
                let (fluid, state) = World::fluid_state_from_block_state(id);
                assert_eq!(fluid.id, expected_fluid.id);
                assert_eq!(state.level, amount);
                assert!((state.height - f32::from(amount) / 9.0).abs() < f32::EPSILON);
                assert_eq!(state.is_source, level == 0);
                assert_eq!(state.is_still, level == 0);
                assert_eq!(state.falling, level >= 8);
                assert!(!state.is_empty);
                assert_eq!(
                    state.block_state_id,
                    WaterLikeProperties {
                        level: level.min(8) as u8
                    }
                    .to_state_id(block)
                );
            }
        }
    }

    #[test]
    fn aquatic_and_waterlogged_blocks_contain_source_water() {
        let wet_stairs = Block::OAK_STAIRS
            .set_waterlogged(Block::OAK_STAIRS.default_state.id, true)
            .unwrap();
        for id in [
            Block::KELP.default_state.id,
            Block::KELP_PLANT.default_state.id,
            Block::SEAGRASS.default_state.id,
            Block::TALL_SEAGRASS.default_state.id,
            Block::BUBBLE_COLUMN.default_state.id,
            wet_stairs,
        ] {
            assert_eq!(
                World::replacement_after_break(id),
                Block::WATER.default_state.id
            );
            let (fluid, state) = World::fluid_state_from_block_state(id);
            assert!(fluid.matches_type(&Fluid::WATER));
            assert!(state.is_source && state.is_still && !state.is_empty && !state.falling);
            assert_eq!(state.level, 8);
            assert!((state.height - 8.0 / 9.0).abs() < f32::EPSILON);
        }

        for id in [
            Block::WATER.default_state.id,
            WaterLikeProperties { level: 3 }.to_state_id(&Block::WATER),
            Block::LAVA.default_state.id,
            Block::OAK_STAIRS.default_state.id,
            Block::COPPER_CHEST.default_state.id,
        ] {
            assert_eq!(
                World::replacement_after_break(id),
                Block::AIR.default_state.id
            );
        }
        for block in [&Block::AIR, &Block::OAK_STAIRS, &Block::WATER_CAULDRON] {
            let (fluid, state) = World::fluid_state_from_block_state(block.default_state.id);
            assert_eq!(fluid.id, Fluid::EMPTY.id);
            assert!(state.is_empty);
            assert_eq!(state.height, 0.0);
        }
    }

    #[test]
    fn a_shapeless_block_never_stops_a_ray() {
        // The ray always starts inside a block, usually air, and that block must not
        // count as a hit or every raycast would stop where it began.
        let pos = BlockPos::new(10, 64, 10);
        let from = sculith_util::math::vector3::Vector3::new(10.5, 64.5, 10.5);
        let to = sculith_util::math::vector3::Vector3::new(20.5, 64.5, 10.5);

        assert!(
            super::World::clip_outline_shapes(Block::AIR.default_state, &pos, from, to).is_none()
        );
        assert!(
            super::World::clip_outline_shapes(Block::STONE.default_state, &pos, from, to).is_some()
        );
    }

    #[test]
    fn bedrock_block_breaking_rate_uses_progress_per_tick() {
        assert_eq!(bedrock_block_breaking_rate(0.0), 0);
        assert_eq!(bedrock_block_breaking_rate(1.0 / 30.0), 2_184);
        assert_eq!(bedrock_block_breaking_rate(1.0), 65_535);
    }

    #[test]
    fn bedrock_double_chest_block_actor_identifies_pair_and_lead() {
        let position = BlockPos::new(5, 64, 7);
        let properties = ChestLikeProperties {
            facing: HorizontalFacing::North,
            r#type: ChestType::Right,
            waterlogged: false,
        };
        let actor = bedrock_chest_block_actor(
            properties.to_state_id(&Block::CHEST),
            position,
            Some("Guild reserves"),
        )
        .unwrap();

        assert_eq!(actor.get_int("pairx"), Some(4));
        assert_eq!(actor.get_int("pairz"), Some(7));
        assert_eq!(actor.get_bool("pairlead"), Some(true));
        assert_eq!(actor.get_string("CustomName"), Some("Guild reserves"));
    }

    #[test]
    fn game_rules_registry() {
        use sculith_data::game_rules::{GameRule, GameRuleRegistry, GameRuleValue};

        let mut registry = GameRuleRegistry::default();
        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(!v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get_mut(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => *v = true,
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::KeepInventory) {
            GameRuleValue::Bool(v) => assert!(v),
            GameRuleValue::Int(_) => panic!("expected bool"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 3),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get_mut(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => *v = 20,
            GameRuleValue::Bool(_) => panic!("expected int"),
        }

        match registry.get(&GameRule::RandomTickSpeed) {
            GameRuleValue::Int(v) => assert_eq!(*v, 20),
            GameRuleValue::Bool(_) => panic!("expected int"),
        }
    }

    #[tokio::test]
    async fn listener_collision_changes_in_ticking_chunks_invalidate_nearby_routes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity,
            ai::{
                pathfinder::{Navigator, node::Node, path::Path},
                test_support::world,
            },
            passive::cow::CowEntity,
        };
        use sculith_data::entity::EntityType;
        use sculith_util::math::{vector2::Vector2, vector3::Vector3};
        use sculith_world::{chunk::ChunkData, world::BlockFlags};
        use std::sync::Arc;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age = 21;
        let chunk = Vector2::new(0, 0);
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(0, 0));
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        cow.mob_entity.set_no_ai(true);
        let mut route = Path::new(
            vec![
                Node::new(BlockPos::new(0, 64, 0)),
                Node::new(BlockPos::new(4, 64, 0)),
                Node::new(BlockPos::new(8, 64, 0)),
            ],
            BlockPos::new(8, 64, 0),
            true,
        );
        route.set_next_node_index(1);
        {
            let mut nav = cow
                .mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *nav = Navigator::flying();
            nav.move_to_path(Some(route), 1.0, &cow.mob_entity.living_entity)
        };
        world.entities.store(Arc::new(vec![cow.clone()]));
        let next_node_index = || {
            cow.mob_entity
                .navigator
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_path()
                .map(Path::get_next_node_index)
        };
        let near = BlockPos::new(4, 64, 0);
        let flags = BlockFlags::NOTIFY_LISTENERS
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::UPDATE_KNOWN_SHAPE;
        world.set_block_state(&near, Block::STONE.default_state.id, flags);
        assert_eq!(next_node_index(), Some(1));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk);
        world.update_active_chunks();
        world.set_block_state(&near, Block::DIRT.default_state.id, flags);
        world.set_block_state(
            &near,
            Block::AIR.default_state.id,
            flags & !BlockFlags::NOTIFY_LISTENERS,
        );
        world.set_block_state(
            &BlockPos::new(15, 64, 0),
            Block::STONE.default_state.id,
            flags,
        );
        assert_eq!(next_node_index(), Some(1));
        world.set_block_state(&near, Block::STONE.default_state.id, flags);
        let index = next_node_index();
        world.level.shutdown().await;
        assert_eq!(index, Some(0));
        assert!(cow.mob_entity.is_no_ai());
        Ok(())
    }
    #[tokio::test]
    async fn unreadable_entity_column_keeps_live_actors_and_fails_the_save() -> std::io::Result<()>
    {
        use crate::entity::{Entity, EntityBase, ai::test_support::world, passive::cow::CowEntity};
        use sculith_data::entity::EntityType;
        use sculith_util::math::vector3::Vector3;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let path = world.level.level_folder.entities_folder.join("r.0.0.pump");
        let truncated = b"incomplete actor header";
        std::fs::write(&path, truncated)?;
        let pos = Vector2::new(0, 0);
        let cow = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![cow.clone()]));
        assert!(world.remove_entities_in_chunks([pos]).await.is_err());
        assert!(world.save().await.is_err());
        assert_eq!(world.entities.load().len(), 1);
        assert!(!cow.get_entity().is_removed());
        assert!(world.level.get_entity_chunk_sync(&pos).is_none());
        assert_eq!(std::fs::read(&path)?, truncated);

        std::fs::remove_file(&path)?;
        world.remove_entities_in_chunks([pos]).await?;
        assert!(world.entities.load().is_empty());
        let loaded = world.level.get_entity_chunk(pos).await?;
        assert_eq!(
            loaded
                .data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            1
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn removal_clears_brain_memories_after_unload_serialization()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, RemovalReason,
            ai::{
                brain::memory::{GlobalPos, types},
                test_support::world,
            },
            passive::cow::CowEntity,
        };
        use sculith_data::{dimension::Dimension, entity::EntityType};
        use sculith_util::math::{vector2::Vector2, vector3::Vector3};
        use std::sync::Arc;
        for unload in [false, true] {
            let folder = tempfile::tempdir()?;
            let world = world(&folder);
            let cow = CowEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::COW,
            ));
            cow.mob_entity.with_brain(cow.as_ref(), |brain| {
                brain.register_memory(types::HOME.id());
                brain.set(
                    types::HOME,
                    GlobalPos::new(&Dimension::OVERWORLD, BlockPos::new(3, 64, 4)),
                );
            });
            world.entities.store(Arc::new(vec![cow.clone()]));
            if unload {
                world
                    .remove_entities_in_chunks([Vector2::new(0, 0)])
                    .await?;
                let chunk = world.level.get_entity_chunk(Vector2::new(0, 0)).await?;
                let saved_home = {
                    let records = chunk
                        .data
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    records
                        .first()
                        .and_then(|record| record.get_compound("Brain"))
                        .and_then(|brain| brain.get_compound("memories"))
                        .is_some_and(|memories| memories.get(types::HOME.id().name()).is_some())
                };
                assert!(saved_home);
                assert!(
                    cow.get_entity().removal_reason.load() == Some(RemovalReason::UnloadedToChunk)
                );
                cow.get_entity().remove();
                assert!(
                    cow.get_entity().removal_reason.load() == Some(RemovalReason::UnloadedToChunk)
                );
            } else {
                cow.get_entity().remove();
            }
            let retained_memory = cow.mob_entity.with_brain(cow.as_ref(), |brain| {
                brain.has_memory_value(types::HOME.id())
            });
            assert!(!retained_memory);
            assert!(cow.get_entity().is_removed());
            assert!(world.get_entity_by_id(cow.get_entity().entity_id).is_none());
            world.level.shutdown().await;
        }
        Ok(())
    }
    #[tokio::test]
    async fn removing_a_wither_clears_its_bossbar_registration_without_dropping_loot()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, ai::test_support::world, boss::wither::WitherEntity,
        };
        use sculith_data::entity::EntityType;
        use sculith_util::math::vector3::Vector3;
        use std::sync::Arc;
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let wither = WitherEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.0, 64.0, 0.0),
            &EntityType::WITHER,
        ));
        wither
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(uuid::Uuid::new_v4());
        world.entities.store(Arc::new(vec![wither.clone()]));
        wither.get_entity().remove();
        let empty = wither
            .bossbar_players
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let no_entities = world.entities.load().is_empty();
        world.level.shutdown().await;
        assert!(empty);
        assert!(no_entities);
        Ok(())
    }

    #[test]
    fn natural_spawn_cap_uses_fixed_eight_chunk_radius() {
        assert_eq!(natural_spawn_chunk_count(&[Vector2::new(0, 0)]), 289);
        assert_eq!(
            natural_spawn_chunk_count(&[Vector2::new(0, 0), Vector2::new(1, 0)]),
            306
        );
    }

    #[test]
    fn spawn_rows_match_individually_enumerated_chunks() {
        let mut cache = NaturalSpawnChunkCache::default();
        let offsets = sculith_data::chunk_view_lut::get_chebyshev_square(
            super::natural_spawner::SPAWN_DISTANCE_CHUNK,
        );
        let mut players = Vec::new();
        let mut expected = rustc_hash::FxHashSet::default();
        // Duplicates, partial overlaps, touching edges, gaps and negative chunks.
        for (x, z) in [
            (0, 0),
            (0, 0),
            (-16, 16),
            (17, 0),
            (-17, 0),
            (0, -17),
            (0, 1),
            (34, 0),
            (-35, 18),
            (9, 8),
            (37, 18),
            (0, 4_000),
        ] {
            let center = Vector2::new(x, z);
            players.push(center);
            for &(dx, dz) in offsets {
                expected.insert(center.add_raw(i32::from(dx), i32::from(dz)));
            }
            assert_eq!(
                usize::try_from(cache.count(players.clone())).ok(),
                Some(expected.len())
            );
            players.reverse();
            assert_eq!(
                usize::try_from(cache.count(players.clone())).ok(),
                Some(expected.len())
            );
        }
        assert_eq!(cache.count(Vec::new()), 0);
    }

    #[test]
    fn natural_spawn_chunk_cache_invalidates_when_players_move() {
        let mut cache = NaturalSpawnChunkCache::default();
        assert_eq!(cache.count(vec![Vector2::new(0, 0)]), 289);
        assert_eq!(
            cache.count(vec![Vector2::new(0, 0), Vector2::new(1, 0)]),
            306
        );
        assert_eq!(cache.count(vec![Vector2::new(1, 0)]), 289);
    }

    #[tokio::test]
    async fn passive_cadence_selects_persistent_categories_by_world_age()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::natural_spawner::SpawnState;
        use sculith_data::entity::MobCategory;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let mut state = SpawnState::empty();
        state.set_spawnable_chunk_count(289);

        world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load_from(400, 1);
        let categories = spawn_list_for_tick(&world, &state, true, false);
        assert!(
            !categories
                .iter()
                .any(|category| category.id == MobCategory::CREATURE.id)
        );

        world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load_from(1, 400);
        let categories = spawn_list_for_tick(&world, &state, true, false);
        assert!(
            categories
                .iter()
                .any(|category| category.id == MobCategory::CREATURE.id)
        );

        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn block_collisions_and_is_space_empty_handle_chunk_borders_and_unloaded_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_data::entity::EntityType;
        use sculith_util::math::{boundingbox::BoundingBox, vector3::Vector3};

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        for cx in [0, 1] {
            world
                .level
                .loaded_chunks
                .entry(Vector2::new(cx, 0))
                .or_insert_with(|| sculith_world::chunk::ChunkData::empty_sync(cx, 0));
        }

        let actor = crate::entity::r#type::from_type(
            &EntityType::COW,
            Vector3::new(15.5, 64.0, 4.5),
            &world,
            uuid::Uuid::new_v4(),
        );

        let span = BoundingBox::new(Vector3::new(15.2, 64.0, 4.2), Vector3::new(16.8, 65.5, 4.8));
        assert!(world.is_space_empty(span));
        assert!(
            world
                .get_block_collisions(span, actor.as_ref())
                .0
                .is_empty()
        );

        let border_block = BlockPos::new(16, 64, 4);
        world.set_block_state(
            &border_block,
            Block::STONE.default_state.id,
            sculith_world::world::BlockFlags::empty(),
        );
        assert!(!world.is_space_empty(span));
        let (boxes, positions) = world.get_block_collisions(span, actor.as_ref());
        assert_eq!(boxes.len(), 1);
        assert_eq!(positions, vec![(1, border_block)]);

        // Queries extending into an unloaded chunk at negative X ignore unloaded blocks safely.
        let unloaded_span =
            BoundingBox::new(Vector3::new(-1.8, 64.0, 4.2), Vector3::new(-0.2, 65.5, 4.8));
        assert!(world.is_space_empty(unloaded_span));
        assert!(
            world
                .get_block_collisions(unloaded_span, actor.as_ref())
                .0
                .is_empty()
        );

        world.level.shutdown().await;
        Ok(())
    }
}

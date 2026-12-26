use std::sync::Arc;

use crate::entity::player::Player;

use rustc_hash::FxHashMap;
use sculith_data::{
    Block, BlockState, BlockStateId,
    biome::Biome,
    fluid::{Fluid, FluidState},
};
use sculith_nbt::compound::NbtCompound;
use sculith_util::{
    HeightMap,
    math::{position::BlockPos, vector2::Vector2, vector3::Vector3},
};
use sculith_world::{
    ProtoChunk,
    chunk::ChunkHeightmapType,
    generation::{
        blender::blending_data::BlendingData, height_limit::HeightLimitView,
        proto_chunk::GenerationCache,
    },
    world::{BlockAccessor, BlockFlags},
};

use crate::block::entities::block_entity_from_nbt;
use crate::world::World;

pub struct WorldGenerationCache {
    world: Arc<World>,
    center: ProtoChunk,
    pending: Vec<(BlockPos, BlockStateId)>,
    overlay: FxHashMap<BlockPos, BlockStateId>,
    block_entities: Vec<NbtCompound>,
}

impl WorldGenerationCache {
    #[must_use]
    pub fn new(world: Arc<World>, pos: &BlockPos) -> Self {
        let generator = world.level.world_gen.load_full();
        let center = ProtoChunk::new(pos.0.x >> 4, pos.0.z >> 4, &generator);
        Self {
            world,
            center,
            pending: Vec::new(),
            overlay: FxHashMap::default(),
            block_entities: Vec::new(),
        }
    }

    fn read(&self, pos: &BlockPos) -> BlockStateId {
        self.overlay
            .get(pos)
            .copied()
            .unwrap_or_else(|| self.world.get_block_state_id(pos))
    }

    fn heightmap(&self, heightmap: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let min_y = self.world.dimension.min_y;
        self.world
            .level
            .loaded_chunks
            .get(&Vector2::new(x >> 4, z >> 4))
            .map_or(min_y, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(heightmap, x & 15, z & 15, min_y)
                    + 1
            })
    }

    /// Let generation read the cleared saplings without clearing the live
    /// world first. Failed generation must leave all four saplings alone.
    pub(crate) fn stage_saplings(&mut self, saplings: &[(BlockPos, BlockStateId)]) {
        for &(pos, seed) in saplings {
            let cleared = if seed.is_waterlogged() {
                Block::WATER.default_state.id
            } else {
                Block::AIR.default_state.id
            };
            self.overlay.insert(pos, cleared);
        }
    }

    pub(crate) fn apply_growth(
        self,
        player: Option<&Player>,
        saplings: &[(BlockPos, BlockStateId)],
    ) -> bool {
        if saplings
            .iter()
            .any(|&(pos, expected)| self.world.get_block_state_id_if_loaded(&pos) != Some(expected))
        {
            return false;
        }
        let entities: Vec<_> = self
            .block_entities
            .iter()
            .filter_map(block_entity_from_nbt)
            .collect();
        if let Some(player) = player
            && entities.iter().any(|entity| {
                self.world
                    .item_build_access(player, entity.get_position())
                    .is_none()
            })
        {
            return false;
        }
        let mut changes = self.pending;
        for &(pos, _) in saplings {
            if !changes.iter().any(|&(changed, _)| changed == pos)
                && let Some(state) = self.overlay.get(&pos)
            {
                changes.push((pos, *state));
            }
        }
        if !apply_growth_changes(&self.world, player, changes) {
            return false;
        }
        for entity in entities {
            if player.is_none_or(|p| {
                self.world
                    .item_build_access(p, entity.get_position())
                    .is_some()
            }) {
                self.world.add_block_entity(entity);
            }
        }
        true
    }
}

/// Check the whole footprint before writing the first trunk or cap. Recheck
/// each player edit at commit since notifications can invoke plugins.
pub(crate) fn apply_growth_changes(
    world: &Arc<World>,
    player: Option<&Player>,
    changes: Vec<(BlockPos, BlockStateId)>,
) -> bool {
    let Some(player) = player else {
        for (pos, state_id) in changes {
            world.set_block_state(&pos, state_id, BlockFlags::NOTIFY_ALL);
        }
        return true;
    };
    if !Arc::ptr_eq(world, &player.world())
        || changes
            .iter()
            .any(|&(pos, _)| world.item_build_access(player, pos).is_none())
    {
        return false;
    }
    for (position, replacement) in changes {
        let Some(expected) = world.get_block_state_id_if_loaded(&position) else {
            return false;
        };
        if expected != replacement
            && !world.set_block_from_item(
                player,
                position,
                expected,
                replacement,
                BlockFlags::NOTIFY_ALL,
            )
        {
            return false;
        }
    }
    true
}

impl HeightLimitView for WorldGenerationCache {
    fn height(&self) -> u16 {
        self.world.dimension.height as u16
    }

    fn bottom_y(&self) -> i8 {
        self.world.dimension.min_y as i8
    }
}

impl BlockAccessor for WorldGenerationCache {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        Block::from_state_id(self.read(position))
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        BlockState::from_id(self.read(position))
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.read(position)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        BlockState::from_id_with_block(self.read(position))
    }
}

impl GenerationCache for WorldGenerationCache {
    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk {
        &mut self.center
    }

    fn get_center_chunk(&self) -> &ProtoChunk {
        &self.center
    }

    fn get_chunk_mut(&mut self, _chunk_x: i32, _chunk_z: i32) -> Option<&mut ProtoChunk> {
        None
    }

    fn get_chunk(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&ProtoChunk> {
        None
    }

    fn try_get_proto_chunk(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&ProtoChunk> {
        None
    }

    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        self.read(&BlockPos(*pos))
    }

    fn get_fluid_and_fluid_state(&self, position: &Vector3<i32>) -> (Fluid, FluidState) {
        let (fluid, state) = self.world.get_fluid_and_fluid_state(&BlockPos(*position));
        (fluid.clone(), state)
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState) {
        let position = BlockPos(*pos);
        self.overlay.insert(position, block_state.id);
        self.pending.push((position, block_state.id));
    }

    fn add_block_entity(&mut self, pos: &Vector3<i32>, mut nbt: NbtCompound) {
        nbt.put_int("x", pos.x);
        nbt.put_int("y", pos.y);
        nbt.put_int("z", pos.z);
        self.block_entities.push(nbt);
    }

    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::MotionBlocking, x, z)
    }

    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::MotionBlockingNoLeaves, x, z)
    }

    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        match heightmap {
            HeightMap::WorldSurfaceWg
            | HeightMap::WorldSurface
            | HeightMap::OceanFloorWg
            | HeightMap::OceanFloor => self.top_block_height_exclusive(x, z),
            HeightMap::MotionBlocking => self.top_motion_blocking_block_height_exclusive(x, z),
            HeightMap::MotionBlockingNoLeaves => {
                self.top_motion_blocking_block_no_leaves_height_exclusive(x, z)
            }
        }
    }

    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::WorldSurface, x, z)
    }

    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.heightmap(ChunkHeightmapType::WorldSurface, x, z)
    }

    fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        BlockState::from_id(self.read(&BlockPos(*local_pos))).is_air()
    }

    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        self.world.get_biome(&BlockPos::new(x, y, z))
    }

    fn get_blending_data(&self, _chunk_x: i32, _chunk_z: i32) -> Option<&BlendingData> {
        None
    }
}

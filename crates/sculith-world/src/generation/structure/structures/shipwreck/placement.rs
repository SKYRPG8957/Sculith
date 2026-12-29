//! Resolve the hull before writing any blocks. Reading neighbours from the
//! rotated template also works when the adjacent chunk has not been decorated.

use rustc_hash::FxHashMap;
use sculith_data::{
    Block, BlockId, BlockState, BlockStateId, Mirror,
    block_properties::{DoorProperties, DoubleBlockHalf, OakFenceLikeProperties, StairsProperties},
    tag::{self, Taggable},
};
use sculith_util::math::{block_box::BlockBox, position::BlockPos, vector3::Vector3};

use super::{GenerationCache, PIVOT, ShipwreckPiece, StructureTemplate};
use crate::{
    block::connections::{connected_fence_state, stair_shape},
    generation::structure::template::{BlockStateResolver, Palette, StructureBlockInfo},
};

type Layout = FxHashMap<BlockPos, BlockStateId>;

impl ShipwreckPiece {
    pub(super) fn placed_blocks<'a>(
        &self,
        region: &dyn GenerationCache,
        palette: &'a Palette,
        chunk_box: &BlockBox,
    ) -> Vec<(&'a StructureBlockInfo, Vector3<i32>, &'static BlockState)> {
        let mut states = Layout::default();
        let mut positions = Vec::new();
        let mut rotated = FxHashMap::default();
        for block in palette.blocks() {
            if matches!(
                block.state.name.trim_start_matches("minecraft:"),
                "structure_block" | "air" | "structure_void"
            ) {
                continue;
            }
            let pos = BlockPos(
                self.template_position
                    + StructureTemplate::transform_block_pos(
                        block.pos,
                        Mirror::None,
                        self.rotation,
                        PIVOT,
                    ),
            );
            if !self.piece.bounding_box.contains_pos(&pos.0) {
                continue;
            }
            let resolve = || BlockStateResolver::resolve(&block.state, self.rotation, Mirror::None);
            let state = block
                .state
                .state_id
                .map_or_else(resolve, |id| *rotated.entry(id).or_insert_with(resolve));
            if let Some(state) = state {
                states.insert(pos, state.id);
                if chunk_box.contains_pos(&pos.0) {
                    positions.push((block, pos.0, state));
                }
            }
        }
        let terrain = |pos: BlockPos| GenerationCache::get_block_state(region, &pos.0);
        waterlog(&mut states, chunk_box, terrain);
        settle_stairs(&mut states, terrain);
        let read = |pos| states.get(&pos).copied().unwrap_or_else(|| terrain(pos));
        // Keep template order for block entities and their loot seeds.
        for (_, pos, state) in &mut positions {
            let pos = BlockPos(*pos);
            *state = connect_block(pos, read(pos), read).to_state();
        }
        positions
    }
}

// A fence can meet the full back of a stair only after its corner shape is
// resolved. Stairs depend on neighbouring facing and half, never their shape.
fn settle_stairs(states: &mut Layout, terrain: impl Fn(BlockPos) -> BlockStateId) {
    let mut stairs = Vec::new();
    let read = |pos| states.get(&pos).copied().unwrap_or_else(|| terrain(pos));
    for (&pos, &id) in states.iter() {
        if id.to_block_id().has_tag(tag::Block::MINECRAFT_STAIRS) {
            let mut props = StairsProperties::from_state_id(id);
            props.shape = stair_shape(pos, props.facing, props.half, read);
            stairs.push((pos, props.to_state_id(id.to_block())));
        }
    }
    states.extend(stairs);
}

fn connect_block(
    pos: BlockPos,
    state: BlockStateId,
    read: impl Fn(BlockPos) -> BlockStateId,
) -> BlockStateId {
    let block = state.to_block();
    if block.has_tag(&tag::Block::MINECRAFT_FENCES) {
        return connected_fence_state(
            OakFenceLikeProperties::from_state_id(state),
            block,
            pos,
            |at| Some(read(at)),
        )
        .unwrap_or(state);
    }
    if block.has_tag(&tag::Block::MINECRAFT_DOORS)
        && DoorProperties::from_state_id(state).half == DoubleBlockHalf::Lower
    {
        let above = read(pos.up());
        if above.to_block_id() == block.id {
            let mut other = DoorProperties::from_state_id(above);
            if other.half == DoubleBlockHalf::Upper {
                other.half = DoubleBlockHalf::Lower;
                return other.to_state_id(block);
            }
        }
    }
    state
}

fn source(id: BlockStateId) -> bool {
    id == Block::WATER.default_state.id
        || id.is_waterlogged()
        || matches!(
            id.to_block_id(),
            BlockId::KELP
                | BlockId::KELP_PLANT
                | BlockId::SEAGRASS
                | BlockId::TALL_SEAGRASS
                | BlockId::BUBBLE_COLUMN
        )
}

fn waterlog(states: &mut Layout, slice: &BlockBox, terrain: impl Fn(BlockPos) -> BlockStateId) {
    let mut variants = FxHashMap::default();
    let mut pending = Layout::default();
    let mut wet = Vec::new();
    for (&pos, &id) in states.iter() {
        // Fluid propagation runs after each placement pass. A stair on the
        // far side of the slice can supply water only if it already exists.
        if !slice.contains_pos(&pos.0) {
            continue;
        }
        if id.is_waterlogged() {
            wet.push(pos);
            continue;
        }
        // Computing a waterlogged state converts the entire property set.
        // Resolve each palette state once even when a deck repeats it.
        let Some(filled) = *variants
            .entry(id)
            .or_insert_with(|| id.to_block().set_waterlogged(id, true))
        else {
            continue;
        };
        if source(terrain(pos))
            || [pos.up(), pos.north(), pos.east(), pos.south(), pos.west()]
                .into_iter()
                .any(|other| {
                    (!slice.contains_pos(&other.0) || !states.contains_key(&other))
                        && source(terrain(other))
                })
        {
            wet.push(pos);
        }
        pending.insert(pos, filled);
    }
    // A water source can fill a neighbour beside or below it, never above.
    // Mark each position before enqueueing to bound work by the hull size.
    for pos in &wet {
        if let Some(filled) = pending.remove(pos) {
            states.insert(*pos, filled);
        }
    }
    while let Some(pos) = wet.pop() {
        for next in [pos.down(), pos.north(), pos.east(), pos.south(), pos.west()] {
            if let Some(filled) = pending.remove(&next) {
                states.insert(next, filled);
                wet.push(next);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Block, BlockBox, BlockPos, BlockStateId, Layout, connect_block, settle_stairs, waterlog,
    };
    use sculith_data::block_properties::{
        HorizontalFacing, OakFenceLikeProperties, StairsProperties, StairsShape,
    };

    #[test]
    fn water_spreads_across_and_down_but_not_from_below_or_through_planks() {
        let pos = BlockPos::new(15, 51, -1);
        let stair = Block::OAK_STAIRS.default_state.id;
        let mut blocks = Layout::default();
        for p in [
            pos,
            pos.up(),
            pos.east(),
            pos.east().down(),
            pos.west().west(),
            pos.south().south(),
        ] {
            blocks.insert(p, stair);
        }
        blocks.insert(pos.west(), Block::OAK_PLANKS.default_state.id);
        let slice = BlockBox::new(12, 48, -4, 18, 54, 3);
        waterlog(&mut blocks, &slice, |p| {
            if p == pos.north() {
                Block::KELP.default_state.id
            } else if p == pos.south().south() {
                Block::LAVA.default_state.id
            } else {
                BlockStateId::AIR
            }
        });
        for p in [pos, pos.east(), pos.east().down()] {
            assert!(blocks[&p].is_waterlogged());
        }
        for p in [pos.up(), pos.west().west(), pos.south().south()] {
            assert_eq!(blocks[&p], stair);
        }
        assert_eq!(blocks[&pos.west()], Block::OAK_PLANKS.default_state.id);
    }

    #[test]
    fn dry_edge_waits_for_real_water_in_the_next_chunk() {
        // Seed 0, beached sideways_full. Both stairs replace buried soil.
        // The eastern stair meets water only when its own slice is placed.
        let pos = BlockPos::new(223, 59, 143);
        let stair = Block::SPRUCE_STAIRS.default_state.id;
        let mut blocks = Layout::from_iter([(pos, stair), (pos.east(), stair)]);
        let slice = BlockBox::new(208, 57, 128, 223, 67, 143);
        waterlog(&mut blocks, &slice, |at| {
            if at == pos.east().east() {
                Block::WATER.default_state.id
            } else {
                Block::DIRT.default_state.id
            }
        });
        assert_eq!(blocks[&pos], stair);
        assert_eq!(blocks[&pos.east()], stair);

        // A neighbouring chunk that has already been decorated does supply water.
        waterlog(&mut blocks, &slice, |at| {
            if at == pos.east() {
                Block::WATER.default_state.id
            } else {
                Block::DIRT.default_state.id
            }
        });
        assert!(blocks[&pos].is_waterlogged());
        assert_eq!(blocks[&pos.east()], stair);
    }

    #[test]
    fn fence_reads_the_resolved_stair_face_across_a_chunk_edge() {
        let pos = BlockPos::new(-16, 41, 0);
        let mut stair = StairsProperties::default(&Block::BIRCH_STAIRS);
        stair.shape = StairsShape::OuterRight;
        stair.facing = HorizontalFacing::West;
        let fence = Block::BIRCH_FENCE.default_state.id;
        let mut blocks = Layout::default();
        blocks.insert(pos, stair.to_state_id(&Block::BIRCH_STAIRS));
        blocks.insert(pos.west(), fence);
        settle_stairs(&mut blocks, |_| BlockStateId::AIR);
        assert_eq!(
            StairsProperties::from_state_id(blocks[&pos]).shape,
            StairsShape::Straight
        );
        let connected = connect_block(pos.west(), fence, |p| {
            blocks.get(&p).copied().unwrap_or(BlockStateId::AIR)
        });
        let arms = OakFenceLikeProperties::from_state_id(connected);
        assert!(arms.east && !arms.north && !arms.west && !arms.south);
    }
}

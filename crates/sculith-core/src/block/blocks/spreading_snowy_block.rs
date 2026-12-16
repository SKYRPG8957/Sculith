use std::sync::Arc;

use rand::RngExt;
use sculith_data::block_properties::{
    GrassBlockLikeProperties, SnowLikeProperties, WaterLikeProperties,
};
use sculith_data::tag::{self, Taggable};
use sculith_data::{Block, BlockDirection, BlockId, BlockState, BlockStateId};
use sculith_util::math::position::BlockPos;
use sculith_world::lighting::LightEngine;
use sculith_world::world::BlockFlags;

use crate::block::{
    BlockBehaviour, BlockMetadata, GetStateForNeighborUpdateArgs, OnPlaceArgs, RandomTickArgs,
};
use crate::world::World;

/// Base logic for snowy blocks, matching vanilla `net.minecraft.world.level.block.SnowyBlock`.
pub struct SnowyBlock;

impl SnowyBlock {
    #[must_use]
    pub fn is_snowy_setting(above_state: &BlockState) -> bool {
        above_state
            .id
            .to_block()
            .has_tag(&tag::Block::MINECRAFT_SNOW)
    }

    #[must_use]
    pub fn on_place(block: &Block, world: &World, position: &BlockPos) -> BlockStateId {
        let block_above = world.get_block(&position.up());
        let mut props = GrassBlockLikeProperties::from_state_id(block.default_state.id);
        props.snowy = block_above.has_tag(&tag::Block::MINECRAFT_SNOW);
        props.to_state_id(block)
    }

    #[must_use]
    pub fn get_state_for_neighbor_update(args: &GetStateForNeighborUpdateArgs<'_>) -> BlockStateId {
        if args.direction == BlockDirection::Up {
            let block_above = args.world.get_block(args.neighbor_position);
            let mut props = GrassBlockLikeProperties::from_state_id(args.state_id);
            let should_be_snowy = block_above.has_tag(&tag::Block::MINECRAFT_SNOW);
            if props.snowy == should_be_snowy {
                return args.state_id;
            }
            props.snowy = should_be_snowy;
            return props.to_state_id(args.block);
        }
        args.state_id
    }
}

/// Abstract base logic for spreading snowy blocks (e.g. Grass Block, Mycelium),
/// matching vanilla `net.minecraft.world.level.block.SpreadingSnowyBlock`.
pub struct SpreadingSnowyBlock;

impl SpreadingSnowyBlock {
    #[must_use]
    pub fn is_full_fluid(world: &World, pos: &BlockPos) -> bool {
        Self::has_full_fluid(world.get_block_state(pos))
    }

    fn has_full_fluid(state: &BlockState) -> bool {
        let block = state.id.to_block();
        if block == &Block::WATER || block == &Block::LAVA {
            let level = WaterLikeProperties::from_state_id(state.id).level;
            return level == 0 || level == 8;
        }
        state.id.is_waterlogged()
            || matches!(
                block.id,
                BlockId::KELP
                    | BlockId::KELP_PLANT
                    | BlockId::SEAGRASS
                    | BlockId::TALL_SEAGRASS
                    | BlockId::BUBBLE_COLUMN
            )
    }

    #[must_use]
    pub fn is_water_fluid(world: &World, pos: &BlockPos) -> bool {
        world.get_fluid(pos).has_tag(&tag::Fluid::MINECRAFT_WATER)
    }

    #[must_use]
    pub fn can_stay_alive_with_above(
        state: &BlockState,
        above_state: &BlockState,
        is_full_fluid: bool,
    ) -> bool {
        if above_state.id.to_block() == &Block::SNOW {
            let props = SnowLikeProperties::from_state_id(above_state.id);
            if props.layers == 1 {
                return true;
            }
        }

        if is_full_fluid {
            return false;
        }

        let light_dampening_top_face = LightEngine::get_light_dampening_into(
            state,
            above_state,
            BlockDirection::Up,
            above_state.opacity,
        );
        light_dampening_top_face < 15
    }

    #[must_use]
    pub fn can_stay_alive(state: &BlockState, world: &World, pos: &BlockPos) -> bool {
        world
            .get_block_state_if_loaded(&pos.up())
            .is_none_or(|above| {
                Self::can_stay_alive_with_above(state, above, Self::has_full_fluid(above))
            })
    }

    // An unloaded neighbour cannot accept spread, but must not kill an existing block.
    // Reuse this exact state for fluid, light obstruction and the snowy property.
    fn spread_cover(
        state: &BlockState,
        world: &World,
        pos: &BlockPos,
    ) -> Option<&'static BlockState> {
        let above = world.get_block_state_if_loaded(&pos.up())?;
        (Self::can_stay_alive_with_above(state, above, Self::has_full_fluid(above))
            && !World::get_fluid_from_state_id(above.id).has_tag(&tag::Fluid::MINECRAFT_WATER))
        .then_some(above)
    }

    #[must_use]
    pub fn can_propagate(state: &BlockState, world: &World, pos: &BlockPos) -> bool {
        Self::spread_cover(state, world, pos).is_some()
    }

    pub fn random_tick(
        state: &BlockState,
        world: &Arc<World>,
        pos: &BlockPos,
        base_block: &'static Block,
        default_block_state: &'static BlockState,
    ) {
        if !Self::can_stay_alive(state, world, pos) {
            world.set_block_state(pos, base_block.default_state.id, BlockFlags::NOTIFY_ALL);
        } else if world.get_max_local_raw_brightness(&pos.up()) >= 9 {
            let mut rng = rand::rng();
            for _ in 0..4 {
                let dx = rng.random_range(0..3) - 1;
                let dy = rng.random_range(0..5) - 3;
                let dz = rng.random_range(0..3) - 1;
                let test_pos = pos.add(dx, dy, dz);
                if world
                    .get_block_state_id_if_loaded(&test_pos)
                    .is_some_and(|id| id.to_block() == base_block)
                    && let Some(above) = Self::spread_cover(default_block_state, world, &test_pos)
                {
                    let mut props = GrassBlockLikeProperties::from_state_id(default_block_state.id);
                    props.snowy = SnowyBlock::is_snowy_setting(above);
                    let new_state_id = props.to_state_id(default_block_state.id.to_block());
                    world.set_block_state(&test_pos, new_state_id, BlockFlags::NOTIFY_ALL);
                }
            }
        }
    }
}

/// Podzol block, matching vanilla `net.minecraft.world.level.block.SnowyBlock` with `BlockItemIds.PODZOL`.
pub struct PodzolBlock;

impl BlockMetadata for PodzolBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::PODZOL].into()
    }
}

impl BlockBehaviour for PodzolBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        SnowyBlock::on_place(args.block, args.world, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        SnowyBlock::get_state_for_neighbor_update(&args)
    }
}

/// Mycelium block, matching vanilla `net.minecraft.world.level.block.MyceliumBlock`.
pub struct MyceliumBlock;

impl BlockMetadata for MyceliumBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::MYCELIUM].into()
    }
}

impl BlockBehaviour for MyceliumBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        SnowyBlock::on_place(args.block, args.world, args.position)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        SnowyBlock::get_state_for_neighbor_update(&args)
    }

    fn random_tick(&self, args: RandomTickArgs<'_>) {
        let state = args.world.get_block_state(args.position);
        SpreadingSnowyBlock::random_tick(
            state,
            args.world,
            args.position,
            &Block::DIRT,
            Block::MYCELIUM.default_state,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use sculith_util::math::vector2::Vector2;
    use sculith_world::chunk::ChunkData;

    #[tokio::test]
    async fn spread_requires_loaded_cover_and_keeps_snow_and_fluid_rules() -> std::io::Result<()> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = BlockPos::new(15, 63, 0);
        let grass = Block::GRASS_BLOCK.default_state;
        assert!(SpreadingSnowyBlock::can_stay_alive(grass, &world, &pos));
        assert!(!SpreadingSnowyBlock::can_propagate(grass, &world, &pos));
        let chunk = ChunkData::empty_sync(0, 0);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), chunk.clone());
        for (cover, expected) in [
            (&Block::AIR, Some(false)),
            (&Block::SNOW, Some(true)),
            (&Block::WATER, None),
            (&Block::KELP, None),
            (&Block::LAVA, None),
            (&Block::STONE, None),
        ] {
            chunk
                .section
                .set_block_absolute_y(15, 64, 0, cover.default_state.id);
            for state in [grass, Block::MYCELIUM.default_state] {
                let result = SpreadingSnowyBlock::spread_cover(state, &world, &pos);
                assert_eq!(result.map(SnowyBlock::is_snowy_setting), expected);
                assert_eq!(
                    SpreadingSnowyBlock::can_stay_alive(state, &world, &pos),
                    expected.is_some()
                );
            }
        }
        world.level.loaded_chunks.clear();
        world.level.shutdown().await;
        Ok(())
    }
}

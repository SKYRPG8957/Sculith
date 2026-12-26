use crate::block::blocks::plant::PlantBlockBase;
use crate::block::blocks::plant::big_dripleaf::{BigDripleafBlock, is_water_source};
use crate::block::{
    BlockBehaviour, BonemealArgs, BrokenArgs, CanPlaceAtArgs, GetStateForNeighborUpdateArgs,
    OnPlaceArgs, PlacedArgs,
};
use rand::RngExt;
use sculith_data::BlockStateId;
use sculith_data::block_properties::{Axis, DoubleBlockHalf, SmallDripleafLikeProperties};
use sculith_data::fluid::Fluid;
use sculith_data::tag::Taggable;
use sculith_data::{Block, BlockDirection, tag};
use sculith_macros::sculith_block;
use sculith_util::math::position::BlockPos;
use sculith_world::tick::TickPriority;
use sculith_world::world::{BlockAccessor, BlockFlags};

#[sculith_block("minecraft:small_dripleaf")]
pub struct SmallDripleafBlock;

impl SmallDripleafBlock {
    fn pair(args: BonemealArgs<'_>) -> Option<(BlockPos, [BlockStateId; 2])> {
        let clicked = SmallDripleafLikeProperties::from_state_id(args.state_id);
        let bottom = match clicked.half {
            DoubleBlockHalf::Lower => *args.position,
            DoubleBlockHalf::Upper => args.position.down(),
        };
        let lower = args.world.get_block_state_id_if_loaded(&bottom)?;
        let upper = args.world.get_block_state_id_if_loaded(&bottom.up())?;
        for (pos, state, half) in [
            (bottom, lower, DoubleBlockHalf::Lower),
            (bottom.up(), upper, DoubleBlockHalf::Upper),
        ] {
            if state.to_block() != &Block::SMALL_DRIPLEAF
                || (pos == *args.position && state != args.state_id)
            {
                return None;
            }
            let props = SmallDripleafLikeProperties::from_state_id(state);
            if props.half != half || props.facing != clicked.facing {
                return None;
            }
        }
        Some((bottom, [lower, upper]))
    }

    fn can_survive(
        &self,
        block_accessor: &dyn BlockAccessor,
        pos: &BlockPos,
        state_id: BlockStateId,
    ) -> bool {
        let props = SmallDripleafLikeProperties::from_state_id(state_id);
        if props.half == DoubleBlockHalf::Upper {
            let (below_block, below_state) = block_accessor.get_block_and_state(&pos.down());
            return below_block == &Block::SMALL_DRIPLEAF
                && SmallDripleafLikeProperties::from_state_id(below_state.id).half
                    == DoubleBlockHalf::Lower;
        }
        <Self as PlantBlockBase>::can_plant_on_top(self, block_accessor, &pos.down())
    }
}

impl BlockBehaviour for SmallDripleafBlock {
    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        let props = SmallDripleafLikeProperties::from_state_id(args.state.id);
        if props.half == DoubleBlockHalf::Upper {
            return self.can_survive(args.block_accessor, args.position, args.state.id);
        }

        if args.player.is_some() {
            let up_pos = args.position.up();
            if let Some(world) = args.world
                && up_pos.0.y > world.get_top_y()
            {
                return false;
            }
            let upper_state = args.block_accessor.get_block_state(&up_pos);
            if !upper_state.replaceable() {
                return false;
            }
        }

        self.can_survive(args.block_accessor, args.position, args.state.id)
    }

    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let facing = args
            .player
            .living_entity
            .entity
            .get_horizontal_facing()
            .opposite();
        let mut small_dripleaf_props = SmallDripleafLikeProperties::default(args.block);

        small_dripleaf_props.facing = facing;
        small_dripleaf_props.waterlogged = args.replacing.water_source();
        small_dripleaf_props.half = DoubleBlockHalf::Lower;

        small_dripleaf_props.to_state_id(args.block)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let props = SmallDripleafLikeProperties::from_state_id(args.state_id);
        if props.waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                Fluid::WATER.flow_speed as u8,
                TickPriority::Normal,
            );
        }

        if args.direction.to_axis() == Axis::Y
            && (props.half == DoubleBlockHalf::Lower) == (args.direction == BlockDirection::Up)
        {
            let neighbor_block = args.world.get_block(args.neighbor_position);
            if neighbor_block != &Block::SMALL_DRIPLEAF
                || SmallDripleafLikeProperties::from_state_id(args.neighbor_state_id).half
                    == props.half
            {
                return Block::AIR.default_state.id;
            }
        }

        if props.half == DoubleBlockHalf::Lower
            && args.direction == BlockDirection::Down
            && !self.can_survive(args.world, args.position, args.state_id)
        {
            return Block::AIR.default_state.id;
        }

        if !self.can_survive(args.world, args.position, args.state_id) {
            return Block::AIR.default_state.id;
        }

        args.state_id
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        let lower_small_dripleaf_props = SmallDripleafLikeProperties::from_state_id(args.state_id);
        if lower_small_dripleaf_props.half != DoubleBlockHalf::Lower {
            return;
        }

        let mut upper_small_dripleaf_props =
            SmallDripleafLikeProperties::default(&Block::SMALL_DRIPLEAF);

        let up_pos = args.position.up();
        upper_small_dripleaf_props.facing = lower_small_dripleaf_props.facing;
        upper_small_dripleaf_props.waterlogged = is_water_source(args.world.as_ref(), &up_pos);
        upper_small_dripleaf_props.half = DoubleBlockHalf::Upper;

        args.world.set_block_state(
            &up_pos,
            upper_small_dripleaf_props.to_state_id(&Block::SMALL_DRIPLEAF),
            BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
        );
    }

    fn broken(&self, args: BrokenArgs<'_>) {
        let props = SmallDripleafLikeProperties::from_state_id(args.state.id);
        let other_block_pos = match props.half {
            DoubleBlockHalf::Upper => args.position.down(),
            DoubleBlockHalf::Lower => args.position.up(),
        };
        let (other_block, other_state_id) = args.world.get_block_and_state_id(&other_block_pos);
        if other_block == &Block::SMALL_DRIPLEAF {
            let other_props = SmallDripleafLikeProperties::from_state_id(other_state_id);
            if other_props.half != props.half {
                args.world.break_block(
                    &other_block_pos,
                    None,
                    BlockFlags::SKIP_DROPS
                        | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
                        | BlockFlags::NOTIFY_ALL,
                );
            }
        }
    }

    fn is_valid_bonemeal_target(&self, args: BonemealArgs<'_>) -> bool {
        Self::pair(args).is_some()
    }

    fn perform_bonemeal(&self, args: BonemealArgs<'_>) -> bool {
        let Some((bottom, pair)) = Self::pair(args) else {
            return false;
        };
        BigDripleafBlock::grow(
            args,
            bottom,
            pair,
            SmallDripleafLikeProperties::from_state_id(args.state_id).facing,
            rand::rng().random_range(2..=5),
        )
    }
}

impl PlantBlockBase for SmallDripleafBlock {
    fn can_plant_on_top(&self, block_accessor: &dyn BlockAccessor, pos: &BlockPos) -> bool {
        let support_block = block_accessor.get_block(pos);
        if support_block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_SMALL_DRIPLEAF) {
            return true;
        }
        is_water_source(block_accessor, &pos.up())
            && support_block.has_tag(&tag::Block::MINECRAFT_SUPPORTS_VEGETATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        item::{ItemBehaviour, items::bone_meal::BoneMealItem},
        world::BUILD_MARKER_BYPASS,
    };
    use sculith_data::{block_properties::HorizontalFacing, item::Item, item_stack::ItemStack};
    use sculith_util::math::vector3::Vector3;
    use std::sync::Arc;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dripleaf_rejects_orphans_and_preserves_water_in_both_halves() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [player, java], client) =
            crate::net::bedrock::mixed_block_session(&directory).await;
        server
            .permission_manager
            .set_permission(player.gameprofile.id, BUILD_MARKER_BYPASS, false);
        let lower = BlockPos::new(8, 95, 8);
        let upper = lower.up();
        let put = |pos: BlockPos, state: BlockStateId| {
            world.set_block_state(
                &pos,
                state,
                // Preserve the deliberately malformed pair until the fertilizer inspects it.
                BlockFlags::NOTIFY_LISTENERS
                    | BlockFlags::UPDATE_KNOWN_SHAPE
                    | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
            );
        };
        let small = |half| {
            SmallDripleafLikeProperties {
                half,
                facing: HorizontalFacing::East,
                waterlogged: true,
            }
            .to_state_id(&Block::SMALL_DRIPLEAF)
        };
        let feed = |stack: &mut ItemStack, pos| {
            BoneMealItem
                .use_on_block(
                    stack,
                    &player,
                    pos,
                    BlockDirection::Up,
                    Vector3::new(0.5, 1.0, 0.5),
                    world.get_block(&pos),
                    &server,
                )
                .consumes_action()
        };
        let mut stack = ItemStack::new(4, &Item::BONE_MEAL);
        put(lower.down(), Block::CLAY.default_state.id);
        put(upper.up(), Block::STONE.default_state.id);
        put(lower, small(DoubleBlockHalf::Lower));
        for state in [
            Block::GOLD_BLOCK.default_state.id,
            Block::DENY.default_state.id,
            small(DoubleBlockHalf::Lower),
        ] {
            put(upper, state);
            assert_eq!(
                world.get_block_state_id(&lower),
                small(DoubleBlockHalf::Lower)
            );
            assert_eq!(world.get_block_state_id(&upper), state);
            assert!(!feed(&mut stack, lower));
            assert_eq!(stack.item_count, 4);
            assert_eq!(world.get_block_state_id(&upper), state);
            assert_eq!(
                world.get_block_state_id(&lower),
                small(DoubleBlockHalf::Lower)
            );
        }
        put(upper, small(DoubleBlockHalf::Upper));
        assert!(feed(&mut stack, upper));
        assert_eq!(stack.item_count, 3);
        assert_eq!(world.get_block(&lower), &Block::BIG_DRIPLEAF_STEM);
        assert_eq!(world.get_block(&upper), &Block::BIG_DRIPLEAF);
        assert!(world.get_block_state_id(&lower).is_waterlogged());
        assert!(world.get_block_state_id(&upper).is_waterlogged());
        assert!(!feed(&mut stack, lower));
        assert_eq!(stack.item_count, 3);
        put(upper.up(), Block::WATER.default_state.id);
        assert!(feed(&mut stack, lower));
        assert_eq!(stack.item_count, 2);
        assert_eq!(world.get_block(&upper), &Block::BIG_DRIPLEAF_STEM);
        assert_eq!(world.get_block(&upper.up()), &Block::BIG_DRIPLEAF);
        assert!(world.get_block_state_id(&upper).is_waterlogged());
        assert!(world.get_block_state_id(&upper.up()).is_waterlogged());
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

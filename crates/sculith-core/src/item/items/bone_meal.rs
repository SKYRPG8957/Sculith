use std::any::Any;
use std::sync::Arc;

use crate::block::BonemealArgs;
use crate::block::registry::BlockActionResult;
use crate::entity::player::Player;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::server::Server;
use crate::world::World;
use rand::RngExt;
use sculith_data::block_properties::{
    BlockProperties, HorizontalFacing, LadderLikeProperties, WaterLikeProperties,
};
use sculith_data::game_event::GameEvent;
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::tag::{self, Taggable};
use sculith_data::world::WorldEvent;
use sculith_data::{Block, BlockDirection, BlockState, BlockStateId};
use sculith_util::gamemode::GameMode;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

pub struct BoneMealItem;

fn is_full_water_source(block: &Block, state: &BlockState) -> bool {
    block == &Block::WATER && WaterLikeProperties::from_state_id(state.id).level == 0
}

fn pick_random_tagged_block(
    tag_keys: &[&'static str],
    rng: &mut impl RngExt,
) -> Option<&'static Block> {
    if tag_keys.is_empty() {
        return None;
    }
    Block::from_registry_key(tag_keys[rng.random_range(0..tag_keys.len())])
}

fn pick_coral_growth(
    attempt: usize,
    clicked_face: Option<BlockDirection>,
    rng: &mut impl RngExt,
) -> Option<(&'static Block, BlockStateId)> {
    if attempt == 0
        && let Some(face) = clicked_face
        && let Some(horizontal) = face.to_horizontal_facing()
        && let Some(wall_coral) = pick_random_tagged_block(tag::Block::MINECRAFT_WALL_CORALS.0, rng)
    {
        let mut state_id = wall_coral.default_state.id;
        if LadderLikeProperties::handles_block_id(wall_coral.id) {
            let mut props = LadderLikeProperties::from_state_id(state_id);
            props.facing = horizontal;
            props.waterlogged = true;
            state_id = props.to_state_id(wall_coral);
        }
        return Some((wall_coral, state_id));
    }

    if rng.random_range(0..4u8) == 0
        && let Some(underwater) =
            pick_random_tagged_block(tag::Block::MINECRAFT_UNDERWATER_BONEMEALS.0, rng)
    {
        let state_id = underwater
            .set_waterlogged(underwater.default_state.id, true)
            .unwrap_or(underwater.default_state.id);
        return Some((underwater, state_id));
    }
    None
}

impl BoneMealItem {
    pub fn grow_crop(stack: &mut ItemStack, world: &Arc<World>, pos: &BlockPos) -> bool {
        Self::grow_crop_for(stack, world, pos, None) == Some(true)
    }

    fn grow_crop_for(
        stack: &mut ItemStack,
        world: &Arc<World>,
        pos: &BlockPos,
        player: Option<&Player>,
    ) -> Option<bool> {
        let (block, state) = world.get_block_and_state(pos);
        let applied = world.block_registry.fertilize(BonemealArgs {
            world,
            block,
            position: pos,
            state_id: state.id,
            player,
        })?;
        if applied {
            stack.decrement(1);
            if stack.item_count == 0 {
                stack.clear();
            }
        }
        Some(applied)
    }

    pub fn grow_water_plant(
        stack: &mut ItemStack,
        world: &Arc<World>,
        pos: &BlockPos,
        clicked_face: Option<BlockDirection>,
    ) -> bool {
        Self::grow_water_plant_for(stack, world, pos, clicked_face, None)
    }

    fn place_water_plant(
        world: &Arc<World>,
        position: BlockPos,
        state_to_grow: BlockStateId,
        player: Option<&Player>,
        rng: &mut impl RngExt,
    ) {
        let (block, state) = world.get_block_and_state(&position);
        let args = BonemealArgs {
            world,
            block,
            position: &position,
            state_id: state.id,
            player,
        };
        if is_full_water_source(block, state) {
            args.plant(&position, state_to_grow, BlockFlags::NOTIFY_ALL);
        } else if block == &Block::SEAGRASS && rng.random_range(0..10u8) == 0 {
            let _ = world.block_registry.fertilize(args);
        }
    }

    fn grow_water_plant_for(
        stack: &mut ItemStack,
        world: &Arc<World>,
        pos: &BlockPos,
        clicked_face: Option<BlockDirection>,
        player: Option<&Player>,
    ) -> bool {
        let (initial_block, initial_state) = world.get_block_and_state(pos);
        if !is_full_water_source(initial_block, initial_state) {
            return false;
        }

        let server = world.server.upgrade();
        let mut rng = rand::rng();
        let horizontal_facings = [
            HorizontalFacing::North,
            HorizontalFacing::East,
            HorizontalFacing::South,
            HorizontalFacing::West,
        ];

        'attempts: for j in 0..128 {
            let mut test_pos = *pos;
            let mut block_to_grow: &'static Block = &Block::SEAGRASS;
            let mut state_id_to_grow = block_to_grow.default_state.id;

            for _ in 0..(j / 16) {
                let dx = rng.random_range(0..3i32) - 1;
                let dy = (rng.random_range(0..3i32) - 1) * rng.random_range(0..3i32) / 2;
                let dz = rng.random_range(0..3i32) - 1;
                test_pos = BlockPos::new(test_pos.0.x + dx, test_pos.0.y + dy, test_pos.0.z + dz);
                if world.get_block_state(&test_pos).is_full_cube() {
                    continue 'attempts;
                }
            }

            let biome = world.get_biome(&test_pos);
            if biome.has_tag(&tag::WorldgenBiome::MINECRAFT_PRODUCES_CORALS_FROM_BONEMEAL)
                && let Some((coral_block, coral_state_id)) =
                    pick_coral_growth(j, clicked_face, &mut rng)
            {
                block_to_grow = coral_block;
                state_id_to_grow = coral_state_id;
            }

            if block_to_grow.has_tag(&tag::Block::MINECRAFT_WALL_CORALS)
                && LadderLikeProperties::handles_block_id(block_to_grow.id)
            {
                for _ in 0..4 {
                    let state_obj = BlockState::from_id(state_id_to_grow);
                    if world.block_registry.can_place_at(
                        server.as_deref(),
                        Some(world.as_ref()),
                        world.as_ref(),
                        None,
                        block_to_grow,
                        state_obj,
                        &test_pos,
                        None,
                        None,
                    ) {
                        break;
                    }
                    let mut props = LadderLikeProperties::from_state_id(state_id_to_grow);
                    props.facing = horizontal_facings[rng.random_range(0..4)];
                    state_id_to_grow = props.to_state_id(block_to_grow);
                }
            }

            let state_obj = BlockState::from_id(state_id_to_grow);
            if !world.block_registry.can_place_at(
                server.as_deref(),
                Some(world.as_ref()),
                world.as_ref(),
                None,
                block_to_grow,
                state_obj,
                &test_pos,
                None,
                None,
            ) {
                continue;
            }

            Self::place_water_plant(world, test_pos, state_id_to_grow, player, &mut rng);
        }

        stack.decrement(1);
        if stack.item_count == 0 {
            stack.clear();
        }
        true
    }
}

impl ItemMetadata for BoneMealItem {
    fn ids() -> Box<[u16]> {
        Box::new([Item::BONE_MEAL.id])
    }
}

impl ItemBehaviour for BoneMealItem {
    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        let world = player.world();
        let original = (player.gamemode.load() == GameMode::Creative).then(|| item.clone());
        let clicked_allowed = world.item_build_access(player, location).is_some();
        let Some(applied) = Self::grow_crop_for(item, &world, &location, Some(player)) else {
            return BlockActionResult::Fail;
        };
        if applied {
            if let Some(original) = original {
                *item = original;
            }
            world.emit_game_event(GameEvent::ItemInteractFinish.name(), player.position());
            world.sync_world_event(WorldEvent::ParticlesAndSoundPlantGrowth, location, 15);
            return BlockActionResult::SuccessServer;
        }

        let clicked_state = world.get_block_state(&location);
        let relative = location.offset(face.to_offset());
        if clicked_state.is_side_solid(face)
            && world.item_build_access(player, relative).is_some()
            && Self::grow_water_plant_for(item, &world, &relative, Some(face), Some(player))
        {
            if let Some(original) = original {
                *item = original;
            }
            world.emit_game_event(GameEvent::ItemInteractFinish.name(), player.position());
            world.sync_world_event(WorldEvent::ParticlesAndSoundPlantGrowth, relative, 15);
            BlockActionResult::Success
        } else if !clicked_allowed
            || (clicked_state.is_side_solid(face)
                && is_full_water_source(
                    world.get_block(&relative),
                    world.get_block_state(&relative),
                ))
        {
            BlockActionResult::Fail
        } else {
            BlockActionResult::Pass
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        net::bedrock::mixed_block_session,
        plugin::{
            EventHandler,
            api::events::{EventPriority, block::block_fertilize::BlockFertilizeEvent},
        },
        world::{BUILD_MARKER_BYPASS, generation_cache::apply_growth_changes},
    };
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::plugin::api::events::world::structure_grow::StructureGrowEvent;

    fn put_plant(world: &Arc<World>, pos: BlockPos, block: &Block) {
        world.set_block_state(
            &pos,
            block.default_state.id,
            BlockFlags::NOTIFY_LISTENERS
                | BlockFlags::FORCE_STATE
                | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bone_meal_grows_cane_from_either_segment_and_stops_at_obstructions()
    -> std::io::Result<()> {
        use sculith_data::block_properties::CactusLikeProperties;

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let put = |pos, block: &Block| put_plant(&world, pos, block);
        let cane = &Block::SUGAR_CANE;
        let old = CactusLikeProperties { age: 12 }.to_state_id(cane);
        for (player, x) in [(&bedrock, 7), (&java, 11)] {
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
            let root = BlockPos::new(x, 97, 8);
            let middle = root.up();
            let tip = middle.up();
            put(root.down(), &Block::SAND);
            world.set_block_state(
                &root,
                old,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
            );
            let feed = |meal: &mut ItemStack, pos| {
                BoneMealItem
                    .use_on_block(
                        meal,
                        player,
                        pos,
                        BlockDirection::Up,
                        Vector3::new(0.5, 1.0, 0.5),
                        cane,
                        &server,
                    )
                    .consumes_action()
            };
            let mut meal = ItemStack::new(5, &Item::BONE_MEAL);
            player.inventory.set_held_item(meal.clone());
            assert!(!feed(&mut meal, root));
            put(root.down().west(), &Block::WATER);
            put(middle, &Block::STONE);
            assert!(!feed(&mut meal, root));
            assert_eq!(world.get_block(&middle), &Block::STONE);
            assert!(world.get_block_state(&tip).is_air());
            put(middle, &Block::AIR);
            put(root.down().down(), &Block::DENY);
            assert!(!feed(&mut meal, root));
            assert!(world.get_block_state(&middle).is_air());
            assert_eq!(meal.item_count, 5);

            put(root.down().down(), &Block::ALLOW);
            assert!(feed(&mut meal, root));
            assert_eq!(world.get_block_state_id(&root), old);
            assert_eq!(world.get_block(&middle), cane);
            assert_eq!(world.get_block(&tip), cane);
            for pos in [root, middle, tip] {
                assert!(!feed(&mut meal, pos));
            }
            assert!(world.get_block_state(&tip.up()).is_air());
            assert_eq!(meal.item_count, 4);

            put(tip, &Block::AIR);
            assert!(feed(&mut meal, middle));
            assert_eq!(world.get_block(&tip), cane);
            assert_eq!(meal.item_count, 3);
            put(tip, &Block::STONE);
            put(middle, &Block::AIR);
            player.gamemode.store(GameMode::Creative);
            assert!(feed(&mut meal, root));
            assert_eq!(world.get_block(&middle), cane);
            assert_eq!(world.get_block(&tip), &Block::STONE);
            assert_eq!(meal.item_count, 3);
            player.gamemode.store(GameMode::Survival);

            put(tip, &Block::AIR);
            assert!(BoneMealItem::grow_crop(&mut meal, &world, &root));
            assert_eq!(world.get_block(&tip), cane);
            assert_eq!(meal.item_count, 2);
        }
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bone_meal_respects_selected_plants_and_protected_flower_sites() -> std::io::Result<()>
    {
        use crate::net::bedrock::mixed_content_session;
        for modules in ["none", "item.bone_meal,item.sugar_cane,item.dandelion"] {
            let directory = tempfile::tempdir()?;
            crate::content::install_for_test(&directory)?;
            let (server, world, [bedrock, java], client) =
                mixed_content_session(&directory, modules).await;
            let put = |pos, block: &Block| put_plant(&world, pos, block);
            let enabled = modules != "none";
            let mut meal = ItemStack::new(5, &Item::BONE_MEAL);
            let root = BlockPos::new(3, 96, 4);
            put(root.down(), &Block::DIRT);
            put(root.down().west(), &Block::WATER);
            put(root, &Block::SUGAR_CANE);
            assert_eq!(BoneMealItem::grow_crop(&mut meal, &world, &root), enabled);
            assert_eq!(
                world.get_block(&root.up().up()) == &Block::SUGAR_CANE,
                enabled
            );
            let center = BlockPos::new(9, 96, 9);
            let sites = || {
                (-3..=3)
                    .flat_map(move |x| (-3..=3).map(move |z| center.offset(Vector3::new(x, 0, z))))
            };
            for pos in sites() {
                put(pos.down(), &Block::GRASS_BLOCK);
            }
            put(center.west().down().down(), &Block::DENY);
            put(center.north(), &Block::STONE);
            put(center.south().down(), &Block::DIRT);
            for player in [&bedrock, &java] {
                server.permission_manager.set_permission(
                    player.gameprofile.id,
                    BUILD_MARKER_BYPASS,
                    false,
                );
                player.inventory.set_held_item(meal.clone());
                let initial = meal.item_count;
                put(center, &Block::POPPY);
                assert_eq!(
                    BoneMealItem::grow_crop_for(&mut meal, &world, &center, Some(player)),
                    Some(false)
                );
                put(center, &Block::DANDELION);
                assert_eq!(
                    BoneMealItem::grow_crop_for(&mut meal, &world, &center, Some(player)),
                    Some(enabled)
                );
                assert_eq!(meal.item_count, initial - u8::from(enabled));
                assert_eq!(world.get_block(&center), &Block::DANDELION);
                assert_eq!(world.get_block(&center.north()), &Block::STONE);
                assert!(world.get_block_state(&center.west()).is_air());
                assert!(world.get_block_state(&center.south()).is_air());
                let mut added = 0;
                for pos in sites().filter(|&pos| pos != center && pos != center.north()) {
                    if !world.get_block_state(&pos).is_air() {
                        assert_eq!(world.get_block(&pos), &Block::DANDELION);
                        added += 1;
                        put(pos, &Block::AIR);
                    }
                }
                assert_eq!(added > 0, enabled);
                assert!(added <= 8);
            }
            assert_eq!(meal.item_count, if enabled { 2 } else { 5 });
            world.players.store(Arc::default());
            java.client
                .java()
                .ok_or_else(|| std::io::Error::other("Java client"))?
                .close();
            client.close().await;
            world.level.shutdown().await;
        }
        Ok(())
    }

    struct CancelTree(Arc<AtomicUsize>);

    impl EventHandler<StructureGrowEvent> for CancelTree {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut StructureGrowEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            })
        }
    }

    fn check_sapling_veto(
        world: &Arc<World>,
        player: &Player,
        x: i32,
        block: &Block,
        put: impl Fn(BlockPos, BlockStateId),
    ) {
        use crate::block::blocks::plant::sapling::SaplingBlock;
        use sculith_data::block_properties::{
            MangrovePropaguleLikeProperties, OakSaplingLikeProperties,
        };
        let pos = BlockPos::new(x, 95, 7);
        put(pos.down(), Block::DIRT.default_state.id);
        let stage_one = if block == &Block::OAK_SAPLING {
            let mut props = OakSaplingLikeProperties::from_state_id(block.default_state.id);
            props.stage = 1;
            props.to_state_id(block)
        } else {
            let mut props = MangrovePropaguleLikeProperties::from_state_id(block.default_state.id);
            props.hanging = false;
            props.age = 4;
            props.stage = 1;
            props.to_state_id(block)
        };
        put(pos, stage_one);
        // Test the action after the random growth roll, so callback
        // cancellation cannot be mistaken for the normal 55% miss.
        assert!(!SaplingBlock::advance_tree(
            world,
            &pos,
            block,
            stage_one,
            true,
            Some(player)
        ));
        assert_eq!(world.get_block_state_id(&pos), stage_one);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn growth_vetoes_keep_saplings_and_paired_crops_intact() -> std::io::Result<()> {
        use sculith_data::block_properties::{
            BambooLikeProperties, DoubleBlockHalf, PitcherCropLikeProperties,
        };

        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let seen = Arc::new(AtomicUsize::new(0));
        server.plugin_manager.register::<StructureGrowEvent, _>(
            Arc::new(CancelTree(seen.clone())),
            EventPriority::Normal,
            true,
        );
        let put = |position, state| {
            world.set_block_state(
                &position,
                state,
                BlockFlags::NOTIFY_LISTENERS
                    | BlockFlags::FORCE_STATE
                    | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK,
            );
        };
        for (player, x, block) in [
            (&bedrock, 7, &Block::OAK_SAPLING),
            (&java, 11, &Block::MANGROVE_PROPAGULE),
        ] {
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
            let mut meal = ItemStack::new(5, &Item::BONE_MEAL);
            player.inventory.set_held_item(meal.clone());
            check_sapling_veto(&world, player, x, block, put);

            let crop = &Block::PITCHER_CROP;
            let state = |age, half| PitcherCropLikeProperties { age, half }.to_state_id(crop);
            let bottom = BlockPos::new(x, 95, 10);
            let top = bottom.up();
            let feed = |item: &mut ItemStack, p| {
                BoneMealItem::grow_crop_for(item, &world, &p, Some(player))
            };
            put(bottom.down(), Block::FARMLAND.default_state.id);
            put(bottom, state(2, DoubleBlockHalf::Lower));
            world
                .level
                .light_engine
                .set_block_light_level(&world.level, &bottom, 15)
                .map_err(std::io::Error::other)?;
            // An unrelated lower half above the plant must never be replaced.
            let other = state(0, DoubleBlockHalf::Lower);
            put(top, other);
            assert_eq!(feed(&mut meal, bottom), Some(false));
            assert_eq!(world.get_block_state_id(&top), other);
            assert_eq!(meal.item_count, 5);
            put(top, Block::AIR.default_state.id);
            put(bottom.down().down(), Block::DENY.default_state.id);
            assert_eq!(feed(&mut meal, bottom), None);
            assert_eq!(
                world.get_block_state_id(&bottom),
                state(2, DoubleBlockHalf::Lower)
            );
            assert!(world.get_block_state(&top).is_air());
            assert_eq!(meal.item_count, 5);
            put(bottom.down().down(), Block::ALLOW.default_state.id);
            for (click, age) in [(bottom, 3), (top, 4)] {
                assert_eq!(feed(&mut meal, click), Some(true));
                assert_eq!(
                    world.get_block_state_id(&bottom),
                    state(age, DoubleBlockHalf::Lower)
                );
                assert_eq!(
                    world.get_block_state_id(&top),
                    state(age, DoubleBlockHalf::Upper)
                );
            }
            assert_eq!(meal.item_count, 3);

            let bamboo = BlockPos::new(x, 97, 12);
            put(bamboo.down(), Block::DIRT.default_state.id);
            for i in 0..15 {
                put(bamboo.up_height(i), Block::BAMBOO.default_state.id);
            }
            assert_eq!(feed(&mut meal, bamboo), Some(true));
            let tip = bamboo.up_height(15);
            let grown = world.get_block_state_id(&tip);
            assert_eq!(grown.to_block(), &Block::BAMBOO);
            assert_eq!(BambooLikeProperties::from_state_id(grown).stage, 1);
            assert_eq!(feed(&mut meal, bamboo), Some(false));
            assert!(world.get_block_state(&tip.up()).is_air());
            assert_eq!(meal.item_count, 2);
        }
        assert_eq!(seen.load(Ordering::Relaxed), 2);
        world.players.store(Arc::default());
        java.client
            .java()
            .ok_or_else(|| std::io::Error::other("Java client"))?
            .close();
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    struct MoveTools(Arc<AtomicUsize>);

    impl EventHandler<BlockFertilizeEvent> for MoveTools {
        fn handle_blocking<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut BlockFertilizeEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if let Some(player) = &event.player {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    if event.block_pos.0.x == 9 {
                        player
                            .inventory
                            .set_held_item(ItemStack::new(2, &Item::EMERALD));
                    } else {
                        event.world.set_block_state(
                            &event.block_pos.down().down(),
                            Block::DENY.default_state.id,
                            BlockFlags::NOTIFY_ALL,
                        );
                    }
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_markers_recheck_fertilization_and_protect_neighboring_columns()
    -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        crate::content::install_for_test(&directory)?;
        let (server, world, [bedrock, java], client) = mixed_block_session(&directory).await;
        let seen = Arc::new(AtomicUsize::new(0));
        server.plugin_manager.register::<BlockFertilizeEvent, _>(
            Arc::new(MoveTools(seen.clone())),
            EventPriority::Normal,
            true,
        );
        for (player, x) in [(&bedrock, 9), (&java, 12)] {
            server.permission_manager.set_permission(
                player.gameprofile.id,
                BUILD_MARKER_BYPASS,
                false,
            );
            let pos = BlockPos::new(x, 99, 8);
            world.set_block_state(
                &pos.down(),
                Block::FARMLAND.default_state.id,
                BlockFlags::NOTIFY_ALL,
            );
            world.set_block_state(&pos, Block::WHEAT.default_state.id, BlockFlags::NOTIFY_ALL);
            let mut item = ItemStack::new(3, &Item::BONE_MEAL);
            player.inventory.set_held_item(item.clone());
            assert_eq!(
                BoneMealItem::grow_crop_for(&mut item, &world, &pos, Some(player)),
                None
            );
            assert_eq!(
                world.get_block_state_id(&pos),
                Block::WHEAT.default_state.id
            );
            assert_eq!(item.item_count, 3);
            if x == 9 {
                assert_eq!(player.inventory.held_item().item.id, Item::EMERALD.id);
            } else {
                assert_eq!(world.get_block(&pos.down().down()).id, Block::DENY.id);
            }
        }
        assert_eq!(seen.load(Ordering::Relaxed), 2);

        let trunk = BlockPos::new(10, 100, 10);
        let crown = BlockPos::new(11, 100, 10);
        world.set_block_state(
            &crown.down(),
            Block::DENY.default_state.id,
            BlockFlags::NOTIFY_ALL,
        );
        let changes = vec![
            (trunk, Block::OAK_LOG.default_state.id),
            (crown, Block::OAK_LEAVES.default_state.id),
        ];
        for player in [&java, &bedrock] {
            assert!(!apply_growth_changes(&world, Some(player), changes.clone()));
            assert!(world.get_block_state(&trunk).is_air());
            assert!(world.get_block_state(&crown).is_air());
        }
        assert!(apply_growth_changes(&world, None, changes));
        assert_eq!(world.get_block(&trunk).id, Block::OAK_LOG.id);
        assert_eq!(world.get_block(&crown).id, Block::OAK_LEAVES.id);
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

use super::poi;
use rustc_hash::FxHashSet;
use sculith_data::{
    Block, BlockDirection, BlockState, BlockStateId,
    block_properties::{HorizontalAxis, NetherPortalLikeProperties},
    tag,
    tag::Taggable,
};
use sculith_util::math::{
    boundingbox::EntityDimensions, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use sculith_world::{
    chunk::{BlockChange, ChunkHeightmapType},
    level::LoadedColumns,
    world::BlockFlags,
};
use std::sync::Arc;

use crate::entity::player::{ItemUseSnapshot, Player};
use crate::plugin::api::events::world::portal_create::{PortalCreateEvent, PortalType};
use crate::world::World;

const SEARCH_RADIUS_NETHER: i32 = 16;
const SEARCH_RADIUS_OVERWORLD: i32 = 128;
// The reverse search covers 128 Overworld blocks, or 16 blocks in the Nether.
const CREATION_RADIUS: i32 = 16;

#[derive(Debug, Clone)]
pub struct PortalSearchResult {
    pub lower_corner: BlockPos,
    pub axis: HorizontalAxis,
    pub width: u32,
    pub height: u32,
}

impl PortalSearchResult {
    pub(super) const fn new_frame(lower_corner: BlockPos, axis: HorizontalAxis) -> Self {
        Self {
            lower_corner,
            axis,
            width: NetherPortal::MIN_WIDTH,
            height: NetherPortal::MIN_HEIGHT,
        }
    }

    #[must_use]
    pub fn get_teleport_position(&self) -> Vector3<f64> {
        let x = f64::from(self.lower_corner.0.x);
        let y = f64::from(self.lower_corner.0.y);
        let z = f64::from(self.lower_corner.0.z);

        match self.axis {
            HorizontalAxis::X => Vector3::new(x + f64::from(self.width) / 2.0, y, z + 0.5),
            HorizontalAxis::Z => Vector3::new(x + 0.5, y, z + f64::from(self.width) / 2.0),
        }
    }

    /// Calculates the yaw adjustment when teleporting between portals with different axes.
    /// Returns the new yaw value for the entity.
    #[must_use]
    pub fn calculate_teleport_yaw(
        &self,
        current_yaw: f32,
        source_axis: Option<HorizontalAxis>,
    ) -> f32 {
        let Some(src_axis) = source_axis else {
            return current_yaw;
        };

        if src_axis == self.axis {
            return current_yaw;
        }

        // Axis changed, rotate yaw by 90 degrees
        // X axis portal faces East/West, Z axis portal faces North/South
        match (src_axis, self.axis) {
            (HorizontalAxis::X, HorizontalAxis::Z) => current_yaw + 90.0,
            (HorizontalAxis::Z, HorizontalAxis::X) => current_yaw - 90.0,
            _ => current_yaw,
        }
    }

    #[must_use]
    pub fn entity_pos_in_portal(
        &self,
        entity_pos: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        let portal_width = f64::from(self.width) - f64::from(dimensions.width);
        let portal_height = f64::from(self.height) - f64::from(dimensions.height);
        let lower = self.lower_corner.0;

        let axis_progress = if portal_width > 0.0 {
            let axis_coord = match self.axis {
                HorizontalAxis::X => entity_pos.x,
                HorizontalAxis::Z => entity_pos.z,
            };
            let lower_axis = match self.axis {
                HorizontalAxis::X => f64::from(lower.x),
                HorizontalAxis::Z => f64::from(lower.z),
            };
            let offset = axis_coord - (lower_axis + f64::from(dimensions.width) / 2.0);
            (offset / portal_width).clamp(0.0, 1.0)
        } else {
            0.5
        };

        let y_progress = if portal_height > 0.0 {
            let offset = entity_pos.y - f64::from(lower.y);
            (offset / portal_height).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let perp_offset = match self.axis {
            HorizontalAxis::X => entity_pos.z - (f64::from(lower.z) + 0.5),
            HorizontalAxis::Z => entity_pos.x - (f64::from(lower.x) + 0.5),
        };
        // Clamp perpendicular offset to keep exit position within portal bounds
        // (prevents spawning inside solid blocks next to the portal)
        let perp_offset = perp_offset.clamp(-0.5, 0.5);

        Vector3::new(axis_progress, y_progress, perp_offset)
    }

    #[must_use]
    pub fn calculate_exit_position(
        &self,
        relative_pos: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        let portal_width = f64::from(self.width) - f64::from(dimensions.width);
        let portal_height = f64::from(self.height) - f64::from(dimensions.height);
        let lower = self.lower_corner.0;

        let axis_offset = if portal_width > 0.0 {
            relative_pos
                .x
                .mul_add(portal_width, f64::from(dimensions.width) / 2.0)
        } else {
            f64::from(self.width) / 2.0
        };

        let y_offset = if portal_height > 0.0 {
            relative_pos.y * portal_height
        } else {
            0.0
        };

        match self.axis {
            HorizontalAxis::X => Vector3::new(
                f64::from(lower.x) + axis_offset,
                f64::from(lower.y) + y_offset,
                f64::from(lower.z) + 0.5 + relative_pos.z,
            ),
            HorizontalAxis::Z => Vector3::new(
                f64::from(lower.x) + 0.5 + relative_pos.z,
                f64::from(lower.y) + y_offset,
                f64::from(lower.z) + axis_offset,
            ),
        }
    }

    pub fn find_open_position(
        &self,
        world: &Arc<World>,
        fallback: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        Self::find_clear_position(fallback, dimensions, |pos| {
            world.get_block_state(&pos).is_solid_block()
        })
    }

    // Apply the same collision search before committing a frame. Its interior
    // will be clear, but the surrounding obsidian may displace a wide traveler.
    fn prospective_exit(
        &self,
        world: &World,
        relative: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        let fallback = self.calculate_exit_position(relative, dimensions);
        let width = self.width as i32;
        let height = self.height as i32;
        Self::find_clear_position(fallback, dimensions, |pos| {
            let delta = pos.0 - self.lower_corner.0;
            let (along, across) = match self.axis {
                HorizontalAxis::X => (delta.x, delta.z),
                HorizontalAxis::Z => (delta.z, delta.x),
            };
            if across == 0 && (-1..=width).contains(&along) && (-1..=height).contains(&delta.y) {
                along == -1 || along == width || delta.y == -1 || delta.y == height
            } else {
                world.get_block_state(&pos).is_solid_block()
            }
        })
    }

    fn find_clear_position(
        fallback: Vector3<f64>,
        dimensions: &EntityDimensions,
        is_solid: impl Fn(BlockPos) -> bool,
    ) -> Vector3<f64> {
        if dimensions.width > 4.0 || dimensions.height > 4.0 {
            return fallback;
        }

        let half_height = f64::from(dimensions.height) / 2.0;
        let check_pos = Vector3::new(fallback.x, fallback.y + half_height, fallback.z);

        if Self::is_position_clear(check_pos, dimensions, &is_solid) {
            return fallback;
        }

        let search_radius = 1.0;
        let step = 0.5;

        let mut best_pos = fallback;
        let mut best_dist = f64::MAX;

        let mut dx = -search_radius;
        while dx <= search_radius {
            let mut dz = -search_radius;
            while dz <= search_radius {
                let test_pos = Vector3::new(check_pos.x + dx, check_pos.y, check_pos.z + dz);
                if Self::is_position_clear(test_pos, dimensions, &is_solid) {
                    let dist = dx * dx + dz * dz;
                    if dist < best_dist {
                        best_dist = dist;
                        best_pos = Vector3::new(test_pos.x, fallback.y, test_pos.z);
                    }
                }
                dz += step;
            }
            dx += step;
        }

        best_pos
    }

    fn is_position_clear(
        center: Vector3<f64>,
        dimensions: &EntityDimensions,
        is_solid: &impl Fn(BlockPos) -> bool,
    ) -> bool {
        let half_width = f64::from(dimensions.width) / 2.0;
        let height = f64::from(dimensions.height);

        // Calculate the bounding box in block coordinates
        let min_x = (center.x - half_width).floor() as i32;
        let max_x = (center.x + half_width).floor() as i32;
        let min_y = (center.y - height / 2.0).floor() as i32;
        let max_y = (center.y + height / 2.0).floor() as i32;
        let min_z = (center.z - half_width).floor() as i32;
        let max_z = (center.z + half_width).floor() as i32;

        // Check ALL blocks that overlap with the entity bounding box
        for x in min_x..=max_x {
            for y in min_y..=max_y {
                for z in min_z..=max_z {
                    let block_pos = BlockPos(Vector3::new(x, y, z));
                    if is_solid(block_pos) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

pub struct NetherPortal {
    axis: HorizontalAxis,
    found_portal_blocks: u32,
    negative_direction: BlockDirection,
    lower_conor: BlockPos,
    width: u32,
    height: u32,
}

impl NetherPortal {
    const MIN_WIDTH: u32 = 2;
    const MAX_WIDTH: u32 = 21;
    const MAX_HEIGHT: u32 = 21;
    const MIN_HEIGHT: u32 = 3;
    const FRAME_BLOCK: Block = Block::OBSIDIAN;

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width >= Self::MIN_WIDTH
            && self.width <= Self::MAX_WIDTH
            && self.height >= Self::MIN_HEIGHT
            && self.height <= Self::MAX_HEIGHT
    }

    #[must_use]
    pub const fn was_already_valid(&self) -> bool {
        self.is_valid() && self.found_portal_blocks == self.width * self.height
    }

    #[must_use]
    pub const fn lower_corner(&self) -> BlockPos {
        self.lower_conor
    }

    #[must_use]
    pub const fn axis(&self) -> HorizontalAxis {
        self.axis
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    fn state_id(&self) -> BlockStateId {
        let mut props = NetherPortalLikeProperties::default(&Block::NETHER_PORTAL);
        props.axis = self.axis;
        props.to_state_id(&Block::NETHER_PORTAL)
    }

    fn cell(&self, column: i32, row: i32) -> BlockPos {
        self.lower_conor
            .offset_dir(BlockDirection::Up.to_offset(), row)
            .offset_dir(self.negative_direction.to_offset(), column)
    }

    fn interior(&self) -> impl Iterator<Item = BlockPos> {
        BlockPos::iterate(
            self.lower_conor,
            self.cell(self.width as i32 - 1, self.height as i32 - 1),
        )
    }

    fn frame(&self) -> Vec<(BlockPos, BlockStateId)> {
        let (width, height) = (self.width as i32, self.height as i32);
        // Corners are optional and may be a different material.
        let rim = (0..width)
            .flat_map(|x| [self.cell(x, -1), self.cell(x, height)])
            .chain((0..height).flat_map(|y| [self.cell(-1, y), self.cell(width, y)]));
        rim.map(|pos| (pos, Self::FRAME_BLOCK.default_state.id))
            .collect()
    }

    /// Commit directly to portal states. Placing an intermediate fire block
    /// would invoke the unowned fire callback and lose the player's build rules.
    pub(crate) fn try_create_from_item(
        &self,
        world: &Arc<World>,
        player: &Player,
        ignition: BlockPos,
        previous: BlockStateId,
    ) -> bool {
        if !self.is_valid() || self.found_portal_blocks != 0 || !Arc::ptr_eq(world, &player.world())
        {
            return false;
        }
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let replacement = self.state_id();
        let mut changes = Vec::with_capacity((self.width * self.height) as usize);
        for position in self.interior() {
            let Some(expected) = world.get_block_state_id_if_loaded(&position) else {
                return false;
            };
            if !expected.to_state().is_air()
                && !expected.to_block().has_tag(&tag::Block::MINECRAFT_FIRE)
            {
                return false;
            }
            let Some(access) = world.item_build_access(player, position) else {
                return false;
            };
            changes.push(BlockChange {
                position,
                expected,
                replacement,
                access,
            });
        }
        if !changes
            .iter()
            .any(|c| c.position == ignition && c.expected == previous)
        {
            return false;
        }
        let guards = self.frame();
        if server.plugin_manager.has_handlers::<PortalCreateEvent>() {
            if !ItemUseSnapshot::check_block_hook(world, player, |_| {
                let mut event = PortalCreateEvent::new(ignition, PortalType::Nether);
                server.plugin_manager.fire_blocking(&server, &mut event);
                !event.cancelled
            }) {
                return false;
            }
            // A listener can change a role or a marker without changing the frame.
            for change in &mut changes {
                let Some(access) = world.item_build_access(player, change.position) else {
                    return false;
                };
                change.access = access;
            }
        }
        if !world.level.try_change_block_group(&changes, &guards) {
            return false;
        }
        for change in changes {
            // on_block_state_set also registers the point of interest.
            world.on_block_state_set(
                &change.position,
                change.expected,
                replacement,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
            );
        }
        true
    }

    pub fn create(&self, world: &Arc<World>) {
        let state = self.state_id();
        for pos in self.interior() {
            world.set_block_state(
                &pos,
                state,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
            );
            world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .add_portal(pos);
        }
    }

    pub fn get_new_portal(
        world: &World,
        pos: &BlockPos,
        first_axis: HorizontalAxis,
    ) -> Option<Self> {
        if let Some(portal) = Self::get_on_axis(world, pos, first_axis)
            && portal.is_valid()
            && portal.found_portal_blocks == 0
        {
            return Some(portal);
        }
        let next_axis = if first_axis == HorizontalAxis::X {
            HorizontalAxis::Z
        } else {
            HorizontalAxis::X
        };
        if let Some(portal) = Self::get_on_axis(world, pos, next_axis)
            && portal.is_valid()
            && portal.found_portal_blocks == 0
        {
            return Some(portal);
        }
        None
    }

    pub fn get_on_axis(world: &World, pos: &BlockPos, axis: HorizontalAxis) -> Option<Self> {
        let (block, state) = world.get_block_and_state(pos);
        if block == &Block::NETHER_PORTAL {
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            if props.axis != axis {
                return None;
            }
        }
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South
        };
        let cornor = Self::get_lower_cornor(world, direction, pos, axis)?;
        let width = Self::get_width(world, &cornor, direction, axis);
        if !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&width) {
            return None;
        }
        let mut found_portal_blocks = 0;
        let height = Self::get_height(
            world,
            &cornor,
            direction,
            width,
            &mut found_portal_blocks,
            axis,
        )?;
        Some(Self {
            axis,
            found_portal_blocks,
            negative_direction: direction,
            lower_conor: cornor,
            width,
            height,
        })
    }

    fn get_lower_cornor(
        world: &World,
        direction: BlockDirection,
        pos: &BlockPos,
        axis: HorizontalAxis,
    ) -> Option<BlockPos> {
        let limit_y = pos.0.y - Self::MAX_HEIGHT as i32;
        let mut pos = *pos;
        while pos.0.y > limit_y {
            let (block, state) = world.get_block_and_state(&pos.down());
            if !Self::valid_state_inside_portal(block, state, axis) {
                break;
            }
            pos = pos.down();
        }
        let neg_dir = direction.opposite();
        let width = (Self::get_width(world, &pos, neg_dir, axis) as i32) - 1;
        if width < 0 {
            return None;
        }
        Some(pos.offset_dir(neg_dir.to_offset(), width))
    }

    fn get_width(
        world: &World,
        original_lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        axis: HorizontalAxis,
    ) -> u32 {
        let mut lower_corner;
        for i in 0..=Self::MAX_WIDTH {
            lower_corner = original_lower_corner.offset_dir(negative_dir.to_offset(), i as i32);
            let (block, block_state) = world.get_block_and_state(&lower_corner);
            if !Self::valid_state_inside_portal(block, block_state, axis) {
                if &Self::FRAME_BLOCK != block {
                    break;
                }
                return i;
            }
            let block = world.get_block(&lower_corner.down());
            if &Self::FRAME_BLOCK != block {
                break;
            }
        }
        0
    }

    fn get_height(
        world: &World,
        lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        width: u32,
        found_portal_blocks: &mut u32,
        axis: HorizontalAxis,
    ) -> Option<u32> {
        let height = Self::get_potential_height(
            world,
            lower_corner,
            negative_dir,
            width,
            found_portal_blocks,
            axis,
        );
        if !(Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(&height)
            || !Self::is_horizontal_frame_valid(world, lower_corner, negative_dir, width, height)
        {
            return None;
        }
        Some(height)
    }

    fn get_potential_height(
        world: &World,
        lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        width: u32,
        found_portal_blocks: &mut u32,
        axis: HorizontalAxis,
    ) -> u32 {
        for i in 0..Self::MAX_HEIGHT as i32 {
            let mut pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), i)
                .offset_dir(negative_dir.to_offset(), -1);
            if world.get_block(&pos) != &Self::FRAME_BLOCK {
                return i as u32;
            }

            pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), i)
                .offset_dir(negative_dir.to_offset(), width as i32);
            if world.get_block(&pos) != &Self::FRAME_BLOCK {
                return i as u32;
            }

            for j in 0..width {
                pos = lower_corner
                    .offset_dir(BlockDirection::Up.to_offset(), i)
                    .offset_dir(negative_dir.to_offset(), j as i32);
                let (block, block_state) = world.get_block_and_state(&pos);
                if !Self::valid_state_inside_portal(block, block_state, axis) {
                    return i as u32;
                }
                if block == &Block::NETHER_PORTAL {
                    *found_portal_blocks += 1;
                }
            }
        }
        21
    }

    fn is_horizontal_frame_valid(
        world: &World,
        lower_corner: &BlockPos,
        dir: BlockDirection,
        width: u32,
        height: u32,
    ) -> bool {
        let mut pos;
        for i in 0..width {
            pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), height as i32)
                .offset_dir(dir.to_offset(), i as i32);
            if &Self::FRAME_BLOCK != world.get_block(&pos) {
                return false;
            }
        }
        true
    }

    fn valid_state_inside_portal(block: &Block, state: &BlockState, axis: HorizontalAxis) -> bool {
        if block == &Block::NETHER_PORTAL {
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            props.axis == axis
        } else {
            state.is_air() || block.has_tag(&tag::Block::MINECRAFT_FIRE)
        }
    }

    const fn search_radius(world: &World) -> i32 {
        if world.dimension.has_ceiling {
            SEARCH_RADIUS_NETHER
        } else {
            SEARCH_RADIUS_OVERWORLD
        }
    }

    pub(super) fn search_columns(positions: &[BlockPos]) -> Vec<Vector2<i32>> {
        // The nearest POI might be the only block of a large portal inside
        // the search square. Its far post can be two chunks beyond that POI.
        // Include the possible one-block exit adjustment past the far post.
        let span = Self::MAX_WIDTH as i32 + 1;
        Self::columns_in_strips(positions, &[(span, 4), (4, span)])
    }

    fn columns_in_strips(positions: &[BlockPos], strips: &[(i32, i32)]) -> Vec<Vector2<i32>> {
        let range = |center: i32, radius: i32| {
            (center.saturating_sub(radius) >> 4)..=(center.saturating_add(radius) >> 4)
        };
        let mut columns = FxHashSet::default();
        for pos in positions {
            for &(width, depth) in strips {
                for x in range(pos.0.x, width) {
                    for z in range(pos.0.z, depth) {
                        columns.insert(Vector2::new(x, z));
                    }
                }
            }
        }
        let mut columns: Vec<_> = columns.into_iter().collect();
        columns.sort_unstable_by_key(|pos| (pos.x, pos.y));
        columns
    }

    fn needs_wide_search(world: &World, pos: &BlockPos) -> bool {
        let (block, state) = world.get_block_and_state(pos);
        if block != &Block::NETHER_PORTAL {
            return false;
        }
        let step = match NetherPortalLikeProperties::from_state_id(state.id).axis {
            HorizontalAxis::X => BlockDirection::East,
            HorizontalAxis::Z => BlockDirection::South,
        }
        .to_offset();
        // In any complete wide frame even the last in-range POI has a
        // continuous row of portal blocks leading towards the far post.
        [-1, 1].into_iter().any(|sign| {
            (1..=2).all(|n| world.get_block_state(&pos.offset_dir(step, sign * n)).id == state.id)
        })
    }

    async fn load_search_columns(
        world: &World,
        positions: &[BlockPos],
    ) -> std::io::Result<LoadedColumns> {
        // Four blocks cover both posts of a normal frame and the collision
        // adjustment for travelers up to four blocks wide. Avoid generating
        // distant terrain just to check two ordinary portal blocks.
        let nearby = Self::columns_in_strips(positions, &[(4, 4)]);
        let pinned = world.level.load_columns(nearby).await?;
        if positions.iter().any(|p| Self::needs_wide_search(world, p)) {
            world
                .level
                .load_columns(Self::search_columns(positions))
                .await
        } else {
            Ok(pinned)
        }
    }

    pub async fn search_for_portal(
        world: &Arc<World>,
        target_pos: BlockPos,
    ) -> Option<PortalSearchResult> {
        Self::search_with_columns(world, target_pos).await.ok()?.0
    }

    pub(super) async fn find_or_create(
        world: &Arc<World>,
        target: BlockPos,
        origin: &World,
        source: Option<&PortalSearchResult>,
        relative: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> std::io::Result<(Option<PortalSearchResult>, LoadedColumns)> {
        let existing = Self::search_with_columns(world, target).await?;
        if existing.0.is_some() {
            return Ok(existing);
        }
        drop(existing);

        // Generate terrain in parallel. Two nearby crossings can both miss
        // before generation finishes, then choose different valid build sites.
        let area = Self::creation_chunks(target).collect();
        let columns = world.level.load_columns(area).await?;
        let _builder = world.portal_creation.lock().await;
        let latest = Self::search_with_columns(world, target).await?;
        if latest.0.is_some() {
            return Ok(latest);
        }

        let frame = Self::find_exit_location(world, target, origin, source, relative, dimensions)
            .map(|(pos, axis, fallback)| {
                Self::build_portal_frame(world, pos, axis, fallback);
                PortalSearchResult::new_frame(pos, axis)
            });
        Ok((frame, columns))
    }

    fn portal_snapshot(world: &World, target: BlockPos, radius: i32) -> (Vec<BlockPos>, bool) {
        // Read the queue first. A scan that finishes after we copy the index
        // must not turn a partial result into an apparently complete one.
        let indexed = world
            .poi_chunk_receiver
            .try_lock()
            .is_ok_and(|queue| queue.is_empty());
        let mut storage = world
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let positions = storage.get_in_square(target, radius, Some(poi::POI_TYPE_NETHER_PORTAL));
        (positions, indexed)
    }

    fn include_pending_portals(
        world: &World,
        target: BlockPos,
        radius: i32,
        positions: &mut Vec<BlockPos>,
    ) {
        // A partially indexed area may already have a farther portal. Never
        // drain the world's scan queue or generate the entire search square.
        let mut seen: FxHashSet<_> = positions.iter().copied().collect();
        let range = |center: i32| {
            (center.saturating_sub(radius) >> 4)..=(center.saturating_add(radius) >> 4)
        };
        for x in range(target.0.x) {
            for z in range(target.0.z) {
                let column = Vector2::new(x, z);
                let Some(chunk) = world
                    .level
                    .loaded_chunks
                    .get(&column)
                    .map(|entry| entry.value().clone())
                else {
                    continue;
                };
                crate::world::poi_scan::loaded_portals(&chunk, |pos| {
                    if pos.0.x.abs_diff(target.0.x) <= radius as u32
                        && pos.0.z.abs_diff(target.0.z) <= radius as u32
                        && seen.insert(pos)
                    {
                        positions.push(pos);
                    }
                });
            }
        }
    }

    async fn search_with_columns(
        world: &Arc<World>,
        target_pos: BlockPos,
    ) -> std::io::Result<(Option<PortalSearchResult>, LoadedColumns)> {
        tracing::debug!(
            "Searching for portal in {:?} around {:?}",
            world.dimension.minecraft_name,
            target_pos
        );
        let min_y = world.min_y;
        let max_y = min_y + world.dimension.height - 1;

        let search_radius = Self::search_radius(world);

        let (mut portal_positions, indexed) =
            Self::portal_snapshot(world, target_pos, search_radius);
        if !indexed || portal_positions.is_empty() {
            Self::include_pending_portals(world, target_pos, search_radius, &mut portal_positions);
        }
        let columns = Self::load_search_columns(world, &portal_positions).await?;

        let worldborder = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let target = target_pos.0.to_f64();
        let mut closest = (f64::INFINITY, i32::MAX);
        let mut best = None;

        for pos in portal_positions {
            if pos.0.y < min_y || pos.0.y > max_y {
                continue;
            }

            if !worldborder.contains_block(pos.0.x, pos.0.z) {
                continue;
            }

            // Both tie breakers refer to the portal block, even when the
            // bottom of a taller frame sits below the other exit.
            let key = (target.squared_distance_to_vec(&pos.0.to_f64()), pos.0.y);
            if key >= closest {
                continue;
            }
            let (block, state) = world.get_block_and_state(&pos);
            if block != &Block::NETHER_PORTAL {
                continue;
            }
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            let axis = props.axis;

            if let Some(portal) = Self::get_on_axis(world, &pos, axis)
                && portal.was_already_valid()
            {
                closest = key;
                best = Some(PortalSearchResult {
                    lower_corner: portal.lower_conor,
                    axis: portal.axis,
                    width: portal.width,
                    height: portal.height,
                });
            }
        }

        Ok((best, columns))
    }

    pub(super) fn creation_chunks(target: BlockPos) -> impl Iterator<Item = Vector2<i32>> {
        // Include the frame and the two access strips at both ends of the search.
        let chunks = |coord: i32| {
            ((coord - CREATION_RADIUS - 1) >> 4)..=((coord + CREATION_RADIUS + 2) >> 4)
        };
        chunks(target.0.x).flat_map(move |x| chunks(target.0.z).map(move |z| Vector2::new(x, z)))
    }

    // Existing portals always use the ordinary POI search. Only newly built
    // frames need this check: a 16-block corner offset can exceed 128 blocks
    // on the way back, especially if the traveler re-enters at a different spot.
    pub(super) fn find_exit_location(
        world: &Arc<World>,
        target: BlockPos,
        origin: &World,
        source: Option<&PortalSearchResult>,
        relative: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Option<(BlockPos, HorizontalAxis, bool)> {
        let Some(source) = source else {
            return Self::find_safe_location(world, target, HorizontalAxis::X);
        };

        let scale = world.dimension.coordinate_scale / origin.dimension.coordinate_scale;
        let radius = Self::search_radius(origin);
        let corner = source.lower_corner.0;
        // Each column of the source interior has a POI. Reaching any one is sufficient.
        let span = source.width.saturating_sub(1) as i32;
        let (dx, dz) = match source.axis {
            HorizontalAxis::X => (span, 0),
            HorizontalAxis::Z => (0, span),
        };
        let range_x = corner.x - radius..=corner.x + dx + radius;
        let range_z = corner.z - radius..=corner.z + dz + radius;
        // Snapshot the return clamp before taking the other world's border lock.
        let (min, max) = {
            let border = origin
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                border.clamp_block(i32::MIN, i32::MIN),
                border.clamp_block(i32::MAX, i32::MAX),
            )
        };
        let reaches_source = |position: Vector3<f64>| {
            let x = ((position.x * scale).floor() as i32).clamp(min.0, max.0);
            let z = ((position.z * scale).floor() as i32).clamp(min.1, max.1);
            range_x.contains(&x) && range_z.contains(&z)
        };
        // Obsidian bounds movement along the opening. Across it, touching a
        // portal block with either edge of the bounding box starts a return.
        // Scaling, flooring and border clamping preserve order on both axes.
        let contact = 0.5 + f64::from(dimensions.width) / 2.0;
        let first = Vector3::new(0.0, 0.0, -contact);
        let last = Vector3::new(1.0, 0.0, contact);
        Self::find_safe_location_if(world, target, source.axis, |pos| {
            let frame = PortalSearchResult::new_frame(pos, source.axis);
            reaches_source(frame.calculate_exit_position(first, dimensions))
                && reaches_source(frame.calculate_exit_position(last, dimensions))
                && reaches_source(frame.prospective_exit(world, relative, dimensions))
        })
    }

    pub fn find_safe_location(
        world: &Arc<World>,
        target_pos: BlockPos,
        axis: HorizontalAxis,
    ) -> Option<(BlockPos, HorizontalAxis, bool)> {
        Self::find_safe_location_if(world, target_pos, axis, |_| true)
    }

    fn find_safe_location_if(
        world: &Arc<World>,
        target_pos: BlockPos,
        axis: HorizontalAxis,
        can_return: impl Fn(BlockPos) -> bool,
    ) -> Option<(BlockPos, HorizontalAxis, bool)> {
        tracing::debug!(
            "Finding safe location for portal in {:?} around {:?}",
            world.dimension.minecraft_name,
            target_pos
        );
        let min_y = world.min_y;
        let max_y = min_y + world.dimension.height - 1;
        let worldborder = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let top_y_limit = (min_y + world.dimension.logical_height - 1).min(max_y);

        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };

        let mut ideal_pos: Option<(BlockPos, f64)> = None;
        let mut acceptable_pos: Option<(BlockPos, f64)> = None;

        for offset_x in -CREATION_RADIUS..=CREATION_RADIUS {
            for offset_z in -CREATION_RADIUS..=CREATION_RADIUS {
                let check_x = target_pos.0.x + offset_x;
                let check_z = target_pos.0.z + offset_z;

                if !worldborder.contains_block(check_x, check_z) {
                    continue;
                }

                let offset_pos = BlockPos(Vector3::new(check_x, 0, check_z))
                    .offset_dir(direction.to_offset(), 1);
                if !worldborder.contains_block(offset_pos.0.x, offset_pos.0.z) {
                    continue;
                }

                let heightmap_y = world.get_heightmap_height(
                    ChunkHeightmapType::MotionBlocking,
                    check_x,
                    check_z,
                );
                // This heightmap stores the highest occupied block, not the air above it.
                let mut y = (heightmap_y + 1).min(top_y_limit);
                while y >= min_y {
                    let pos = BlockPos(Vector3::new(check_x, y, check_z));
                    let state = world.get_block_state(&pos);

                    if Self::is_valid_portal_air(state) {
                        let mut bottom_y = y;
                        while bottom_y > min_y {
                            let below = BlockPos(Vector3::new(check_x, bottom_y - 1, check_z));
                            let below_state = world.get_block_state(&below);
                            if !Self::is_valid_portal_air(below_state) {
                                break;
                            }
                            bottom_y -= 1;
                        }

                        let floor_pos = BlockPos::new(check_x, bottom_y, check_z);
                        if bottom_y > min_y
                            && bottom_y + 3 <= top_y_limit
                            && Self::is_valid_portal_pos(world, floor_pos, axis, 0)
                        {
                            let distance = f64::from(
                                target_pos.0.squared_distance_to(check_x, bottom_y, check_z),
                            );
                            let is_ideal = Self::is_valid_portal_pos(world, floor_pos, axis, -1)
                                && Self::is_valid_portal_pos(world, floor_pos, axis, 1);
                            let best = if is_ideal {
                                &mut ideal_pos
                            } else {
                                &mut acceptable_pos
                            };
                            if best.as_ref().is_none_or(|p| distance < p.1) && can_return(floor_pos)
                            {
                                *best = Some((floor_pos, distance));
                            }
                        }
                        y = bottom_y - 1;
                    } else {
                        y -= 1;
                    }
                }
            }
        }

        if let Some((pos, _)) = ideal_pos.or(acceptable_pos) {
            return Some((pos, axis, false));
        }

        let lowest = (min_y + 1).max(70);
        let highest = top_y_limit - 9;
        if lowest > highest {
            return None;
        }
        let y = target_pos.0.y.clamp(lowest, highest);
        let fallback = target_pos.offset_dir(direction.to_offset(), -1);
        let (x, z) = worldborder.clamp_block(fallback.0.x, fallback.0.z);
        Some((BlockPos::new(x, y, z), axis, true))
    }

    const fn is_valid_portal_air(state: &BlockState) -> bool {
        state.replaceable() && !state.is_liquid()
    }

    fn is_valid_portal_pos(
        world: &Arc<World>,
        floor_pos: BlockPos,
        axis: HorizontalAxis,
        perpendicular_offset: i32,
    ) -> bool {
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };
        let perpendicular = if axis == HorizontalAxis::X {
            BlockDirection::South // Fixed: East.rotateYClockwise()
        } else {
            BlockDirection::West // Fixed: South.rotateYClockwise()
        };

        for portal_dir in -1..3 {
            for height in -1..4 {
                let pos = floor_pos
                    .offset_dir(direction.to_offset(), portal_dir)
                    .offset_dir(perpendicular.to_offset(), perpendicular_offset)
                    .offset_dir(BlockDirection::Up.to_offset(), height);

                let state = world.get_block_state(&pos);

                if height < 0 {
                    if !state.is_solid_block() {
                        return false;
                    }
                } else if !Self::is_valid_portal_air(state) {
                    return false;
                }
            }
        }

        true
    }

    pub fn build_portal_frame(
        world: &Arc<World>,
        lower_corner: BlockPos,
        axis: HorizontalAxis,
        is_fallback: bool,
    ) {
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };
        let perpendicular = if axis == HorizontalAxis::X {
            BlockDirection::South // Fixed: East.rotateYClockwise()
        } else {
            BlockDirection::West // Fixed: South.rotateYClockwise()
        };

        let obsidian_state = Block::OBSIDIAN.default_state.id;
        let air_state = Block::AIR.default_state.id;

        if is_fallback {
            // Clear area around the portal matching vanilla exactly:
            // perpendicular: -1, 0, 1 (3 blocks)
            // portal_dir: 0, 1 (2 blocks - portal interior only)
            // height: -1, 0, 1, 2 (4 blocks)
            for perp in -1..2 {
                for portal_dir in 0..2 {
                    for height in -1..3 {
                        let pos = lower_corner
                            .offset_dir(direction.to_offset(), portal_dir)
                            .offset_dir(perpendicular.to_offset(), perp)
                            .offset_dir(BlockDirection::Up.to_offset(), height);

                        let state = if height < 0 {
                            obsidian_state
                        } else {
                            air_state
                        };
                        world.set_block_state(&pos, state, BlockFlags::NOTIFY_ALL);
                    }
                }
            }
        }

        for portal_dir in -1..3 {
            for height in -1..4 {
                if portal_dir == -1 || portal_dir == 2 || height == -1 || height == 3 {
                    let pos = lower_corner
                        .offset_dir(direction.to_offset(), portal_dir)
                        .offset_dir(BlockDirection::Up.to_offset(), height);
                    world.set_block_state(&pos, obsidian_state, BlockFlags::NOTIFY_ALL);
                }
            }
        }

        let mut props = NetherPortalLikeProperties::default(&Block::NETHER_PORTAL);
        props.axis = axis;
        let portal_state = props.to_state_id(&Block::NETHER_PORTAL);

        for x in 0..2 {
            for y in 0..3 {
                let pos = lower_corner
                    .offset_dir(direction.to_offset(), x)
                    .offset_dir(BlockDirection::Up.to_offset(), y);
                world.set_block_state(
                    &pos,
                    portal_state,
                    BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
                );
                world
                    .portal_poi
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .add_portal(pos);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_search_covers_the_far_post_beyond_the_last_in_range_block() {
        let edge = BlockPos::new(-1, 80, 16);
        let columns = NetherPortal::search_columns(&[edge, edge.up()]);
        assert!(columns.contains(&Vector2::new(1, 1)));
        assert!(columns.contains(&Vector2::new(-1, -1)));
        assert!(columns.contains(&Vector2::new(-2, 0)));
        assert!(columns.contains(&Vector2::new(0, 2)));
        assert_eq!(columns, NetherPortal::search_columns(&[edge]));
    }

    #[tokio::test]
    async fn equally_distant_exits_compare_portal_cells_before_frame_floors()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::portal::roundtrip::preload;
        use std::time::Duration;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let tall = BlockPos::new(5, 74, 8);
        let short = BlockPos::new(-5, 75, 8);
        for (corner, height) in [(tall, 7), (short, 3)] {
            preload(&world, corner);
            let portal = NetherPortal {
                axis: HorizontalAxis::X,
                found_portal_blocks: 0,
                negative_direction: BlockDirection::East,
                lower_conor: corner,
                width: 2,
                height,
            };
            for (pos, state) in portal.frame() {
                world.set_block_state(&pos, state, BlockFlags::empty());
            }
            portal.create(&world);
        }

        // At y=80 both closest cells are five blocks away. The short
        // frame reaches y=77 at x=-4, the tall one reaches y=80 at x=5.
        for (y, expected) in [(80, short), (81, tall), (79, short)] {
            let target = BlockPos::new(0, y, 8);
            let search = NetherPortal::search_for_portal(&world, target);
            let found = tokio::time::timeout(Duration::from_secs(2), search).await?;
            assert_eq!(found.map(|p| p.lower_corner), Some(expected));
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_loaded_portal_beats_a_farther_indexed_frame_before_the_next_scan()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_world::chunk::ChunkData;
        use std::time::Duration;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let near = BlockPos::new(-8, 80, 8);
        let far = BlockPos::new(88, 80, 8);
        let target = BlockPos::new(0, 80, 8);
        for corner in [near, far] {
            let column = corner.chunk_position();
            world
                .level
                .loaded_chunks
                .insert(column, ChunkData::empty_sync(column.x, column.y));
            NetherPortal::build_portal_frame(&world, corner, HorizontalAxis::X, false);
        }
        // Only the farther frame was in the saved index. The loader has
        // just exposed the nearer terrain and queued its normal POI scan.
        let mut storage = poi::PortalPoiStorage::new(folder.path().join("partial"));
        storage.add_portal(far);
        *world.portal_poi.lock().map_err(|_| "busy POI index")? = storage;
        let column = near.chunk_position();
        let loaded = world
            .level
            .loaded_chunks
            .get(&column)
            .ok_or("missing terrain")?
            .value()
            .clone();
        world
            .level
            .chunk_listener
            .process_new_chunk(column, &loaded);
        let resident = world.level.loaded_chunk_count();
        let radius = NetherPortal::search_radius(&world);
        let (mut snapshot, indexed) = NetherPortal::portal_snapshot(&world, target, radius);
        assert!(!indexed);
        assert_eq!(snapshot, [far]);
        for _ in 0..2 {
            let search = NetherPortal::search_for_portal(&world, target);
            let found = tokio::time::timeout(Duration::from_secs(2), search).await?;
            assert_eq!(found.map(|frame| frame.lower_corner), Some(near));
            assert_eq!(world.level.loaded_chunk_count(), resident);
            world.process_poi_chunks();
        }
        // A concurrent search may still have the older index after the scan.
        let (current, indexed) = NetherPortal::portal_snapshot(&world, target, radius);
        assert!(indexed && current.contains(&near));
        NetherPortal::include_pending_portals(&world, target, radius, &mut snapshot);
        assert!(snapshot.contains(&near));
        assert_eq!(world.level.loaded_chunk_count(), resident);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn ordinary_portal_return_stays_in_the_loaded_column()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_world::chunk::ChunkData;
        use std::time::Duration;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let center = BlockPos::new(8, 80, 8);
        world
            .level
            .loaded_chunks
            .insert(center.chunk_position(), ChunkData::empty_sync(0, 0));
        NetherPortal::build_portal_frame(&world, center, HorizontalAxis::X, false);
        let search = NetherPortal::search_for_portal(&world, center);
        let found = tokio::time::timeout(Duration::from_secs(2), search).await?;
        assert_eq!(found.map(|p| (p.lower_corner, p.width)), Some((center, 2)));
        for pos in NetherPortal::search_columns(&[center, center.east()]) {
            let loaded = world.level.is_chunk_loaded(&pos);
            assert_eq!(loaded, pos == center.chunk_position());
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_single_in_range_portal_column_finds_both_maximum_width_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::portal::roundtrip::preload;
        use std::time::Duration;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        for (axis, direction, at) in [
            (HorizontalAxis::X, BlockDirection::East, -1),
            (HorizontalAxis::Z, BlockDirection::South, 511),
        ] {
            let edge = BlockPos::new(at, 80, at);
            let portal = NetherPortal {
                axis,
                found_portal_blocks: 0,
                negative_direction: direction,
                lower_conor: edge,
                width: NetherPortal::MAX_WIDTH,
                height: 3,
            };
            preload(&world, edge);
            for (pos, state) in portal.frame() {
                world.set_block_state(&pos, state, BlockFlags::empty());
            }
            portal.create(&world);
            let far = portal.cell(20, 0);
            preload(&world, far);
            let radius = SEARCH_RADIUS_OVERWORLD;
            for (pos, offset) in [(edge, -radius), (far, radius)] {
                assert!(NetherPortal::needs_wide_search(&world, &pos));
                let target = pos.offset_dir(direction.to_offset(), offset);
                let search = NetherPortal::search_for_portal(&world, target);
                let found = tokio::time::timeout(Duration::from_secs(2), search).await?;
                assert_eq!(
                    found.map(|p| (p.lower_corner, p.width, p.axis)),
                    Some((edge, NetherPortal::MAX_WIDTH, axis))
                );
            }
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn creation_loads_frame_edges_across_negative_chunk_boundaries() {
        let target = BlockPos::new(-16, 78, -1);
        let chunks: Vec<_> = NetherPortal::creation_chunks(target).collect();
        assert!(chunks.contains(&Vector2::new(-3, -2)));
        assert!(chunks.contains(&Vector2::new(0, 1)));
        assert_eq!(chunks.len(), 16);
    }

    #[tokio::test]
    async fn portal_creation_uses_the_surface_and_stays_in_reverse_search_range()
    -> Result<(), Box<dyn std::error::Error>> {
        use sculith_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        for x in -3..=2 {
            for z in -1..=1 {
                world
                    .level
                    .loaded_chunks
                    .entry(Vector2::new(x, z))
                    .or_insert_with(|| ChunkData::empty_sync(x, z));
            }
        }
        let target = BlockPos::new(-10, 80, 8);
        let axis = HorizontalAxis::Z;
        let platform = |center: i32| {
            for x in center - 1..=center + 1 {
                for z in 7..=10 {
                    let pos = BlockPos::new(x, 79, z);
                    world.set_block_state(&pos, Block::STONE.default_state.id, BlockFlags::empty());
                }
            }
        };
        // A site 20 Nether blocks away would send a returning player 160 blocks off.
        platform(10);
        let find = || NetherPortal::find_safe_location(&world, target, axis);
        assert!(find().is_some_and(|(_, _, fallback)| fallback));
        platform(6);
        let corner = BlockPos::new(6, 80, 8);
        assert_eq!(find(), Some((corner, axis, false)));
        NetherPortal::build_portal_frame(&world, corner, axis, false);
        let exit = NetherPortal::search_for_portal(&world, target).await;
        assert_eq!(exit.map(|p| (p.lower_corner, p.axis)), Some((corner, axis)));
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn largest_portal_guards_all_four_sides_without_corners_on_both_axes() {
        for (axis, direction) in [
            (HorizontalAxis::X, BlockDirection::East),
            (HorizontalAxis::Z, BlockDirection::South),
        ] {
            let portal = NetherPortal {
                axis,
                found_portal_blocks: 0,
                negative_direction: direction,
                lower_conor: BlockPos::new(-1, 95, -1),
                width: NetherPortal::MAX_WIDTH,
                height: NetherPortal::MAX_HEIGHT,
            };
            let interior: std::collections::HashSet<_> = portal.interior().collect();
            let frame = portal.frame();
            assert_eq!(interior.len(), 441);
            assert_eq!(frame.len(), 84);
            assert_eq!(
                NetherPortalLikeProperties::from_state_id(portal.state_id()).axis,
                axis
            );
            for x in -1..=21 {
                for y in -1..=21 {
                    let inside_x = (0..21).contains(&x);
                    let inside_y = (0..21).contains(&y);
                    let pos = portal.cell(x, y);
                    assert_eq!(interior.contains(&pos), inside_x && inside_y);
                    assert_eq!(
                        frame.contains(&(pos, Block::OBSIDIAN.default_state.id)),
                        inside_x != inside_y
                    );
                }
            }
        }
    }
    use sculith_util::math::boundingbox::EntityDimensions;

    #[test]
    fn portal_teleport_position_x_axis() {
        let portal = PortalSearchResult {
            lower_corner: BlockPos::new(10, 64, 5),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let pos = portal.get_teleport_position();
        // Width is 2 along X, so center X is 10 + 1.0 = 11.0, Y is 64.0, Z is 5.5
        assert_eq!(pos, Vector3::new(11.0, 64.0, 5.5));
    }

    #[test]
    fn portal_teleport_position_z_axis() {
        let portal = PortalSearchResult {
            lower_corner: BlockPos::new(5, 64, 10),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };
        let pos = portal.get_teleport_position();
        // Width is 2 along Z, so center X is 5.5, Y is 64.0, Z is 10 + 1.0 = 11.0
        assert_eq!(pos, Vector3::new(5.5, 64.0, 11.0));
    }

    #[test]
    fn portal_relative_exit_position() {
        let src_portal = PortalSearchResult {
            lower_corner: BlockPos::new(100, 64, 200),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dest_portal = PortalSearchResult {
            lower_corner: BlockPos::new(12, 70, 25),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dimensions = EntityDimensions {
            width: 0.6,
            height: 1.8,
            eye_height: 1.62,
        };

        // Player is at the center of the source portal
        let player_pos = src_portal.get_teleport_position();
        let rel_pos = src_portal.entity_pos_in_portal(player_pos, &dimensions);
        let exit_pos = dest_portal.calculate_exit_position(rel_pos, &dimensions);

        // Should exit near the center of the destination portal
        assert!((exit_pos.x - 13.0).abs() < 0.01);
        assert!((exit_pos.y - 70.0).abs() < 0.01);
        assert!((exit_pos.z - 25.5).abs() < 0.01);
    }

    #[test]
    fn portal_cross_axis_x_to_z() {
        let src_portal = PortalSearchResult {
            lower_corner: BlockPos::new(100, 64, 200),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dest_portal = PortalSearchResult {
            lower_corner: BlockPos::new(12, 70, 25),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };
        let dimensions = EntityDimensions {
            width: 0.6,
            height: 1.8,
            eye_height: 1.62,
        };

        // Player is at the center of the source X portal
        let player_pos = src_portal.get_teleport_position();
        let rel_pos = src_portal.entity_pos_in_portal(player_pos, &dimensions);
        let exit_pos = dest_portal.calculate_exit_position(rel_pos, &dimensions);

        // In Z portal: X is perpendicular (12 + 0.5 = 12.5), Z is along portal (25 + 1.0 = 26.0)
        assert!((exit_pos.x - 12.5).abs() < 0.01);
        assert!((exit_pos.y - 70.0).abs() < 0.01);
        assert!((exit_pos.z - 26.0).abs() < 0.01);
    }

    #[test]
    fn portal_yaw_rotation() {
        let x_portal = PortalSearchResult {
            lower_corner: BlockPos::new(0, 64, 0),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let z_portal = PortalSearchResult {
            lower_corner: BlockPos::new(0, 64, 0),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };

        // Same axis -> no rotation
        assert_eq!(
            x_portal.calculate_teleport_yaw(45.0, Some(HorizontalAxis::X)),
            45.0
        );
        assert_eq!(
            z_portal.calculate_teleport_yaw(45.0, Some(HorizontalAxis::Z)),
            45.0
        );

        // Cross axis -> 90 degree rotation
        assert_eq!(
            z_portal.calculate_teleport_yaw(45.0, Some(HorizontalAxis::X)),
            135.0
        );
        assert_eq!(
            x_portal.calculate_teleport_yaw(45.0, Some(HorizontalAxis::Z)),
            -45.0
        );
    }
}

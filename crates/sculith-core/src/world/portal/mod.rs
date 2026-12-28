use std::sync::Arc;

use sculith_data::Block;
use sculith_data::block_properties::{HorizontalAxis, NetherPortalLikeProperties};
use sculith_data::dimension::Dimension;
use sculith_util::math::position::BlockPos;
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use sculith_world::world::BlockFlags;

use super::World;

pub mod end;
pub mod nether;
pub mod poi;
#[cfg(test)]
mod roundtrip;
mod transfer;

pub use nether::{NetherPortal, PortalSearchResult};
pub use poi::PortalPoiStorage;
pub(crate) use transfer::PortalTransfer;

#[derive(Clone)]
pub struct SourcePortalInfo {
    pub lower_corner: BlockPos,
    pub axis: HorizontalAxis,
    pub width: u32,
    pub height: u32,
}

impl SourcePortalInfo {
    fn at(world: &World, pos: &BlockPos) -> Option<Self> {
        let (block, state) = world.get_block_and_state(pos);
        if block != &Block::NETHER_PORTAL {
            return None;
        }
        let axis = NetherPortalLikeProperties::from_state_id(state.id).axis;
        let portal = NetherPortal::get_on_axis(world, pos, axis)?;
        portal.was_already_valid().then_some(Self {
            lower_corner: portal.lower_corner(),
            axis,
            width: portal.width(),
            height: portal.height(),
        })
    }

    const fn contains(&self, pos: BlockPos) -> bool {
        let origin = self.lower_corner.0;
        let (along, across) = match self.axis {
            HorizontalAxis::X => (pos.0.x - origin.x, pos.0.z - origin.z),
            HorizontalAxis::Z => (pos.0.z - origin.z, pos.0.x - origin.x),
        };
        across == 0
            && along >= 0
            && (along as u32) < self.width
            && pos.0.y >= origin.y
            && pos.0.y.abs_diff(origin.y) < self.height
    }
}

impl From<&PortalSearchResult> for SourcePortalInfo {
    fn from(result: &PortalSearchResult) -> Self {
        Self {
            lower_corner: result.lower_corner,
            axis: result.axis,
            width: result.width,
            height: result.height,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PortalType {
    Nether,
    End,
}

impl PortalType {
    pub fn get_portal_transition_time(
        &self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
    ) -> u32 {
        match self {
            Self::End => 0,
            Self::Nether => {
                let entity_type = entity.get_entity().entity_type;
                let level_info = current_world.level_info.load();
                match entity_type.id {
                    id if id == sculith_data::entity::EntityType::PLAYER.id => (current_world
                        .get_player_by_id(entity.get_entity().entity_id))
                    .map_or(80, |player| match player.gamemode.load() {
                        sculith_util::GameMode::Creative => {
                            level_info.game_rules.players_nether_portal_creative_delay as u32
                        }
                        _ => level_info.game_rules.players_nether_portal_default_delay as u32,
                    }),
                    _ => 0,
                }
            }
        }
    }

    pub async fn get_portal_destination(
        &self,
        current_level: &World,
        dest_world: Arc<World>,
        caller: &dyn crate::entity::EntityBase,
        source_portal: Option<&SourcePortalInfo>,
    ) -> Option<TeleportTransition> {
        self.resolve_portal(current_level, dest_world, caller, source_portal)
            .await
            .map(|(exit, _)| exit)
    }

    // The frame axes determine the turn. An actor can look around while the
    // destination is loading, so two heading samples cannot recover this angle.
    #[expect(clippy::too_many_lines)]
    pub(crate) async fn resolve_portal(
        &self,
        current_level: &World,
        dest_world: Arc<World>,
        caller: &dyn crate::entity::EntityBase,
        source_portal: Option<&SourcePortalInfo>,
    ) -> Option<(TeleportTransition, f32)> {
        match self {
            Self::End => {
                let is_end_portal = dest_world.dimension == Dimension::THE_END
                    || current_level.dimension == Dimension::THE_END;

                if is_end_portal {
                    if dest_world.dimension == Dimension::THE_END {
                        // Entering the End: spawn on the obsidian platform at (100, 49, 0) for players, or (100, 50, 0) for other entities
                        let is_player = caller
                            .get_living_entity()
                            .is_some_and(crate::entity::living::LivingEntity::is_player);
                        let y = if is_player { 49.0 } else { 50.0 };

                        let platform_pos = BlockPos::new(100, 49, 0);

                        // The 5x5 platform straddles the z = 0 chunk boundary.
                        let _platform = dest_world
                            .level
                            .load_columns(vec![Vector2::new(6, -1), Vector2::new(6, 0)])
                            .await;

                        // Generate/regenerate the obsidian platform (5x5 obsidian at Y=48, and 5x5x3 air above it)
                        for dx in -2..=2 {
                            for dz in -2..=2 {
                                for dy in -1..3 {
                                    let block = if dy == -1 {
                                        Block::OBSIDIAN
                                    } else {
                                        Block::AIR
                                    };
                                    let target_pos = BlockPos::new(
                                        platform_pos.0.x + dx,
                                        platform_pos.0.y + dy,
                                        platform_pos.0.z + dz,
                                    );
                                    dest_world.set_block_state(
                                        &target_pos,
                                        block.default_state.id,
                                        BlockFlags::NOTIFY_ALL,
                                    );
                                }
                            }
                        }

                        Some((
                            TeleportTransition {
                                new_world: dest_world,
                                position: Vector3::new(100.5f64, y, 0.5f64),
                                yaw: Some(90.0f32),
                                pitch: None,
                            },
                            0.0,
                        ))
                    } else {
                        // Leaving the End through the exit portal: return to overworld spawn
                        if let Some(player) =
                            current_level.get_player_by_id(caller.get_entity().entity_id)
                        {
                            match player.client.as_ref() {
                                crate::net::ClientPlatform::Java(client) => {
                                    if let Ok(data) = client.serialize_packet(&sculith_protocol::java::client::play::CGameEvent::new(
                                        sculith_protocol::java::client::play::GameEvent::WinGame,
                                        1.0,
                                    )) {
                                        client.try_enqueue_packet(data);
                                    }
                                }
                                crate::net::ClientPlatform::Bedrock(client) => {
                                    if let Ok(data) = client.serialize_packet(
                                        &sculith_protocol::bedrock::client::CShowCredits {
                                            player_runtime_id: (caller.get_entity().entity_id
                                                as u64)
                                                .into(),
                                            credits_state: 0.into(),
                                        },
                                    ) {
                                        client.try_enqueue_packet(data);
                                    }
                                }
                            }
                        }

                        let info = dest_world.level_info.load_full();
                        Some((
                            TeleportTransition {
                                new_world: dest_world,
                                position: Vector3::new(
                                    f64::from(info.spawn_x) + 0.5,
                                    f64::from(info.spawn_y),
                                    f64::from(info.spawn_z) + 0.5,
                                ),
                                yaw: None,
                                pitch: None,
                            },
                            0.0,
                        ))
                    }
                } else {
                    None
                }
            }
            Self::Nether => {
                let pos = caller.get_entity().pos.load();
                let current_yaw = caller.get_entity().yaw.load();
                let dimensions = caller.get_entity().entity_dimension.load();
                let scale_factor_new = dest_world.dimension.coordinate_scale;
                let scale_factor_current = current_level.dimension.coordinate_scale;

                let teleportation_scale = scale_factor_current / scale_factor_new;
                let (clamped_x, clamped_z) = {
                    let worldborder = dest_world
                        .worldborder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    worldborder.clamp_block(
                        (pos.x * teleportation_scale).floor() as i32,
                        (pos.z * teleportation_scale).floor() as i32,
                    )
                };

                let approximate_exit_pos =
                    BlockPos::new(clamped_x, pos.y.floor() as i32, clamped_z);
                let source = source_portal.map(|info| PortalSearchResult {
                    lower_corner: info.lower_corner,
                    axis: info.axis,
                    width: info.width,
                    height: info.height,
                });
                let relative_offset = source.as_ref().map_or_else(
                    || Vector3::new(0.5, 0.0, 0.0),
                    |portal| portal.entity_pos_in_portal(pos, &dimensions),
                );

                let (mut exit_portal, mut columns) =
                    NetherPortal::search_with_columns(&dest_world, approximate_exit_pos).await;

                if exit_portal.is_none() {
                    let area = NetherPortal::creation_chunks(approximate_exit_pos).collect();
                    columns = dest_world.level.load_columns(area).await;

                    if let Some((build_pos, axis, is_fallback)) = NetherPortal::find_exit_location(
                        &dest_world,
                        approximate_exit_pos,
                        current_level,
                        source.as_ref(),
                        relative_offset,
                        &dimensions,
                    ) {
                        NetherPortal::build_portal_frame(&dest_world, build_pos, axis, is_fallback);
                        exit_portal = Some(PortalSearchResult::new_frame(build_pos, axis));
                    }
                }

                let (final_pos, yaw, rotation) = exit_portal.map_or_else(
                    || (approximate_exit_pos.0.to_f64(), None, 0.0),
                    |exit_portal| {
                        let target_pos =
                            exit_portal.calculate_exit_position(relative_offset, &dimensions);
                        let collision_free_pos =
                            exit_portal.find_open_position(&dest_world, target_pos, &dimensions);
                        let rotation =
                            exit_portal.calculate_teleport_yaw(0.0, source_portal.map(|p| p.axis));
                        (collision_free_pos, Some(current_yaw + rotation), rotation)
                    },
                );

                drop(columns);
                Some((
                    TeleportTransition {
                        new_world: dest_world,
                        position: final_pos,
                        yaw,
                        pitch: None,
                    },
                    rotation,
                ))
            }
        }
    }
}

pub struct TeleportTransition {
    pub new_world: Arc<World>,
    pub position: Vector3<f64>,
    pub yaw: Option<f32>,
    pub pitch: Option<f32>,
}

pub struct PortalProcessor {
    pub portal_type: PortalType,
    pub entry_position: BlockPos,
    pub portal_time: u32,
    pub inside_portal_this_tick: bool,
    pub destination_world: Arc<World>,
    pub source_portal: Option<SourcePortalInfo>,
}

impl PortalProcessor {
    pub const fn new(
        portal_type: PortalType,
        entry_position: BlockPos,
        destination_world: Arc<World>,
    ) -> Self {
        Self {
            portal_type,
            entry_position,
            portal_time: 0,
            inside_portal_this_tick: true,
            destination_world,
            source_portal: None,
        }
    }

    pub(crate) fn record_contact(
        active: &mut Option<Self>,
        world: &World,
        pos: BlockPos,
        destination: Arc<World>,
    ) {
        let kind = if destination.dimension == Dimension::THE_END
            || world.dimension == Dimension::THE_END
        {
            PortalType::End
        } else {
            PortalType::Nether
        };
        if active.as_ref().is_some_and(|old| {
            old.portal_type != kind || !Arc::ptr_eq(&old.destination_world, &destination)
        }) {
            *active = None;
        }
        let charge = active.get_or_insert_with(|| Self::new(kind, pos, destination));
        charge.entry_position = pos;
        charge.inside_portal_this_tick = true;
        // Charge can survive a short step out of a portal. Use the frame the
        // player actually crosses, even when the original charge has not decayed.
        if kind == PortalType::Nether
            && charge.source_portal.as_ref().is_none_or(|p| !p.contains(pos))
        {
            charge.source_portal = SourcePortalInfo::at(world, &pos);
        }
    }

    pub const fn set_source_portal(&mut self, info: SourcePortalInfo) {
        self.source_portal = Some(info);
    }

    pub fn process_portal_teleportation(
        &mut self,
        current_world: &World,
        entity: &dyn crate::entity::EntityBase,
        allowed_to_teleport: bool,
    ) -> bool {
        if self.inside_portal_this_tick {
            self.inside_portal_this_tick = false;
            if allowed_to_teleport {
                self.portal_time += 1;
                let transition_time = self
                    .portal_type
                    .get_portal_transition_time(current_world, entity);
                self.portal_time >= transition_time
            } else {
                false
            }
        } else {
            self.decay_tick();
            false
        }
    }

    pub const fn decay_tick(&mut self) {
        self.portal_time = self.portal_time.saturating_sub(4);
    }

    #[must_use]
    pub const fn has_expired(&self) -> bool {
        self.portal_time == 0
    }
}

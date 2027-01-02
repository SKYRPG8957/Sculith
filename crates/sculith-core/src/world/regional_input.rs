use std::{
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
    thread::{self, Thread},
    time::Instant,
};

use rustc_hash::FxHashMap;
use sculith_data::game_event::GameEvent;
use sculith_util::math::{position::BlockPos, vector2::Vector2};

use crate::entity::player::client_move::RegionalMoveContext;
use crate::{
    entity::{
        Entity, EntityBase, breath::BreathManager, living::RegionalFoodUseFinish, player::Player,
    },
    net::{ClientPlatform, bedrock::BedrockClient},
    plugin::api::events::entity::entity_air_change::EntityAirChangeEvent,
    plugin::api::events::entity::entity_regain_health::EntityRegainHealthEvent,
    plugin::api::events::world::generic_game::GenericGameEvent,
    plugin::server::packet::{BedrockConnectionPacketSentEvent, PacketSentEvent},
    server::{Server, TickDeadline},
};

use super::{
    RegionChunks, RegionLayout, World, active_chunks::ActivePlayerArea,
    entity_tracker::EntityTracker,
};

/// A coalesced wake only. The per-connection FIFO remains the sole input queue.
#[derive(Default)]
pub struct MovementWake {
    ticker: OnceLock<Thread>,
    requested: AtomicBool,
    defer_to_tick: AtomicBool,
    elapsed_ns: AtomicU64,
}

impl MovementWake {
    pub(crate) fn request(&self) {
        if !self.defer_to_tick.load(Relaxed)
            && !self.requested.swap(true, AcqRel)
            && let Some(ticker) = self.ticker.get()
        {
            ticker.unpark();
        }
    }

    pub(crate) fn pending_on_ticker(&self) -> bool {
        self.ticker.get_or_init(thread::current);
        self.requested.load(Acquire) && !self.defer_to_tick.load(Relaxed)
    }

    pub(crate) fn acknowledge(&self) {
        self.requested.store(false, Release);
    }

    // Reserve headroom for variation in world and region work. When busy,
    // stop requesting extra jobs. Input remains queued for the normal tick.
    pub(super) fn finish_tick(&self, body: std::time::Duration, budget_ns: i64) -> u64 {
        let movement = self.elapsed_ns.swap(0, Relaxed);
        let work = body.as_nanos() + u128::from(movement);
        self.defer_to_tick.store(
            work * 2 >= u128::try_from(budget_ns).unwrap_or_default(),
            Relaxed,
        );
        movement
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy)]
    struct RegionalWork: u16 {
        const INPUT = 1;
        const EXPERIENCE_PICKUP = 2;
        const MINING = 4;
        const TERRAIN = 8;
        const ITEM_COOLDOWNS = 16;
        const INVENTORY_EDITS = 32;
        const FOOD_DRAIN = 64;
        const STATUS_EFFECTS = 128;
        const BREATH = 256;
        const FOOD_USE = 512;
        const FOOD_REGENERATION = 1024;
        const ACTIVE_AREA = 2048;
    }
}

type ReadyConnections = FxHashMap<u64, (Weak<Player>, RegionalWork)>;

#[derive(Default)]
struct ReadyLists {
    waiting: ReadyConnections,
    spare: ReadyConnections,
}

/// Ready connections for an active extent; the ordered packets stay with the player.
pub(super) struct RegionalInput(Mutex<Option<ReadyLists>>);

impl Default for RegionalInput {
    fn default() -> Self {
        Self(Mutex::new(Some(ReadyLists::default())))
    }
}

impl RegionalInput {
    fn ready(&self) -> MutexGuard<'_, Option<ReadyLists>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn offer(&self, id: u64, player: &Arc<Player>, work: RegionalWork) -> bool {
        let mut queue = self.ready();
        let Some(ready) = queue.as_mut() else {
            return false;
        };
        ready
            .waiting
            .entry(id)
            .and_modify(|(_, waiting)| *waiting |= work)
            .or_insert_with(|| (Arc::downgrade(player), work));
        true
    }

    fn retire(&self) -> ReadyConnections {
        self.ready()
            .take()
            .map_or_else(ReadyConnections::default, |ready| ready.waiting)
    }

    pub(super) fn is_retired(&self) -> bool {
        self.ready().is_none()
    }

    fn remove(&self, id: u64) {
        if let Some(ready) = self.ready().as_mut() {
            ready.waiting.remove(&id);
        }
    }

    fn take_ready(&self) -> Option<ReadyConnections> {
        let mut queue = self.ready();
        let ready = queue.as_mut()?;
        if ready.waiting.is_empty() {
            return None;
        }
        // Offers arriving during this drain go into the other map.
        let spare = std::mem::take(&mut ready.spare);
        Some(std::mem::replace(&mut ready.waiting, spare))
    }

    fn recycle_ready(&self, mut drained: ReadyConnections) {
        drained.clear();
        if let Some(ready) = self.ready().as_mut() {
            ready.spare = drained;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the dispatch order of a player's regional work together"
    )]
    pub(super) fn drain(
        &self,
        world: &Arc<World>,
        server: &Server,
        extent: &RegionChunks,
        deadline: TickDeadline,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Vec<Arc<Player>> {
        let Some(mut ready) = self.take_ready() else {
            return Vec::new();
        };
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            self.recycle_ready(ready);
            return Vec::new();
        };
        let mut moved = Vec::new();
        let mut java_recipients = FxHashMap::default();
        for (id, (player, work)) in ready.drain() {
            let Some(player) = player.upgrade() else {
                continue;
            };
            let Some(client) = player.client.bedrock() else {
                continue;
            };
            let Ok(_position) = client.regional_work().try_lock() else {
                player.world().offer_regional_work(id, &player, work);
                continue;
            };
            let owns = |position| player.can_simulate_in(world) && owns(position);
            let mut pending = RegionalWork::empty();
            let mut area_changed = work.contains(RegionalWork::ACTIVE_AREA);
            let mut terrain_due = work.contains(RegionalWork::TERRAIN);
            if work.contains(RegionalWork::INPUT)
                && client.drain_regional_input(
                    &player,
                    &mut RegionalMoveContext {
                        server,
                        extent,
                        java_recipients: &mut java_recipients,
                    },
                    deadline,
                    owns,
                    |_| {
                        area_changed = true;
                        // The new view's offer went into the next ready list. Try its
                        // loaded columns now, sharing the existing per-tick claim.
                        terrain_due = true;
                    },
                )
            {
                pending |= RegionalWork::INPUT;
            }
            if area_changed {
                if owns(player.get_entity().chunk_pos.load()) {
                    moved.push(player.clone());
                } else {
                    pending |= RegionalWork::ACTIVE_AREA;
                }
            }
            if work.contains(RegionalWork::EXPERIENCE_PICKUP)
                && client.advance_regional_experience_pickup(&player, deadline, || {
                    owns(player.get_entity().chunk_pos.load())
                })
            {
                pending |= RegionalWork::EXPERIENCE_PICKUP;
            }
            if work.contains(RegionalWork::MINING)
                && client.advance_regional_mining(world, server, &player, deadline, owns)
            {
                pending |= RegionalWork::MINING;
            }
            let owns_player = || owns(player.get_entity().chunk_pos.load());
            if work.contains(RegionalWork::ITEM_COOLDOWNS)
                && client.advance_regional_item_cooldowns(&player, deadline, owns_player)
            {
                pending |= RegionalWork::ITEM_COOLDOWNS;
            }
            if work.contains(RegionalWork::FOOD_USE)
                && world.advance_regional_food_use(
                    server,
                    &player,
                    client,
                    deadline,
                    owns_player,
                    &mut java_recipients,
                )
            {
                pending |= RegionalWork::FOOD_USE;
            }
            // A meal is committed before the same player's exhaustion is spent.
            if work.intersects(RegionalWork::INPUT | RegionalWork::FOOD_DRAIN)
                && world.drain_regional_player_food(server, &player, client, deadline, owns_player)
            {
                pending |= RegionalWork::FOOD_DRAIN;
            }
            if work.contains(RegionalWork::STATUS_EFFECTS)
                && world.advance_regional_player_effects(
                    server,
                    &player,
                    deadline,
                    owns_player,
                    &mut java_recipients,
                )
            {
                pending |= RegionalWork::STATUS_EFFECTS;
            }
            if work.contains(RegionalWork::BREATH)
                && world.advance_regional_player_breath(
                    server,
                    &player,
                    client,
                    deadline,
                    owns,
                    &mut java_recipients,
                )
            {
                pending |= RegionalWork::BREATH;
            }
            if work.contains(RegionalWork::FOOD_REGENERATION)
                && world.advance_regional_food_regeneration(
                    server,
                    &player,
                    client,
                    deadline,
                    owns_player,
                    &mut java_recipients,
                )
            {
                pending |= RegionalWork::FOOD_REGENERATION;
            }
            if work.contains(RegionalWork::INVENTORY_EDITS)
                && client.inventory_edits().drain_region(
                    server,
                    world,
                    &player,
                    client,
                    owns_player,
                )
            {
                pending |= RegionalWork::INVENTORY_EDITS;
            }
            if terrain_due
                && player.can_dispatch_regional_terrain(client, server)
                && (!owns_player()
                    || player.tick_bedrock_chunk_delivery(
                        world,
                        client,
                        Some(deadline),
                        Some(&owns_player),
                    ))
            {
                pending |= RegionalWork::TERRAIN;
            }
            if !pending.is_empty() {
                // The owner can change after this job takes its ready list.
                player.world().offer_regional_work(id, &player, pending);
            }
        }
        self.recycle_ready(ready);
        EntityTracker::flush_regional_java_packets(java_recipients);
        moved
    }
}

impl RegionLayout {
    pub(super) fn transfer_regional_inputs(&self, next: &Self) {
        // Existing jobs can still return ready connections after retirement. They
        // look up the current extent in the same way as a newly arrived packet.
        for retired in self.replaced_inputs(next) {
            for (id, (player, work)) in retired.retire() {
                if let Some(player) = player.upgrade() {
                    player.world().offer_regional_work(id, &player, work);
                }
            }
        }
    }
}

impl World {
    /// Called with the world and its regions idle. Process only a fresh,
    /// short step on loaded terrain per connection. Never run a second player or block tick.
    pub(crate) fn process_waiting_steps(self: &Arc<Self>, server: &Arc<Server>, until: Instant) {
        let started = Instant::now();
        if started >= until
            || server.stop_token.is_cancelled()
            || server.tick_rate_manager.is_frozen()
            || !self.is_open()
        {
            return;
        }
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            return;
        };
        let layout = self.region_layout.load();
        for player in self.players.load().iter() {
            if Instant::now() >= until {
                break;
            }
            let Some(client) = player.client.bedrock() else {
                continue;
            };
            if !client.has_waiting_step_candidate() || !player.can_simulate_in(self) {
                continue;
            }
            let chunk = player.get_entity().chunk_pos.load();
            let Some(extent) = layout
                .active_owner(chunk)
                .and_then(|owner| layout.chunks(owner))
            else {
                continue;
            };
            let revision = client.chunk_view_revision();
            client.try_waiting_step(player, server, extent, chunk);
            // The next region can run before the world tick offers this new view.
            // Wake the owner without spending another terrain step between ticks.
            if client.chunk_view_revision() != revision
                && player.get_entity().chunk_pos.load() != chunk
                && player.can_dispatch_regional_terrain(client, server)
            {
                self.offer_regional_terrain(client.id, player);
            }
        }
        self.movement_wake.elapsed_ns.fetch_add(
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            Relaxed,
        );
    }

    pub(super) fn refresh_areas_after_regional_moves(
        &self,
        server: &Server,
        moved: Vec<Arc<Player>>,
    ) {
        if moved.is_empty() {
            return;
        }
        // The world step and region jobs publish under this same lock. Drop the
        // active-set guard before publication, which also changes actor assignments.
        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if server.tick_rate_manager.is_frozen() {
            return;
        }
        let layout = self.region_layout.load();
        let mut active = self
            .active_chunks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut activated = Vec::new();
        let spectator_chunks = self.level_info.load().game_rules.spectators_generate_chunks;
        for player in moved {
            let Some(client) = player.client.bedrock() else {
                continue;
            };
            let Ok(_position) = client.regional_work().try_lock() else {
                player
                    .world()
                    .offer_regional_work(client.id, &player, RegionalWork::ACTIVE_AREA);
                continue;
            };
            let id = player.gameprofile.id;
            let center = player.get_entity().chunk_pos.load();
            if let Some(&previous) = tracker.players.get(&id)
                && previous.center != center
                && layout.active_owner(center).is_some()
                && player.can_simulate_in(self)
                && player.has_stable_world_membership()
                && (!player.is_spectator() || spectator_chunks)
                && self
                    .get_player_by_uuid(id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &player))
            {
                tracker.update_player(
                    id,
                    ActivePlayerArea { center, ..previous },
                    &mut active,
                    &mut activated,
                );
            }
        }
        let active_snapshot = active.clone();
        drop(active);
        for pos in activated {
            if self.level.is_chunk_loaded(&pos) && tracker.loaded_active_chunks.insert(pos) {
                self.level.track_scheduled_chunk(&pos);
                self.pending_block_entity_migrations.push(pos);
            }
        }
        if let Some(layout) = tracker
            .tick_regions
            .refresh_active_layout(&active_snapshot, || {
                self.level.chunks_with_scheduled_ticks.keys()
            })
        {
            self.publish_region_layout(&layout, false);
        }
    }

    fn drain_regional_player_food(
        &self,
        server: &Server,
        player: &Player,
        client: &BedrockClient,
        deadline: TickDeadline,
        owns: impl Fn() -> bool,
    ) -> bool {
        player.hunger_manager.has_exhaustion_to_drain()
            && !server.tick_rate_manager.is_frozen()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
            && !server.plugin_manager.has_handlers::<BedrockConnectionPacketSentEvent>()
            // Layout publication takes the writer. A busy layout keeps this work pending.
            && self.regional_actors.try_read().map_or(true, |_layout| {
                player.hunger_manager.drain_on_region(player, client, deadline, owns)
            })
    }

    fn advance_regional_food_regeneration(
        &self,
        server: &Server,
        player: &Player,
        client: &BedrockClient,
        deadline: TickDeadline,
        owns: impl FnOnce() -> bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> bool {
        if !client.is_current_protocol()
            || !player.has_client_loaded()
            || !player.has_stable_world_membership()
            || server.tick_rate_manager.is_frozen()
            || server
                .plugin_manager
                .has_handlers::<EntityRegainHealthEvent>()
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return false;
        }
        let Ok(_layout) = self.regional_actors.try_read() else {
            return true;
        };
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return true;
        };
        client
            .with_idle_play_ingress(|| {
                player
                    .hunger_manager
                    .regenerate_on_region(player, client, deadline, owns, |data| {
                        self.entity_tracker
                            .try_publish_regional_effect_changes(
                                self,
                                server,
                                player,
                                &[],
                                data,
                                java_recipients,
                            )
                            .map(|delivery| delivery.java_queued)
                    })
            })
            .unwrap_or(true)
    }

    fn advance_regional_food_use(
        &self,
        server: &Server,
        player: &Player,
        client: &BedrockClient,
        deadline: TickDeadline,
        owns: impl FnOnce() -> bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> bool {
        if client.food_use_slot().is_none()
            || !client.is_current_protocol()
            || !player.has_client_loaded()
            || !player.has_stable_world_membership()
            || server.tick_rate_manager.is_frozen()
        {
            return false;
        }
        let Ok(_layout) = self.regional_actors.try_read() else {
            return true;
        };
        if player.living_entity.item_use_time.load(Relaxed) == 1 {
            return self.finish_regional_food_use(
                server,
                player,
                client,
                deadline,
                owns,
                java_recipients,
            );
        }
        client
            .with_idle_play_ingress(|| {
                player
                    .living_entity
                    .advance_regional_food_use(player, client, deadline, || {
                        owns() && player.has_stable_world_membership()
                    })
            })
            .unwrap_or(true)
    }

    fn finish_regional_food_use(
        &self,
        server: &Server,
        player: &Player,
        client: &BedrockClient,
        deadline: TickDeadline,
        owns: impl FnOnce() -> bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> bool {
        let plugins = &server.plugin_manager;
        if plugins.has_handlers::<GenericGameEvent>()
            || plugins.has_handlers::<PacketSentEvent>()
            || plugins.has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return false;
        }
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return true;
        };

        let mut pending = true;
        let _ = client.with_idle_player_inventory(player, |_| {
            let result = player.living_entity.finish_food_use_on_region(
                player,
                client,
                deadline,
                |position| {
                    if !player.has_stable_world_membership() {
                        return Some(false);
                    }
                    if !owns() {
                        return None;
                    }
                    let origin = BlockPos::floored_v(position);
                    if self.sensor_may_hear(origin) {
                        return Some(false);
                    }
                    let chunk = origin.chunk_position();
                    if self.players.load().iter().any(|nearby| {
                        nearby
                            .client
                            .bedrock()
                            .is_some_and(|client| !client.is_current_protocol())
                            && super::is_within_chebyshev_distance(
                                chunk,
                                nearby.get_entity().chunk_pos.load(),
                                1,
                            )
                    }) {
                        return Some(false);
                    }
                    let area = super::game_event::notified_area(
                        position,
                        GameEvent::ItemInteractFinish.notification_radius(),
                    );
                    self.entity_index
                        .try_has_game_event_listener(&self.entities, &area)
                        .map(|has_listener| !has_listener)
                },
                |metadata, java, empty_main_hand| {
                    self.entity_tracker.try_publish_regional_player_metadata(
                        self,
                        player,
                        metadata,
                        java,
                        empty_main_hand,
                        java_recipients,
                    )
                },
            );
            if let RegionalFoodUseFinish::Finished(position) = result {
                self.send_bedrock_level_sound("burp", &position, -1, false);
            }
            pending = matches!(result, RegionalFoodUseFinish::Pending);
        });
        pending
    }

    fn advance_regional_player_breath(
        &self,
        server: &Server,
        player: &Player,
        client: &BedrockClient,
        deadline: TickDeadline,
        owns: impl Fn(Vector2<i32>) -> bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> bool {
        if !player.has_client_loaded()
            || !player.has_stable_world_membership()
            || server.tick_rate_manager.is_frozen()
            || server.plugin_manager.has_handlers::<EntityAirChangeEvent>()
            || server.plugin_manager.has_handlers::<PacketSentEvent>()
            || server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>()
        {
            return false;
        }
        let Ok(_layout) = self.regional_actors.try_read() else {
            return true;
        };
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return true;
        };
        // An earlier movement packet might still take the player underwater.
        client
            .with_idle_play_ingress(|| {
                player.breath_manager.advance_on_region(
                    self,
                    player,
                    deadline,
                    |chunk| owns(chunk) && player.has_stable_world_membership(),
                    |air, java| {
                        self.entity_tracker.try_publish_regional_player_metadata(
                            self,
                            player,
                            BreathManager::bedrock_air_metadata(air),
                            java,
                            false,
                            java_recipients,
                        )
                    },
                )
            })
            .unwrap_or(true)
    }

    fn advance_regional_player_effects(
        &self,
        server: &Server,
        player: &Player,
        deadline: TickDeadline,
        owns_player: impl Fn() -> bool,
        java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>,
    ) -> bool {
        if !player
            .client
            .bedrock()
            .is_some_and(|client| client.is_current_protocol())
            || !player.has_client_loaded()
            || !player.has_stable_world_membership()
            || server.tick_rate_manager.is_frozen()
        {
            return false;
        }
        let Ok(_layout) = self.regional_actors.try_read() else {
            return true;
        };
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return true;
        };
        let owns_effects = || owns_player() && player.has_stable_world_membership();
        player
            .living_entity
            .advance_regional_effects(deadline, owns_effects, |expired, data| {
                if !owns_effects() {
                    return None;
                }
                self.entity_tracker.try_publish_regional_effect_changes(
                    self,
                    server,
                    player,
                    expired,
                    data,
                    java_recipients,
                )
            })
    }

    pub(super) fn resume_regional_player_work(
        &self,
        previous: &RegionLayout,
        current: &RegionLayout,
    ) {
        for player in self.players.load().iter() {
            let chunk = player.get_entity().chunk_pos.load();
            if previous.active_owner(chunk).is_none()
                && current.active_owner(chunk).is_some()
                && let Some(client) = player.client.bedrock()
                && client.is_current_protocol()
            {
                // A move into a chunk without an owner leaves work on the
                // connection. Wake it when the new extent becomes active.
                self.offer_regional_work(client.id, player, RegionalWork::all());
            }
        }
    }

    pub(crate) fn move_player_across_chunks(&self, entity: &Entity, commit: impl FnOnce()) {
        let Some(player) = self
            .get_player_by_uuid(entity.entity_uuid)
            .filter(|player| {
                std::ptr::eq(player.get_entity(), entity) && player.can_simulate_in(self)
            })
        else {
            commit();
            return;
        };
        let Some(client) = player
            .client
            .bedrock()
            .filter(|client| client.is_current_protocol())
        else {
            commit();
            return;
        };

        // Finish this connection's claimed regional work before its owner changes.
        let _position = client
            .regional_work()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let from = entity.chunk_pos.load();
        commit();
        let to = entity.chunk_pos.load();
        let layout = self.region_layout.load();
        let previous = layout.active_owner(from);
        let destination = layout.active_owner(to);
        if previous == destination {
            return;
        }
        if let Some(input) = previous.and_then(|owner| layout.input(owner)) {
            input.remove(client.id);
        }
        // A dispatcher can already have taken the old map. The FIFO and timer
        // state still belong to the player, so wake the destination directly.
        if destination.is_some()
            && self.offer_regional_work(client.id, &player, RegionalWork::all())
        {
            tracing::trace!(player = %player.gameprofile.name, ?from, ?to, "Moved Bedrock regional work with the player");
        }
    }

    pub(crate) fn offer_regional_input(&self, id: u64, player: &Arc<Player>) {
        self.offer_regional_work(id, player, RegionalWork::INPUT);
    }

    pub(crate) fn offer_regional_experience_pickup(&self, id: u64, player: &Arc<Player>) -> bool {
        self.offer_regional_work(id, player, RegionalWork::EXPERIENCE_PICKUP)
    }

    pub(crate) fn offer_regional_terrain(&self, id: u64, player: &Arc<Player>) -> bool {
        self.offer_regional_work(id, player, RegionalWork::TERRAIN)
    }

    pub(crate) fn offer_regional_item_cooldowns(&self, id: u64, player: &Arc<Player>) -> bool {
        self.offer_regional_work(id, player, RegionalWork::ITEM_COOLDOWNS)
    }

    pub(crate) fn offer_regional_food_work(
        &self,
        id: u64,
        player: &Arc<Player>,
        drain: bool,
        regeneration: bool,
    ) {
        let mut work = RegionalWork::empty();
        work.set(RegionalWork::FOOD_DRAIN, drain);
        work.set(RegionalWork::FOOD_REGENERATION, regeneration);
        self.offer_regional_work(id, player, work);
    }

    pub(crate) fn offer_regional_status_effects(&self, id: u64, player: &Arc<Player>) {
        self.offer_regional_work(id, player, RegionalWork::STATUS_EFFECTS);
    }

    pub(crate) fn offer_regional_breath(&self, id: u64, player: &Arc<Player>) {
        self.offer_regional_work(id, player, RegionalWork::BREATH);
    }

    pub(crate) fn offer_regional_food_use(&self, id: u64, player: &Arc<Player>) {
        self.offer_regional_work(id, player, RegionalWork::FOOD_USE);
    }

    pub(crate) fn offer_regional_inventory_edits(&self, id: u64, player: &Arc<Player>) {
        self.offer_regional_work(id, player, RegionalWork::INVENTORY_EDITS);
    }

    pub(crate) fn offer_regional_mining(
        &self,
        id: u64,
        player: &Arc<Player>,
        target: BlockPos,
    ) -> bool {
        let layout = self.region_layout.load();
        let target_owner = layout.owner(target.chunk_position());
        target_owner.is_some()
            && target_owner == layout.owner(player.get_entity().chunk_pos.load())
            && self.offer_regional_work(id, player, RegionalWork::MINING)
    }

    fn offer_regional_work(&self, id: u64, player: &Arc<Player>, work: RegionalWork) -> bool {
        if !player.can_simulate_in(self) {
            return false;
        }
        loop {
            let layout = self.region_layout.load();
            let Some(input) = layout
                .active_owner(player.get_entity().chunk_pos.load())
                .and_then(|owner| layout.input(owner))
            else {
                return false;
            };
            if input.offer(id, player, work) {
                return true;
            }
            // The publisher installed the new layout before closing this queue.
            if Arc::ptr_eq(&layout, &self.region_layout.load()) {
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_ticks_defer_new_wakes_and_charge_queued_walks_once() {
        use std::time::Duration;

        let wake = MovementWake::default();
        wake.elapsed_ns.store(6_000_000, Relaxed);
        assert_eq!(
            wake.finish_tick(Duration::from_millis(19), 50_000_000),
            6_000_000
        );
        wake.request();
        assert!(!wake.pending_on_ticker());
        assert_eq!(wake.finish_tick(Duration::from_millis(15), 50_000_000), 0);
        assert!(!wake.pending_on_ticker());
        wake.request();
        assert!(wake.pending_on_ticker());
    }

    use crate::net::bedrock::play_input_session;
    use sculith_util::math::vector3::Vector3;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn regional_ready_map_reuses_capacity_and_preserves_new_offers() {
        let directory = tempfile::tempdir().unwrap();
        let (_server, world, player, client) = play_input_session(&directory).await;
        let input = RegionalInput::default();
        for id in 0..24 {
            assert!(input.offer(id, &player, RegionalWork::INPUT));
        }
        let first = input.take_ready().unwrap();
        let capacity = first.capacity();
        assert_eq!(first.len(), 24);
        assert!(input.take_ready().is_none());

        assert!(input.offer(0, &player, RegionalWork::MINING));
        assert!(input.offer(0, &player, RegionalWork::TERRAIN));
        input.recycle_ready(first);
        let second = input.take_ready().unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[&0].1.bits(),
            (RegionalWork::MINING | RegionalWork::TERRAIN).bits()
        );
        input.recycle_ready(second);

        assert!(input.offer(0, &player, RegionalWork::FOOD_DRAIN));
        let third = input.take_ready().unwrap();
        assert_eq!(third.capacity(), capacity);
        assert_eq!(third.len(), 1);
        assert_eq!(third[&0].1.bits(), RegionalWork::FOOD_DRAIN.bits());

        assert!(input.offer(1, &player, RegionalWork::BREATH));
        let pending = input.retire();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[&1].1.bits(), RegionalWork::BREATH.bits());
        input.recycle_ready(third);
        assert!(input.is_retired());
        assert!(!input.offer(0, &player, RegionalWork::INPUT));

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }

    #[tokio::test]
    async fn busy_player_area_refresh_retries_at_the_current_chunk() {
        let directory = tempfile::tempdir().unwrap();
        let (server, world, player, client) = play_input_session(&directory).await;
        player.set_client_loaded(true);
        let entity = player.get_entity();
        let set_chunk = |x| entity.set_pos(Vector3::new(f64::from(x * 16 + 8), 100.0, 8.0));
        set_chunk(0);
        world.update_active_chunks();
        world.tick_chunks();

        let origin = Vector2::new(0, 0);
        let first = Vector2::new(1, 0);
        let latest = Vector2::new(2, 0);
        let layout = world.region_layout.load_full();
        let owner = layout.active_owner(origin).unwrap();
        assert_eq!(layout.active_owner(first), Some(owner));
        assert_eq!(layout.active_owner(latest), Some(owner));
        let area_center =
            || world.active_chunk_tracker.lock().unwrap().players[&player.gameprofile.id].center;

        set_chunk(first.x);
        let busy_center = {
            let _busy = client.regional_work().lock().unwrap();
            world.refresh_areas_after_regional_moves(&server, vec![player.clone()]);
            area_center()
        };
        assert_eq!(busy_center, origin);
        set_chunk(latest.x);
        // Advance only the region. The world step cannot be the source of the refresh.
        world.advance_region_time(
            owner,
            layout.chunks(owner).unwrap(),
            TickDeadline {
                at: Instant::now(),
                period: Duration::from_millis(50),
            },
        );
        assert_eq!(area_center(), latest);

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
    }
}

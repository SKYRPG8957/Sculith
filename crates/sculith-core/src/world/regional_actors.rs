use std::{
    any::Any,
    cell::Cell,
    collections::hash_map::Entry,
    sync::{Arc, PoisonError, atomic::Ordering::Relaxed},
};

use dashmap::try_result::TryResult;
use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::entity::EntityType;
use sculith_util::math::vector2::Vector2;

use crate::{
    entity::{
        Entity, EntityBase,
        ageable::{advance_regional_growth, try_mature_on_region},
        experience_orb::ExperienceOrbEntity,
        item::{ItemEntity, RegionalItemStep},
        living::supports_regional_travel,
        mob::supports_regional_navigation,
        projectile::regional::{regional_thrown_item, supports_regional_flight},
    },
    net::ClientPlatform,
    plugin::server::packet::{BedrockConnectionPacketSentEvent, PacketSentEvent},
    server::{Server, TickDeadline},
};

use super::{
    RegionChunks, RegionId, RegionLayout, World, entity_islands::plugins_observe_entity_ticks,
    entity_tracker::EntityTracker, regional_campfires::RegionalEntityUpdate,
    regional_pickup::GroundPickup,
};

const REGIONAL_NAVIGATORS_PER_STEP: usize = 4;
const REGIONAL_NAVIGATION_SCAN_LIMIT: usize = 64;

/// Bound both the number of route attempts and the cost of finding them.
/// Advance past rejected entries too: sparse rosters must not keep scanning
/// an entire pile of drops, or get stuck behind the first window of them.
fn scan_navigation_window(
    len: usize,
    cursor: usize,
    mut visit: impl FnMut(usize) -> bool,
) -> usize {
    if len == 0 {
        return 0;
    }
    let mut next = cursor % len;
    let mut attempts = 0;
    for _ in 0..len.min(REGIONAL_NAVIGATION_SCAN_LIMIT) {
        let index = next;
        next = if index + 1 == len { 0 } else { index + 1 };
        if visit(index) {
            attempts += 1;
            if attempts == REGIONAL_NAVIGATORS_PER_STEP {
                break;
            }
        }
    }
    next
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    struct ActorWork: u8 {
        const ITEM = 1;
        const EXPERIENCE = 2;
        const PASSIVE_EFFECTS = 4;
        const GROWTH = 8;
        const AIR_TRAVEL = 16;
        const THROWN_FLIGHT = 32;
        const GROUND_NAVIGATION = 64;
    }
}

impl ActorWork {
    fn enabled(server: &Server) -> Self {
        let mut kinds = Self::EXPERIENCE | Self::PASSIVE_EFFECTS | Self::THROWN_FLIGHT;
        kinds.set(Self::ITEM, ItemEntity::timers_unobserved(server));
        kinds.set(
            Self::GROWTH | Self::AIR_TRAVEL | Self::GROUND_NAVIGATION,
            !plugins_observe_entity_ticks(server),
        );
        kinds
    }

    fn of(base: &Entity) -> Self {
        if base.entity_type == &EntityType::ITEM {
            Self::ITEM
        } else if base.entity_type == &EntityType::EXPERIENCE_ORB {
            Self::EXPERIENCE
        } else if supports_regional_flight(base.entity_type) {
            Self::THROWN_FLIGHT
        } else {
            let mut work = Self::empty();
            work.set(Self::PASSIVE_EFFECTS, base.regional_effects.load(Relaxed));
            work.set(Self::GROWTH, has_mob_growth(base));
            work.set(Self::AIR_TRAVEL, supports_regional_travel(base.entity_type));
            work.set(
                Self::GROUND_NAVIGATION,
                supports_regional_navigation(base.entity_type),
            );
            work
        }
    }
}

pub(super) fn has_mob_growth(base: &Entity) -> bool {
    base.entity_type.mob && base.age.load(Relaxed) != 0
}

pub(super) fn has_mob_work(base: &Entity) -> bool {
    ActorWork::of(base).intersects(
        ActorWork::PASSIVE_EFFECTS
            | ActorWork::GROWTH
            | ActorWork::AIR_TRAVEL
            | ActorWork::GROUND_NAVIGATION,
    )
}

thread_local! {
    static ACTOR_DEADLINE: Cell<Option<(i32, TickDeadline)>> = const { Cell::new(None) };
}

pub fn actor_deadline(id: i32) -> Option<TickDeadline> {
    ACTOR_DEADLINE
        .get()
        .filter(|&(actor, _)| actor == id)
        .map(|(_, deadline)| deadline)
}

pub(super) fn tick_actor_with_deadline(
    id: i32,
    deadline: Option<TickDeadline>,
    tick: impl FnOnce(),
) {
    struct RestoreDeadline(Option<(i32, TickDeadline)>);
    impl Drop for RestoreDeadline {
        fn drop(&mut self) {
            ACTOR_DEADLINE.set(self.0);
        }
    }
    let _restore = RestoreDeadline(ACTOR_DEADLINE.replace(deadline.map(|step| (id, step))));
    tick();
}

#[derive(Clone, Copy)]
struct ActorSlot {
    owner: RegionId,
    index: usize,
}

#[derive(Clone, Default)]
pub(super) struct RegionalActors {
    kinds: ActorWork,
    // A running job can keep an older plan. A crossing copies only the affected
    // actor lists, not the Arc of every entity in every other region.
    #[expect(
        clippy::rc_buffer,
        reason = "Arc::make_mut permits push and swap_remove in a private region snapshot."
    )]
    by_region: FxHashMap<RegionId, Arc<Vec<Arc<dyn EntityBase>>>>,
    assigned: FxHashMap<i32, ActorSlot>,
}

impl RegionalActors {
    pub(super) fn contains(&self, entity_id: i32) -> bool {
        self.assigned.contains_key(&entity_id)
    }

    fn registered(&self, entity_id: i32) -> Option<(RegionId, &Arc<dyn EntityBase>)> {
        let slot = self.assigned.get(&entity_id)?;
        Some((
            slot.owner,
            self.by_region.get(&slot.owner)?.get(slot.index)?,
        ))
    }

    pub(super) fn includes(&self, actor: &Arc<dyn EntityBase>) -> bool {
        self.registered(actor.get_entity().entity_id)
            .is_some_and(|(_, current)| Arc::ptr_eq(current, actor))
    }

    fn owns(&self, owner: RegionId, actor: &Arc<dyn EntityBase>) -> bool {
        self.registered(actor.get_entity().entity_id)
            .is_some_and(|(assigned, current)| assigned == owner && Arc::ptr_eq(current, actor))
    }

    /// The authoritative entity list has one entry per live ID. A replacement
    /// with the same ID and owner must still invalidate an old actor snapshot.
    fn matches<'a>(
        &self,
        mut actors: impl Iterator<Item = (RegionId, &'a Arc<dyn EntityBase>)>,
    ) -> bool {
        let mut count = 0;
        actors.all(|(owner, actor)| {
            count += 1;
            self.owns(owner, actor)
        }) && count == self.assigned.len()
    }

    pub(super) fn assign(&mut self, owner: RegionId, actor: Arc<dyn EntityBase>) {
        self.kinds |= ActorWork::of(actor.get_entity());
        self.insert(owner, actor);
    }

    fn insert(&mut self, owner: RegionId, actor: Arc<dyn EntityBase>) {
        let id = actor.get_entity().entity_id;
        if let Some((previous, registered)) = self.registered(id) {
            if previous == owner && Arc::ptr_eq(registered, &actor) {
                return;
            }
            self.unassign(id);
        }
        let actors = Arc::make_mut(self.by_region.entry(owner).or_default());
        self.assigned.insert(
            id,
            ActorSlot {
                owner,
                index: actors.len(),
            },
        );
        actors.push(actor);
    }

    fn unassign(&mut self, entity_id: i32) -> Option<Arc<dyn EntityBase>> {
        let slot = self.assigned.remove(&entity_id)?;
        let Entry::Occupied(mut entry) = self.by_region.entry(slot.owner) else {
            return None;
        };
        let actors = Arc::make_mut(entry.get_mut());
        let actor = actors.swap_remove(slot.index);
        if let Some(swapped) = actors.get(slot.index)
            && let Some(moved) = self.assigned.get_mut(&swapped.get_entity().entity_id)
        {
            moved.index = slot.index;
        }
        if actors.is_empty() {
            entry.remove();
        }
        Some(actor)
    }
}

impl World {
    pub(super) fn advance_regional_navigation(
        self: &Arc<Self>,
        server: &Server,
        owner: RegionId,
        extent: &RegionChunks,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) {
        if plugins_observe_entity_ticks(server) {
            return;
        }
        let (Some(_native), Some(_checkpoint)) = (
            server.plugin_manager.try_without_native_code(),
            server.try_entity_save_guard(),
        ) else {
            return;
        };
        let Ok(time) = self.level_time.try_lock() else {
            return;
        };
        let world_age = time.world_age as u64;
        drop(time);
        let (Ok(_snapshot), Ok(plan)) = (
            self.entity_chunk_changes.snapshot.try_read(),
            self.regional_actors.try_read(),
        ) else {
            return;
        };
        let Some(actors) = plan
            .by_region
            .get(&owner)
            .filter(|actors| !actors.is_empty())
        else {
            return;
        };
        let layout = self.region_layout.load();
        // Owner numbers are reused. A retired job must not advance the new
        // extent's cursor, even when it finds no eligible actor to commit.
        if layout
            .chunks(owner)
            .is_none_or(|current| !Arc::ptr_eq(current, extent))
        {
            return;
        }
        let Some(cursor) = layout.navigation_cursor(owner) else {
            return;
        };
        let mut changes = None;
        let next = scan_navigation_window(actors.len(), cursor.load(Relaxed), |index| {
            let actor = &actors[index];
            let base = actor.get_entity();
            if !supports_regional_navigation(base.entity_type)
                || base.is_removed()
                || !owns(base.chunk_pos.load())
            {
                return false;
            }
            let Some(mob) = actor.get_mob() else {
                return false;
            };
            let changes = changes.get_or_insert_with(|| self.regional_navigation_changes(owns));
            if let Some((nodes, pending)) = mob
                .get_mob_entity()
                .try_update_regional_navigation(self, owner, extent, changes, world_age)
            {
                let action = if pending {
                    "Planned a requested ground path on its region"
                } else {
                    "Replanned a ground path on its region"
                };
                tracing::trace!(entity = base.entity_id, region = owner, nodes, "{action}");
            }
            true
        });
        cursor.store(next, Relaxed);
    }

    pub(super) fn publish_region_layout(&self, layout: &Arc<RegionLayout>, coordinated: bool) {
        let previous = self.region_layout.load();
        if Arc::ptr_eq(&previous, layout) {
            return;
        }
        if previous.shares_active_regions(layout) {
            self.region_layout.store(layout.clone());
            return;
        }
        let activates_chunks = layout.activates_chunks_from(&previous);

        let mut published = self
            .regional_actors
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if !coordinated && let Some(server) = self.server.upgrade() {
            let mut reassigned = RegionalActors {
                kinds: ActorWork::enabled(&server),
                ..Default::default()
            };
            for actor in published
                .by_region
                .values()
                .flat_map(|actors| actors.iter())
            {
                let base = actor.get_entity();
                if reassigned.kinds.intersects(ActorWork::of(base))
                    && !base.is_removed()
                    && std::ptr::eq(base.world.load().as_ref(), self)
                    && let Some(owner) = layout.active_owner(base.chunk_pos.load())
                {
                    reassigned.assign(owner, actor.clone());
                }
            }
            if activates_chunks {
                // An actor can stay loaded just outside simulation distance.
                // Pick up its work when the extent opens, before the world ticks actors.
                for actor in self.entities.load().iter() {
                    let base = actor.get_entity();
                    let pos = base.chunk_pos.load();
                    if reassigned.kinds.intersects(ActorWork::of(base))
                        && !base.is_removed()
                        && previous.active_owner(pos).is_none()
                        && let Some(owner) = layout.active_owner(pos)
                        && std::ptr::eq(base.world.load().as_ref(), self)
                        && !reassigned.includes(actor)
                    {
                        reassigned.assign(owner, actor.clone());
                    }
                }
            }
            if reassigned.kinds != published.kinds
                || !published.matches(
                    reassigned.by_region.iter().flat_map(|(&owner, actors)| {
                        actors.iter().map(move |actor| (owner, actor))
                    }),
                )
            {
                *published = Arc::new(reassigned);
            }
        }
        // A dispatched owner reads the matching drop plan when it acquires its permit.
        let previous = self.publish_entity_chunk_layout(layout);
        drop(published);
        previous.transfer_regional_inputs(layout);
        if activates_chunks {
            self.resume_regional_player_work(&previous, layout);
        }
    }

    pub(super) fn assign_regional_actors(
        &self,
        server: &Server,
        tickable: &[(&Arc<dyn EntityBase>, Vector2<i32>)],
        regional: bool,
        previous: &Arc<RegionalActors>,
    ) -> Arc<RegionalActors> {
        let kinds = if regional {
            ActorWork::enabled(server)
        } else {
            ActorWork::empty()
        };
        let layout = self.region_layout.load();
        let candidates = if regional { tickable } else { &[] };
        let assignments = candidates.iter().filter_map(|&(actor, _)| {
            let base = actor.get_entity();
            if !kinds.intersects(ActorWork::of(base))
                || base.is_removed()
                || !std::ptr::eq(base.world.load().as_ref(), self)
            {
                return None;
            }
            Some((layout.active_owner(base.chunk_pos.load())?, actor))
        });
        if kinds == previous.kinds && previous.matches(assignments.clone()) {
            // No temporary map, actor-vector copies or Arc churn on a stable tick.
            return self
                .regional_actors
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
        let mut next = RegionalActors {
            kinds,
            ..Default::default()
        };
        for (owner, actor) in assignments {
            next.insert(owner, actor.clone());
        }
        self.publish_scanned_actors(previous, next, regional.then_some(layout.as_ref()))
    }

    fn publish_scanned_actors(
        &self,
        previous: &Arc<RegionalActors>,
        next: RegionalActors,
        scanned: Option<&RegionLayout>,
    ) -> Arc<RegionalActors> {
        let mut published = self
            .regional_actors
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // An empty region may be replaced without changing the actor plan.
        // Fence both snapshots under the assignment lock. A coordinated tick
        // has quiesced regional work and must clear the plan unconditionally.
        if scanned.is_none_or(|layout| {
            Arc::ptr_eq(&published, previous)
                && layout.shares_active_regions(&self.region_layout.load())
        }) {
            *published = Arc::new(next);
        }
        published.clone()
    }

    pub(crate) fn move_actor_across_chunks(&self, entity: &Entity, commit_position: impl FnOnce()) {
        // Keep retirement and layout publication out until the position and assignment agree.
        let still_here =
            || !entity.is_removed() && std::ptr::eq(entity.world.load().as_ref(), self);
        let plan = self
            .regional_actors
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !plan.kinds.intersects(ActorWork::of(entity)) && !plan.contains(entity.entity_id) {
            if still_here() {
                commit_position();
            }
            return;
        }
        drop(plan);
        let mut published = self
            .regional_actors
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if still_here() {
            commit_position();
            self.refresh_actor_owner(&mut published, entity);
        }
    }

    pub(crate) fn offer_mob_regional_work(&self, entity: &Entity) {
        let mut published = self
            .regional_actors
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if published.contains(entity.entity_id) {
            // A world scan may have observed the actor without pending work.
            Arc::make_mut(&mut published);
        }
        self.refresh_actor_owner(&mut published, entity);
    }

    fn refresh_actor_owner(&self, published: &mut Arc<RegionalActors>, entity: &Entity) {
        let layout = self.region_layout.load();
        let owner = if published.kinds.intersects(ActorWork::of(entity))
            && !entity.is_removed()
            && std::ptr::eq(entity.world.load().as_ref(), self)
        {
            layout.active_owner(entity.chunk_pos.load())
        } else {
            None
        };
        let id = entity.entity_id;
        if let Some((previous, current)) = published.registered(id)
            && std::ptr::eq(current.get_entity(), entity)
        {
            if Some(previous) != owner {
                let plan = Arc::make_mut(published);
                if let (Some(actor), Some(owner)) = (plan.unassign(id), owner) {
                    plan.assign(owner, actor);
                }
            }
            return;
        }
        // A delayed move from an older incarnation cannot evict the new one.
        if let Some(owner) = owner
            && let Some(actor) = self.entity_index.by_id(&self.entities.load_full(), id)
            && std::ptr::eq(actor.get_entity(), entity)
        {
            Arc::make_mut(published).assign(owner, actor);
        }
    }

    pub(super) fn reset_region_layout(&self) {
        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut published = self
            .regional_actors
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if !published.kinds.is_empty() {
            *published = Arc::default();
        }
        let empty = Arc::<RegionLayout>::default();
        let previous = self.publish_entity_chunk_layout(&empty);
        drop(published);
        previous.transfer_regional_inputs(&empty);
        // A resumed world must replace its retired queues even when players
        // have stayed in the same chunks during a freeze.
        tracker.tick_regions.active_chunks_changed();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Orders actor steps and their packets under the same assignment guards"
    )]
    pub(super) fn advance_regional_actors(
        &self,
        server: &Server,
        owner: RegionId,
        deadline: TickDeadline,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) {
        let Ok(published) = self.regional_actors.try_read() else {
            return;
        };
        let plan = published.clone();
        drop(published);
        let Some(actors) = plan.by_region.get(&owner) else {
            return;
        };
        let item_timers = ItemEntity::timers_unobserved(server);
        let native = server.plugin_manager.try_without_native_code();
        let pickups = native.is_some() && Self::regional_pickups_unobserved(server);
        let orb_pickups = native.is_some() && Self::regional_experience_pickups_unobserved(server);
        let mob_growth = native.is_some() && !plugins_observe_entity_ticks(server);
        let actor_packets = native.is_some()
            && !server.plugin_manager.has_handlers::<PacketSentEvent>()
            && !server
                .plugin_manager
                .has_handlers::<BedrockConnectionPacketSentEvent>();
        let mob_packets = mob_growth && actor_packets;
        let mut expired = Vec::new();
        let mut collected = FxHashSet::default();
        let mut java_recipients = FxHashMap::default();
        for actor in actors.iter() {
            let base = actor.get_entity();
            let chunk = base.chunk_pos.load();
            if base.is_removed() || !owns(chunk) {
                continue;
            }
            // Route planning has a separate, bounded pass. Navigation-only
            // entries do not need a motion permit, assignment recheck or packet.
            if base.entity_type.mob
                && !base.regional_effects.load(Relaxed)
                && !has_mob_growth(base)
                && !supports_regional_travel(base.entity_type)
            {
                continue;
            }
            // Pin residency and the current assignment through timers and motion.
            let Ok(_snapshot) = self.entity_chunk_changes.snapshot.try_read() else {
                break;
            };
            let Ok(published) = self.regional_actors.try_read() else {
                break;
            };
            if !published.owns(owner, actor) {
                continue;
            }
            let publish = |java_recipients: &mut FxHashMap<u64, Arc<ClientPlatform>>| {
                if owns(base.chunk_pos.load()) {
                    self.entity_tracker.try_publish_regional_actor_move(
                        self,
                        server,
                        actor,
                        java_recipients,
                    );
                }
            };
            let actor_data = actor.as_ref() as &dyn Any;
            if item_timers && let Some(item) = actor_data.downcast_ref::<ItemEntity>() {
                let TryResult::Present(loaded) = self.level.loaded_chunks.try_get(&chunk) else {
                    continue;
                };
                let step = item.advance_regional_timers(owner, deadline, || {
                    !base.is_removed()
                        && std::ptr::eq(base.world.load().as_ref(), self)
                        && base.chunk_pos.load() == chunk
                        && owns(chunk)
                });
                drop(loaded);
                match step {
                    RegionalItemStep::Advanced if native.is_some() => {
                        if pickups
                            && self.try_collect_regional_drop(
                                server,
                                actor,
                                item,
                                owns,
                                &mut java_recipients,
                            ) == Some(GroundPickup::Full)
                        {
                            collected.insert(base.entity_id);
                        } else {
                            item.try_regional_motion(self, chunk, owner, deadline, owns, || {
                                publish(&mut java_recipients);
                            });
                        }
                    }
                    RegionalItemStep::Expired => expired.push(actor),
                    _ => {}
                }
            } else if native.is_some()
                && let Some(orb) = actor_data.downcast_ref::<ExperienceOrbEntity>()
                && let Some(_checkpoint) = server.try_entity_save_guard()
            {
                if orb_pickups
                    && self
                        .try_collect_regional_orb(server, actor, orb, owns, &mut java_recipients)
                        .is_some()
                {
                    collected.insert(base.entity_id);
                    continue;
                }
                orb.try_regional_orb_tick(self, chunk, owner, deadline, owns, || {
                    publish(&mut java_recipients);
                });
                if orb.has_expired() {
                    expired.push(actor);
                }
            } else if actor_packets
                && let Some(thrown) = regional_thrown_item(actor.as_ref())
                && let Some(_checkpoint) = server.try_entity_save_guard()
            {
                thrown.try_regional_flight(self, chunk, owner, deadline, owns, || {
                    thrown.queue_regional_java_velocity(self, &mut java_recipients);
                    publish(&mut java_recipients);
                });
            } else if native.is_some()
                && let Some(living) = actor.get_living_entity()
            {
                let effects = base.regional_effects.load(Relaxed);
                let grows = mob_growth && has_mob_growth(base);
                let velocity = base.velocity.load();
                let travels = mob_packets
                    && supports_regional_travel(base.entity_type)
                    && velocity.y <= -0.003
                    && (!base.on_ground.load(Relaxed)
                        || velocity.horizontal_length_squared() > 0.0
                        || living.movement_input.load().z > 0.0);
                if !(effects || grows || travels) {
                    continue;
                }
                let Some(_checkpoint) = server.try_entity_save_guard() else {
                    continue;
                };
                let TryResult::Present(loaded) = self.level.loaded_chunks.try_get(&chunk) else {
                    continue;
                };
                let still_owned = || {
                    !base.is_removed()
                        && std::ptr::eq(base.world.load().as_ref(), self)
                        && base.chunk_pos.load() == chunk
                        && owns(chunk)
                };
                if effects {
                    living.advance_regional_effects(deadline, still_owned, |expired, data| {
                        self.entity_tracker.try_publish_regional_effect_changes(
                            self,
                            server,
                            actor.as_ref(),
                            expired,
                            data,
                            &mut java_recipients,
                        )
                    });
                }
                if grows && let Some(ageable) = actor.get_mob().and_then(|mob| mob.as_ageable()) {
                    if let Some(age) = advance_regional_growth(ageable, deadline, || {
                        still_owned() && living.is_alive() && !living.is_dead_or_dying()
                    }) {
                        tracing::trace!(
                            entity = base.entity_id,
                            age,
                            "Advanced growth on the mob region"
                        );
                    } else if mob_packets
                        && still_owned()
                        && let Some(delivered) = try_mature_on_region(
                            actor.as_ref(),
                            ageable,
                            self,
                            deadline,
                            owns,
                            &mut java_recipients,
                        )
                    {
                        if !delivered {
                            self.regional_entity_updates
                                .0
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(RegionalEntityUpdate::Matured(actor.clone()));
                        }
                        tracing::trace!(entity = base.entity_id, "Matured livestock on its region");
                    }
                }
                drop(loaded);
                if travels {
                    living.try_regional_travel(actor.as_ref(), self, owner, deadline, owns, || {
                        publish(&mut java_recipients);
                    });
                }
            }
        }
        EntityTracker::flush_regional_java_packets(java_recipients);
        self.finish_regional_drop_removals(server, collected);
        drop(native);
        if !expired.is_empty() {
            self.expire_regional_drops(server, owner, &expired, owns);
        }
    }

    fn expire_regional_drops(
        &self,
        server: &Server,
        owner: RegionId,
        actors: &[&Arc<dyn EntityBase>],
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) {
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            return;
        };
        let Some(_checkpoint) = server.try_entity_save_guard() else {
            return;
        };
        let Ok(_snapshot) = self.entity_chunk_changes.snapshot.try_read() else {
            return;
        };
        let Ok(published) = self.regional_actors.try_read() else {
            return;
        };
        let Ok(mut pending) = self.regional_entity_updates.0.try_lock() else {
            return;
        };

        let mut discarded = FxHashSet::default();
        for &actor in actors {
            let base = actor.get_entity();
            let chunk = base.chunk_pos.load();
            if !published.owns(owner, actor) || !owns(chunk) {
                continue;
            }
            let TryResult::Present(_loaded) = self.level.loaded_chunks.try_get(&chunk) else {
                continue;
            };
            let _ = base.try_with_unmounted_actor(|| {
                let actor_data = actor.as_ref() as &dyn Any;
                let expired = actor_data.downcast_ref::<ItemEntity>().is_some_and(|item| {
                    item.has_expired() && ItemEntity::timers_unobserved(server)
                }) || actor_data
                    .downcast_ref::<ExperienceOrbEntity>()
                    .is_some_and(ExperienceOrbEntity::has_expired);
                if base.chunk_pos.load() == chunk
                    && std::ptr::eq(base.world.load().as_ref(), self)
                    && expired
                    && base.mark_discarded()
                {
                    discarded.insert(base.entity_id);
                    pending.push(RegionalEntityUpdate::Removed(actor.clone()));
                }
            });
        }
        self.finish_regional_drop_removals(server, discarded);
    }

    fn finish_regional_drop_removals(&self, server: &Server, removed: FxHashSet<i32>) {
        if removed.is_empty() {
            return;
        }
        // One registry update for the batch. Viewers that require translation
        // or an observer remain paired for the world's queued cleanup.
        self.entities.rcu(|current| {
            current
                .iter()
                .filter(|actor| !removed.contains(&actor.get_entity().entity_id))
                .cloned()
                .collect::<Vec<_>>()
        });
        self.entity_tracker
            .try_publish_regional_drop_removals(self, server, removed);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        path::Path,
        time::{Duration, Instant},
    };

    use sculith_config::{
        AdvancedConfiguration, BasicConfiguration, telemetry::TelemetryConfig, world::WorldPreset,
    };
    use sculith_data::{
        Block, BlockStateId, effect::StatusEffect, entity::EntityType, item::Item,
        item_stack::ItemStack, potion::Effect,
    };
    use sculith_nbt::NbtCompound;
    use sculith_util::math::{position::BlockPos, vector3::Vector3};
    use sculith_world::chunk::ChunkData;

    use crate::data::VanillaData;
    use crate::entity::{
        ai::pathfinder::{NavigatorGoal, node::Node, path::Path as NavigationPath},
        living::RegionalActorDelivery,
        passive::cow::CowEntity,
    };

    use super::*;

    async fn test_server(root: &Path) -> Arc<Server> {
        let basic = BasicConfiguration {
            default_level_name: root.join("world").to_string_lossy().into_owned(),
            allow_chat_reports: false,
            allow_nether: false,
            allow_end: false,
            ..Default::default()
        };
        let mut advanced = AdvancedConfiguration::default();
        advanced.world.generator = WorldPreset::Flat;
        advanced.networking.bedrock.online_mode = false;
        Server::new(
            basic,
            advanced,
            TelemetryConfig::default(),
            VanillaData::default(),
            Vec::new(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_handoff_preserves_snapshots_but_rejects_a_reused_actor_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let actor = |id| -> Arc<dyn EntityBase> {
            Arc::new(ItemEntity::new_empty(Entity::from_uuid_with_id(
                id,
                uuid::Uuid::new_v4(),
                world.clone(),
                Vector3::new(0.5, 80.0, 0.5),
                &EntityType::ITEM,
            )))
        };
        let original = actor(1);
        let neighbor = actor(2);
        let distant = actor(3);
        let replacement = actor(1);
        let mut current = RegionalActors::default();
        current.assign(0, original.clone());
        current.assign(0, original.clone());
        current.assign(0, neighbor.clone());
        current.assign(2, distant.clone());
        assert_eq!(current.by_region[&0].len(), 2);
        let old = current.clone();

        current.assign(1, original.clone());
        assert!(current.owns(0, &neighbor));
        assert!(current.owns(1, &original));
        assert!(!current.owns(0, &original));
        assert!(old.owns(0, &original));
        assert!(Arc::ptr_eq(&old.by_region[&2], &current.by_region[&2]));
        assert!(!Arc::ptr_eq(&old.by_region[&0], &current.by_region[&0]));

        current.assign(1, replacement.clone());
        assert!(current.owns(1, &replacement));
        assert!(!current.includes(&original));
        assert_eq!(current.by_region[&1].len(), 1);
        assert!(!current.matches([(1, &original), (0, &neighbor), (2, &distant)].into_iter()));
        assert!(current.matches([(1, &replacement), (0, &neighbor), (2, &distant)].into_iter()));
        assert!(Arc::ptr_eq(
            &current.unassign(2).ok_or("missing swapped actor")?,
            &neighbor
        ));
        assert!(!current.by_region.contains_key(&0));
        assert!(current.unassign(2).is_none());

        let previous = world
            .regional_actors
            .read()
            .map_err(|_| "actor lock")?
            .clone();
        let scanned = world.region_layout.load_full();
        let latest = Arc::new(RegionLayout::default());
        world.region_layout.store(latest.clone());
        let stale = world.publish_scanned_actors(&previous, old, Some(&scanned));
        assert!(Arc::ptr_eq(&stale, &previous));
        let installed = world.publish_scanned_actors(&previous, current, Some(&latest));
        assert!(installed.includes(&replacement));
        assert!(!installed.includes(&original));
        let coordinated = world.publish_scanned_actors(&previous, RegionalActors::default(), None);
        assert!(coordinated.assigned.is_empty());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn thrown_flight_keeps_its_step_across_chunks_and_defers_a_hit() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let west = Vector2::new(0, 0);
        let east = Vector2::new(1, 0);
        let extent: RegionChunks = Arc::from([west, east]);
        let layout = Arc::new(RegionLayout::from_active(
            [(west, 0), (east, 0)].into_iter().collect(),
            std::iter::once((0, extent.clone())).collect(),
        ));
        *world.active_chunks.write().unwrap() = Arc::new([west, east].into_iter().collect());
        world.publish_region_layout(&layout, false);
        for chunk in [west, east] {
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        }
        let projectile = crate::entity::r#type::from_type(
            &EntityType::SNOWBALL,
            Vector3::new(14.0, 65.0, 8.5),
            &world,
            uuid::Uuid::new_v4(),
        );
        let base = projectile.get_entity();
        base.velocity.store(Vector3::new(1.3, 0.0, 0.0));
        world.add_entity_silent(projectile.clone());
        let previous = world.regional_actors.read().unwrap().clone();
        world.assign_regional_actors(&server, &[(&projectile, west)], true, &previous);
        let thrown = regional_thrown_item(projectile.as_ref()).unwrap();
        let first = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let second = TickDeadline {
            at: first.at + first.period,
            ..first
        };
        let third = TickDeadline {
            at: second.at + second.period,
            ..second
        };

        world.advance_region_time(0, &extent, first);
        assert_eq!(base.tick_count.load(Relaxed), 0);
        thrown.tick_from_world(projectile.as_ref(), &server, Some(first));
        assert_eq!(base.chunk_pos.load(), west);

        world.advance_region_time(0, &extent, second);
        let position = base.pos.load();
        assert_eq!(base.chunk_pos.load(), east);
        assert_eq!(base.tick_count.load(Relaxed), 2);
        assert!((position.x - 16.56113).abs() < 1.0e-8);
        thrown.tick_from_world(projectile.as_ref(), &server, Some(second));
        assert_eq!(base.pos.load(), position);
        assert_eq!(base.tick_count.load(Relaxed), 2);

        world
            .level
            .loaded_chunks
            .get(&east)
            .unwrap()
            .set_block_absolute_y(1, 64, 8, Block::STONE.default_state.id);
        world.advance_region_time(0, &extent, third);
        assert_eq!(base.pos.load(), position);
        assert_eq!(base.tick_count.load(Relaxed), 2);
        thrown.tick_from_world(projectile.as_ref(), &server, Some(third));
        assert_eq!(base.tick_count.load(Relaxed), 3);
        assert!(base.is_removed());
    }

    #[tokio::test]
    async fn a_ground_walker_can_plan_but_not_steer_on_the_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let home = Vector2::new(0, 0);
        let extent: RegionChunks = Arc::from([home]);
        let layout = Arc::new(RegionLayout::from_active(
            std::iter::once((home, 0)).collect(),
            std::iter::once((0, extent.clone())).collect(),
        ));
        world.publish_region_layout(&layout, false);
        *world
            .active_chunks
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(std::iter::once(home).collect());
        let chunk = ChunkData::empty_sync(0, 0);
        for x in 2..14 {
            for z in 2..14 {
                chunk.set_block_absolute_y(x, 63, z, Block::STONE.default_state.id);
            }
        }
        world.level.loaded_chunks.insert(home, chunk);

        let initial = Vector3::new(5.5, 64.0, 7.5);
        let wolf = crate::entity::r#type::from_type(
            &EntityType::WOLF,
            initial,
            &world,
            uuid::Uuid::new_v4(),
        );
        let base = wolf.get_entity();
        base.on_ground.store(true, Relaxed);
        world.add_entity_silent(wolf.clone());
        let mob = wolf.get_mob().ok_or("missing walker")?.get_mob_entity();
        let control = mob.steered();
        let target = BlockPos::new(11, 64, 7);
        control
            .navigator()
            .set_progress(NavigatorGoal::new(initial, target.0.to_f64(), 1.0));
        let run = |extent: &RegionChunks| {
            world.advance_regional_navigation(&server, 0, extent, &|pos| pos == home)
        };
        let cursor = layout.navigation_cursor(0).ok_or("missing owner cursor")?;
        cursor.store(17, Relaxed);
        run(&Arc::from([home]));
        assert_eq!(cursor.load(Relaxed), 17);
        assert!(control.navigator().get_path().is_none());

        mob.set_no_ai(true);
        run(&extent);
        assert!(control.navigator().get_path().is_none());
        mob.set_no_ai(false);
        let permit = base
            .hold_actor_motion()
            .ok_or("missing walker motion permit")?;
        run(&extent);
        drop(permit);
        assert!(control.navigator().get_path().is_none());
        let busy = control.navigator();
        mob.on_navigation_block_changed(target, world.uuid, 1);
        drop(busy);
        run(&extent);
        assert!(control.navigator().get_path().is_none());
        mob.process_navigation_updates();
        run(&extent);
        assert!(
            control
                .navigator()
                .get_path()
                .is_some_and(NavigationPath::can_reach)
        );
        assert!(!supports_regional_travel(base.entity_type));
        assert_eq!(base.pos.load(), initial);
        assert_eq!(base.tick_count.load(Relaxed), 0);
        server.shutdown().await;
        Ok(())
    }

    #[test]
    fn navigation_search_bounds_empty_scans_and_resumes_at_the_next_entry() {
        let mut visited = Vec::new();
        let count = REGIONAL_NAVIGATION_SCAN_LIMIT * 2 + 3;
        let mut cursor = 0;
        for _ in 0..3 {
            cursor = scan_navigation_window(count, cursor, |index| {
                visited.push(index);
                false
            });
        }
        assert_eq!(visited.len(), 3 * REGIONAL_NAVIGATION_SCAN_LIMIT);
        assert_eq!(cursor, visited.len() % count);
        assert!(
            visited
                .iter()
                .copied()
                .eq((0..count).cycle().take(visited.len()))
        );
    }

    #[test]
    fn navigation_search_caps_attempts_after_a_sparse_prefix_and_wraps_a_shrunk_roster() {
        let mut visited = Vec::new();
        let next = scan_navigation_window(12, 20, |index| {
            visited.push(index);
            index.is_multiple_of(2)
        });
        assert_eq!(visited, [8, 9, 10, 11, 0, 1, 2]);
        assert_eq!(next, 3);
        visited.clear();
        let end = scan_navigation_window(3, usize::MAX, |index| {
            visited.push(index);
            true
        });
        assert_eq!(visited.len(), 3);
        assert_eq!(end, usize::MAX % 3);
        assert_eq!(scan_navigation_window(0, next, |_| true), 0);
    }

    #[tokio::test]
    async fn regional_path_budget_reaches_a_later_livestock_actor() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let home = Vector2::new(0, 0);
        let extent: RegionChunks = Arc::from([home]);
        let layout = Arc::new(RegionLayout::from_active(
            std::iter::once((home, 0)).collect(),
            std::iter::once((0, extent.clone())).collect(),
        ));
        world.publish_region_layout(&layout, false);
        *world.active_chunks.write().unwrap() = Arc::new(std::iter::once(home).collect());
        world.level_time.lock().unwrap().world_age = 42;
        let chunk = ChunkData::empty_sync(home.x, home.y);
        for x in 2..14 {
            for z in 2..14 {
                chunk.set_block_absolute_y(x, 63, z, Block::STONE.default_state.id);
            }
        }
        world.level.loaded_chunks.insert(home, chunk.clone());

        let spawn = || {
            let cow = CowEntity::new(Entity::new(
                world.clone(),
                Vector3::new(5.5, 64.0, 7.5),
                &EntityType::COW,
            ));
            cow.get_entity().on_ground.store(true, Relaxed);
            world.add_entity_silent(cow.clone());
            cow
        };
        for _ in 0..REGIONAL_NAVIGATORS_PER_STEP {
            spawn();
        }
        let later = spawn();
        let target = BlockPos::new(11, 64, 7);
        let route = NavigationPath::new(vec![Node::new(target)], target, true);
        let mob = &later.mob_entity;
        assert!(
            mob.steered()
                .navigator()
                .move_to_path(Some(route), 1.0, &mob.living_entity)
        );
        let nodes = || {
            mob.steered()
                .navigator()
                .get_path()
                .map_or(0, NavigationPath::get_node_count)
        };
        let glass = Block::GLASS.default_state.id;
        for y in 64..=65 {
            chunk.set_block_absolute_y(8, y, 7, glass);
            world.queue_regional_edit_update(BlockPos::new(8, y, 7), BlockStateId::AIR, glass);
        }
        let owns = |pos| pos == home;
        world.advance_regional_navigation(&server, 0, &extent, &owns);
        assert_eq!(
            nodes(),
            1,
            "the region may attempt only four routes per step"
        );
        world.advance_regional_navigation(&server, 0, &extent, &owns);
        assert!(
            nodes() > 1,
            "the fifth entry receives a turn on the next step"
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_handoff_in_another_region_preserves_the_running_item_step() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let home = Vector2::new(0, 0);
        let origin = Vector2::new(10, 0);
        let destination = Vector2::new(20, 0);
        let layout = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(home, 0), (origin, 1), (destination, 2)]),
            FxHashMap::from_iter([
                (0, [home].into()),
                (1, [origin].into()),
                (2, [destination].into()),
            ]),
        ));
        world.publish_region_layout(&layout, false);
        world
            .level
            .loaded_chunks
            .insert(home, ChunkData::empty_sync(home.x, home.y));

        let position =
            |chunk: Vector2<i32>| Vector3::new(f64::from(chunk.x) * 16.0 + 8.0, 80.0, 8.0);
        let spawn = |chunk| -> Arc<dyn EntityBase> {
            let item = Arc::new(ItemEntity::new(
                Entity::new(world.clone(), position(chunk), &EntityType::ITEM),
                ItemStack::new(1, &Item::STONE),
            ));
            world.add_entity_silent(item.clone());
            item
        };
        let local = spawn(home);
        let crossing = spawn(origin);
        let previous = world.regional_actors.read().unwrap().clone();
        world.assign_regional_actors(
            &server,
            &[(&local, home), (&crossing, origin)],
            true,
            &previous,
        );

        let moved = Cell::new(false);
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        world.advance_regional_actors(&server, 0, deadline, &|chunk| {
            // Place the handoff after the running job has read its actor list.
            if !moved.replace(true) {
                crossing.get_entity().set_pos(position(destination));
            }
            layout.owner(chunk) == Some(0)
        });
        let current = world.regional_actors.read().unwrap().clone();
        assert_eq!(current.assigned[&crossing.get_entity().entity_id].owner, 2);
        let mut data = NbtCompound::new();
        local.write_nbt(&mut data);
        assert_eq!(
            data.get_short("PickupDelay"),
            Some(i16::from(ItemEntity::DEFAULT_PICKUP_DELAY - 1))
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn an_inactive_mob_resumes_effect_work_when_its_region_is_published() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let west = Vector2::new(0, 0);
        let east = Vector2::new(10, 0);
        let layout = |east_owner| {
            let mut owners = FxHashMap::from_iter([(west, 0)]);
            let mut regions = FxHashMap::from_iter([(0, [west].into())]);
            if let Some(id) = east_owner {
                owners.insert(east, id);
                regions.insert(id, [east].into());
            }
            Arc::new(RegionLayout::from_active(owners, regions))
        };
        for chunk in [west, east] {
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        }
        let inactive = layout(None);
        world.publish_region_layout(&inactive, false);

        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(168.0, 80.0, 8.0),
            &world,
            uuid::Uuid::new_v4(),
        );
        let id = pig.get_entity().entity_id;
        let living = pig.get_living_entity().unwrap();
        world.add_entity_silent(pig.clone());
        let vision = &StatusEffect::NIGHT_VISION;
        living.add_effect(Effect {
            effect_type: vision,
            duration: 4,
            amplifier: 0,
            ambient: false,
            show_particles: false,
            show_icon: false,
            blend: false,
        });
        let remaining = || living.get_effect(vision).unwrap().duration;
        assert!(!world.regional_actors.read().unwrap().contains(id));

        let at = Instant::now();
        let period = Duration::from_millis(50);
        let step = |layout: &RegionLayout, owner, ticks| {
            world.advance_region_time(
                owner,
                layout.chunks(owner).unwrap(),
                TickDeadline {
                    at: at + period * ticks,
                    period,
                },
            );
        };
        let first = layout(Some(1));
        world.publish_region_layout(&first, false);
        step(&first, 1, 0);
        assert_eq!(remaining(), 3);
        world.publish_region_layout(&inactive, false);
        step(&first, 1, 1);
        assert_eq!(remaining(), 3);
        assert!(!world.regional_actors.read().unwrap().contains(id));

        let next = layout(Some(2));
        world.publish_region_layout(&next, false);
        step(&next, 2, 0);
        assert_eq!(remaining(), 3);
        step(&next, 2, 2);
        assert_eq!(remaining(), 2);
        assert_eq!(world.regional_actors.read().unwrap().assigned[&id].owner, 2);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_mob_keeps_its_effect_deadline_and_pending_work_across_regions() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let west = Vector2::new(0, 0);
        let east = Vector2::new(8, 0);
        let layout = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(west, 0), (east, 1)]),
            FxHashMap::from_iter([(0, [west].into()), (1, [east].into())]),
        ));
        world.publish_region_layout(&layout, false);
        for chunk in [west, east] {
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        }

        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(8.0, 80.0, 8.0),
            &world,
            uuid::Uuid::new_v4(),
        );
        let base = pig.get_entity();
        base.has_no_gravity.store(true, Relaxed);
        pig.get_mob().unwrap().get_mob_entity().set_no_ai(true);
        world.add_entity_silent(pig.clone());
        let previous = world.regional_actors.read().unwrap().clone();
        world.assign_regional_actors(&server, &[(&pig, west)], true, &previous);
        let living = pig.get_living_entity().unwrap();
        let vision = &StatusEffect::NIGHT_VISION;
        let add = || {
            living.add_effect(Effect {
                effect_type: vision,
                duration: 2,
                amplifier: 0,
                ambient: false,
                show_particles: true,
                show_icon: true,
                blend: false,
            });
        };
        let remaining = || living.get_effect(vision).map(|effect| effect.duration);
        let first = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let next = TickDeadline {
            at: first.at + first.period,
            ..first
        };
        let step = |owner, deadline| {
            world.advance_region_time(owner, layout.chunks(owner).unwrap(), deadline);
        };
        add();
        step(0, first);
        assert_eq!(remaining(), Some(1));
        base.set_pos(Vector3::new(136.0, 80.0, 8.0));
        assert_eq!(
            world.regional_actors.read().unwrap().assigned[&base.entity_id].owner,
            1
        );
        step(0, next);
        step(1, first);
        assert_eq!(remaining(), Some(1));
        step(1, next);
        tick_actor_with_deadline(base.entity_id, Some(next), || {
            pig.tick(pig.as_ref(), &server);
        });
        step(1, next);
        assert_eq!(remaining(), Some(0));

        let later = TickDeadline {
            at: next.at + next.period,
            ..next
        };
        step(1, later);
        assert_eq!(remaining(), None);

        let stale = world.regional_actors.read().unwrap().clone();
        add();
        let plan = world.assign_regional_actors(&server, &[], true, &stale);
        assert_eq!(plan.assigned[&base.entity_id].owner, 1);
        let deadline = |ticks| TickDeadline {
            at: later.at + later.period * ticks,
            ..later
        };
        step(1, deadline(1));
        assert_eq!(remaining(), Some(1));
        step(1, deadline(2));
        assert_eq!(remaining(), Some(0));
        assert!(living.advance_regional_effects(deadline(3), || true, |_, _| None));
        assert_eq!(remaining(), Some(0));
        tick_actor_with_deadline(base.entity_id, Some(deadline(3)), || {
            pig.tick(pig.as_ref(), &server);
        });
        assert_eq!(remaining(), None);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn mob_growth_uses_one_deadline_across_world_and_region_handoffs() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let west = Vector2::new(0, 0);
        let east = Vector2::new(8, 0);
        let layout = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(west, 0), (east, 1)]),
            FxHashMap::from_iter([(0, [west].into()), (1, [east].into())]),
        ));
        world.publish_region_layout(&layout, false);
        for chunk in [west, east] {
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        }

        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(8.0, 80.0, 8.0),
            &world,
            uuid::Uuid::new_v4(),
        );
        let base = pig.get_entity();
        let mob = pig.get_mob().unwrap();
        let ageable = mob.as_ageable().unwrap();
        base.has_no_gravity.store(true, Relaxed);
        mob.get_mob_entity().set_no_ai(true);
        ageable.set_age(-3);
        let baby_height = base.get_dimensions(base.pose.load()).height;
        world.add_entity_silent(pig.clone());
        let previous = world.regional_actors.read().unwrap().clone();
        world.assign_regional_actors(&server, &[(&pig, west)], true, &previous);

        let start = Instant::now();
        let period = Duration::from_millis(50);
        let deadline = |step| TickDeadline {
            at: start + period * step,
            period,
        };
        let region_step = |owner, step| {
            world.advance_region_time(owner, layout.chunks(owner).unwrap(), deadline(step));
        };
        let world_step = |step| {
            tick_actor_with_deadline(base.entity_id, Some(deadline(step)), || {
                pig.tick(pig.as_ref(), &server);
            });
        };

        region_step(0, 0);
        world_step(0);
        assert_eq!(ageable.get_age(), -2);
        base.set_pos(Vector3::new(136.0, 80.0, 8.0));
        assert_eq!(
            world.regional_actors.read().unwrap().assigned[&base.entity_id].owner,
            1
        );
        region_step(0, 1);
        region_step(1, 0);
        assert_eq!(ageable.get_age(), -2);
        region_step(1, 1);
        region_step(1, 2);
        assert_eq!(ageable.get_age(), -1);
        assert_eq!(base.get_dimensions(base.pose.load()).height, baby_height);
        world_step(2);
        assert_eq!(ageable.get_age(), 0);
        assert!(base.get_dimensions(base.pose.load()).height > baby_height);

        ageable.set_age_locked(true);
        ageable.set_age(-3);
        region_step(1, 3);
        world_step(3);
        assert_eq!(ageable.get_age(), -3);
        ageable.set_age(2);
        region_step(1, 4);
        world_step(4);
        assert_eq!(ageable.get_age(), 1);
        region_step(1, 5);
        assert_eq!(ageable.get_age(), 0);

        world_step(6);
        ageable.set_age(2);
        region_step(1, 6);
        assert_eq!(ageable.get_age(), 2);
        ageable
            .get_ageable_data()
            .start_restored_growth(deadline(7));
        region_step(1, 7);
        assert_eq!(ageable.get_age(), 2);
        region_step(1, 8);
        assert_eq!(ageable.get_age(), 1);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn falling_livestock_shares_the_motion_deadline_with_its_world() {
        use sculith_data::Block;
        use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
        use sculith_world::world::BlockFlags;

        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let west = Vector2::new(0, 0);
        let east = Vector2::new(1, 0);
        let split = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(west, 0), (east, 1)]),
            FxHashMap::from_iter([(0, [west].into()), (1, [east].into())]),
        ));
        world.publish_region_layout(&split, false);
        for chunk in [west, east] {
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        }

        let origin = Vector3::new(15.875, 80.0, 8.5);
        let impulse = Vector3::new(0.25, -0.25, -0.0625);
        let cow = crate::entity::passive::cow::CowEntity::new(Entity::new(
            world.clone(),
            origin,
            &EntityType::COW,
        ));
        let base = cow.get_entity();
        base.first_tick.store(false, Relaxed);
        base.set_velocity(impulse);
        world.add_entity_silent(cow.clone());

        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let living = cow.get_living_entity().unwrap();
        world.advance_region_time(0, split.chunks(0).unwrap(), deadline);
        assert_eq!(base.pos.load(), origin);
        assert_eq!(base.velocity.load(), impulse);
        assert_eq!(living.fall_distance.load(), 0.0);

        let layout = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(west, 0), (east, 0)]),
            FxHashMap::from_iter([(0, [west, east].into())]),
        ));
        world.publish_region_layout(&layout, false);
        let chunks = layout.chunks(0).unwrap();
        world.advance_region_time(0, chunks, deadline);
        let moved = origin + impulse;
        assert_eq!(base.pos.load(), moved);
        assert_eq!(base.chunk_pos.load(), east);
        let velocity = base.velocity.load();
        assert_eq!(velocity.x, impulse.x * f64::from(0.91f32));
        assert_eq!(velocity.z, impulse.z * f64::from(0.91f32));
        assert_eq!(living.fall_distance.load(), 0.25);
        let leading_edge = BoundingBox::of_size(Vector3::new(16.5, 80.0, 8.5), 0.1, 0.1, 0.1);
        assert!(
            world
                .get_entities_at_box(&leading_edge)
                .iter()
                .any(|actor| { actor.get_entity().entity_id == base.entity_id })
        );
        world.advance_region_time(0, chunks, deadline);
        tick_actor_with_deadline(base.entity_id, Some(deadline), || {
            cow.tick(cow.as_ref(), &server);
        });
        assert_eq!(base.pos.load(), moved);
        assert_eq!(living.fall_distance.load(), 0.25);

        world.set_block_state(
            &BlockPos::new(16, 78, 8),
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
        let next = TickDeadline {
            at: deadline.at + deadline.period,
            ..deadline
        };
        world.advance_region_time(0, chunks, next);
        assert_eq!(base.pos.load(), moved);
        tick_actor_with_deadline(base.entity_id, Some(next), || {
            cow.tick(cow.as_ref(), &server);
        });
        assert!(base.pos.load().y < moved.y);
        assert!(living.fall_distance.load() > 0.25);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn stationary_livestock_matures_with_its_region_and_updates_the_index() {
        use sculith_data::Block;
        use sculith_util::math::{boundingbox::BoundingBox, position::BlockPos};
        use sculith_world::world::BlockFlags;

        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let chunk = Vector2::new(0, 0);
        let layout = Arc::new(RegionLayout::from_active(
            FxHashMap::from_iter([(chunk, 0)]),
            FxHashMap::from_iter([(0, [chunk].into())]),
        ));
        world.publish_region_layout(&layout, false);
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(0, 0));
        for x in 4..=12 {
            for z in 4..=12 {
                world.set_block_state(
                    &BlockPos::new(x, 79, z),
                    Block::STONE.default_state.id,
                    BlockFlags::empty(),
                );
            }
        }
        let mut actors = Vec::new();
        for (kind, x, z, width, height) in [
            (&EntityType::PIG, 6.5, 6.5, 0.9, 0.9),
            (&EntityType::COW, 10.5, 6.5, 0.9, 1.3),
            (&EntityType::SHEEP, 6.5, 10.5, 0.9, 1.3),
            (&EntityType::CHICKEN, 10.5, 10.5, 0.6, 0.8),
        ] {
            let position = Vector3::new(x, 80.0, z);
            let actor =
                crate::entity::r#type::from_type(kind, position, &world, uuid::Uuid::new_v4());
            let base = actor.get_entity();
            let initial = base.entity_dimension.load();
            assert_eq!((initial.width, initial.height), (width, height));
            let ageable = actor.get_mob().unwrap().as_ageable().unwrap();
            ageable.set_age(-1);
            let baby = base.entity_dimension.load();
            assert_eq!((baby.width, baby.height), (width / 2.0, height / 2.0));
            base.first_tick.store(false, Relaxed);
            world.add_entity_silent(actor.clone());
            actors.push((actor, position, (width, height)));
        }
        let assignments: Vec<_> = actors.iter().map(|(actor, ..)| (actor, chunk)).collect();
        let previous = world.regional_actors.read().unwrap().clone();
        world.assign_regional_actors(&server, &assignments, true, &previous);
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let pig = actors[0].0.get_entity();
        let before = pig.bounding_box.load();
        let upper_half = BoundingBox::of_size(Vector3::new(6.5, 80.7, 6.5), 0.1, 0.1, 0.1);
        assert!(world.get_entities_at_box(&upper_half).is_empty());
        let access = pig.hold_actor_motion();
        world.advance_region_time(0, layout.chunks(0).unwrap(), deadline);
        assert_eq!(pig.age.load(Relaxed), -1);
        let bounds = pig.bounding_box.load();
        assert_eq!((bounds.min, bounds.max), (before.min, before.max));
        drop(access);
        world.advance_region_time(0, layout.chunks(0).unwrap(), deadline);
        for (actor, position, size) in &actors {
            let base = actor.get_entity();
            assert_eq!(base.age.load(Relaxed), 0, "{}", base.entity_id);
            assert_eq!(base.pos.load(), *position);
            let dimensions = base.get_dimensions(base.pose.load());
            assert_eq!((dimensions.width, dimensions.height), *size);
            let bounds = base.bounding_box.load();
            let expected = Entity::make_bounding_box(base.entity_type, *position, &dimensions);
            assert_eq!((bounds.min, bounds.max), (expected.min, expected.max));
            let spawn = base
                .entity_type
                .get_spawn_bounding_box(position.x, position.y, position.z);
            assert_eq!((spawn.min, spawn.max), (expected.min, expected.max));
        }
        assert!(
            world
                .get_entities_at_box(&upper_half)
                .iter()
                .any(|actor| actor.get_entity().entity_id == pig.entity_id)
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn regional_regeneration_and_expiry_commit_once_on_the_same_deadline() {
        let folder = tempfile::tempdir().unwrap();
        let server = test_server(folder.path()).await;
        let world = server.worlds.load()[0].clone();
        let pig = crate::entity::r#type::from_type(
            &EntityType::PIG,
            Vector3::new(8.0, 80.0, 8.0),
            &world,
            uuid::Uuid::new_v4(),
        );
        let living = pig.get_living_entity().unwrap();
        let max_health = living.get_max_health();
        let previous = max_health - 0.5;
        living.set_health(previous);
        living.add_effect(Effect {
            effect_type: &StatusEffect::REGENERATION,
            duration: 12,
            amplifier: 2,
            ambient: false,
            show_particles: false,
            show_icon: false,
            blend: false,
        });
        living.add_effect(Effect {
            effect_type: &StatusEffect::NIGHT_VISION,
            duration: 0,
            amplifier: 0,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        });
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };

        assert!(living.advance_regional_effects(
            deadline,
            || true,
            |expired, batch| {
                assert_eq!(expired, [&StatusEffect::NIGHT_VISION]);
                assert_eq!(batch.health.unwrap().health, max_health);
                assert_eq!(batch.bedrock_particles, Some(0));
                assert!(batch.java.is_some());
                None
            }
        ));
        assert_eq!(living.health.load(), previous);
        assert!(living.has_effect(&StatusEffect::NIGHT_VISION));
        assert_eq!(
            living
                .get_effect(&StatusEffect::REGENERATION)
                .unwrap()
                .duration,
            12
        );

        assert!(living.advance_regional_effects(
            deadline,
            || true,
            |_, _| Some(RegionalActorDelivery::DELIVERED)
        ));
        assert_eq!(living.health.load(), max_health);
        assert!(!living.has_effect(&StatusEffect::NIGHT_VISION));
        assert_eq!(
            living
                .get_effect(&StatusEffect::REGENERATION)
                .unwrap()
                .duration,
            11
        );
        assert!(living.advance_regional_effects(
            deadline,
            || true,
            |_, _| { panic!("the same deadline was published twice") }
        ));
        assert_eq!(
            living
                .get_effect(&StatusEffect::REGENERATION)
                .unwrap()
                .duration,
            11
        );
        server.shutdown().await;
    }
}

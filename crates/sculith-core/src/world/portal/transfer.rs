//! Non-player travel commits under both simulation owners. A local teleport
//! would leave the actor registered, watched and saved in the departure world.

use super::{PortalProcessor, TeleportTransition, World};
use crate::{
    entity::{
        EntityBase,
        player::{Player, world_transfer::WorldTransferReservation},
    },
    server::Server,
};
use rustc_hash::FxHashSet;
use sculith_util::math::{pack_degrees, position::BlockPos, vector2::Vector2};
use sculith_world::level::LoadedColumns;
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

type Actor = Arc<dyn EntityBase>;

struct Arrival {
    world: Arc<World>,
    pos: Vector2<i32>,
    _terrain: LoadedColumns,
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let retired = self.world.level.mark_chunks_as_not_watched([self.pos]);
        self.world.queue_entity_chunk_changes(retired);
    }
}

pub struct PortalTransfer {
    source: Arc<World>,
    root: Actor,
    exit: TeleportTransition,
    rotation: f32,
    arrival: Arc<Arrival>,
}

struct Travelers {
    actors: Vec<Actor>,
    riders: Vec<(Arc<Player>, Actor)>,
}

impl PortalProcessor {
    pub(crate) async fn travel(self, source: Arc<World>, id: i32, stop: CancellationToken) {
        let destination = &self.destination_world;
        let transit = async {
            let Some(actor) = source.get_entity_by_id(id) else {
                return;
            };
            let transition = self
                .portal_type
                .resolve_portal(
                    &source,
                    destination.clone(),
                    actor.as_ref(),
                    self.source_portal.as_ref(),
                    self.contact_position
                        .unwrap_or_else(|| actor.get_entity().pos.load()),
                )
                .await;

            // A disconnect or another transfer may have won during generation.
            if let Some((exit, rotation)) = transition
                && !actor.get_entity().is_removed()
                && Arc::ptr_eq(&actor.get_entity().world.load(), &source)
                && source
                    .get_entity_by_id(id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &actor))
            {
                exit.send(source.clone(), actor, rotation).await;
            }
        };

        // Server shutdown joins these tasks before stopping the chunk workers.
        // Unloading just one world can also strand a pending terrain request.
        tokio::select! {
            biased;
            () = stop.cancelled() => {}
            () = source.level.cancel_token.cancelled() => {}
            () = destination.level.cancel_token.cancelled() => {}
            () = transit => {}
        }
    }
}

impl TeleportTransition {
    pub(crate) async fn send(self, source: Arc<World>, root: Actor, rotation: f32) {
        if Arc::ptr_eq(&source, &self.new_world) {
            root.teleport(self.position, self.yaw, self.pitch, self.new_world);
            return;
        }
        if let Some(player) = root.get_player() {
            if let Some(current) = source.get_player_by_id(root.get_entity().entity_id)
                && std::ptr::eq(current.as_ref(), player)
            {
                current.start_world_teleport(
                    self.new_world,
                    self.position,
                    self.yaw,
                    self.pitch,
                    Some(&source),
                );
            }
            return;
        }
        let Some(server) = source.server.upgrade() else {
            return;
        };
        let dest = &self.new_world;
        let pos = BlockPos::floored_v(self.position).chunk_position();
        let Ok(terrain) = dest.level.load_columns(vec![pos]).await else {
            return;
        };
        // Keep an unwatched destination resident through both the actor handoff
        // and any asynchronous player arrivals. Drop also runs on cancellation.
        let first = dest.level.mark_chunks_as_newly_watched(&[pos]);
        let arrival = Arc::new(Arrival {
            world: dest.clone(),
            pos,
            _terrain: terrain,
        });
        if !first.is_empty() {
            dest.request_entity_chunks(first);
        }
        let Ok(entities) = dest.level.get_entity_chunk(pos).await else {
            return;
        };
        if dest
            .level
            .get_entity_chunk_sync(&pos)
            .is_none_or(|current| !Arc::ptr_eq(&current, &entities))
        {
            return;
        }
        dest.queue_entity_chunk_changes([pos]);
        server.submit_portal_transfer(PortalTransfer {
            source,
            root,
            rotation,
            exit: self,
            arrival,
        });
    }
}

impl PortalTransfer {
    pub(crate) fn abandoned(&self) -> bool {
        let base = self.root.get_entity();
        base.is_removed()
            || !Arc::ptr_eq(&base.world.load(), &self.source)
            || !self.source.is_open()
            || !self.exit.new_world.is_open()
    }

    pub(crate) fn try_reserve_worlds(&self) -> Option<WorldTransferReservation> {
        let owner = WorldTransferReservation::for_worlds(&self.source, &self.exit.new_world)?;
        let server = self.source.server.upgrade()?;
        // Do not repeatedly spawn workers while a save or region is busy.
        // The worker rechecks the permits when it actually starts.
        let _ready = self.try_guards(&server)?;
        Some(owner)
    }

    // Iterative traversal keeps deep passenger chains off the call stack. Check
    // both directions of every link before changing either world's registry.
    fn travelers(&self) -> Option<Travelers> {
        let dest = &self.exit.new_world;
        if self.root.get_entity().has_vehicle() {
            return None;
        }
        let mut pending = vec![self.root.clone()];
        let mut seen = FxHashSet::default();
        let mut actors = Vec::new();
        let mut riders = Vec::new();
        while let Some(actor) = pending.pop() {
            let base = actor.get_entity();
            if !seen.insert(base.entity_id)
                || base.is_removed()
                || !Arc::ptr_eq(&base.world.load(), &self.source)
                || !Arc::ptr_eq(&self.source.get_entity_by_id(base.entity_id)?, &actor)
                || dest.get_entity_by_id(base.entity_id).is_some()
            {
                return None;
            }
            let passengers = base
                .passengers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if actor.get_player().is_some() {
                let player = self.source.get_player_by_id(base.entity_id)?;
                if !passengers.is_empty()
                    || !player.has_stable_world_membership()
                    || !player.ready_for_world_transfer()
                    || player.client.closed()
                {
                    return None;
                }
                riders.push((player, base.get_vehicle()?));
                continue;
            }
            if !dest.allows_entity(base.entity_type) {
                return None;
            }
            for rider in passengers.iter().rev() {
                if !Arc::ptr_eq(&rider.get_entity().get_vehicle()?, &actor) {
                    return None;
                }
                pending.push(rider.clone());
            }
            drop(passengers);
            actors.push(actor);
        }
        Some(Travelers { actors, riders })
    }

    /// False only when another owner, save or chunk activation needs to finish.
    pub(crate) fn try_apply(&self, server: &Server) -> bool {
        let source = &self.source;
        let dest = &self.exit.new_world;
        let worlds = server.worlds.load();
        if server.stop_token.is_cancelled()
            || self.abandoned()
            || !worlds.iter().any(|world| Arc::ptr_eq(world, source))
            || !worlds.iter().any(|world| Arc::ptr_eq(world, dest))
        {
            return true;
        }
        let Some(guards) = self.try_guards(server) else {
            return false;
        };
        // A watched chunk may still have its passengers only on disk. Let the
        // normal activation publish them before consulting the UUID registry.
        let Some(chunk) = dest.level.get_entity_chunk_sync(&self.arrival.pos) else {
            return true;
        };
        if !chunk.live.load(Relaxed) {
            dest.queue_entity_chunk_changes([self.arrival.pos]);
            return false;
        }
        let Some(travelers) = self.travelers() else {
            return true;
        };
        let Some(registrations) = travelers
            .actors
            .iter()
            .map(|a| dest.reserve_entity_registration(a.get_entity().entity_uuid))
            .collect::<Option<Vec<_>>>()
        else {
            return true;
        };
        // A rider uses the existing cancellable player transfer, so leave no
        // cross-world vehicle reference behind if their plugin vetoes the trip.
        for (player, vehicle) in &travelers.riders {
            vehicle
                .get_entity()
                .passengers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|r| !std::ptr::eq(r.get_entity(), player.get_entity()));
            *player
                .get_entity()
                .vehicle
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }

        let actors = travelers.actors;
        let departure = self.root.get_entity().chunk_pos.load();
        let mut removed = Vec::with_capacity(actors.len());
        let mut ids = FxHashSet::default();
        for actor in &actors {
            let id = actor.get_entity().entity_id;
            ids.insert(id);
            source
                .spawn_state
                .load()
                .remove_entity(source, actor.as_ref());
            if let Some(tracked) = source.entity_tracker.get_tracked_entity(id) {
                removed.push(tracked);
            }
            source
                .entity_tracker
                .remove_and_notify(actor.as_ref(), source, |_| {});
        }
        source.entities.rcu(|current| {
            current
                .iter()
                .filter(|a| !ids.contains(&a.get_entity().entity_id))
                .cloned()
                .collect::<Vec<_>>()
        });
        for actor in &actors {
            self.place(actor);
        }
        dest.append_live_entities(&actors);
        source.queue_entity_chunk_changes([departure]);
        drop(registrations);
        drop(guards);

        // Packet callbacks can request a save. Publish only after the entire
        // tree has a single owner, and send removals before new pairings.
        for tracked in removed {
            tracked.broadcast_removed(source);
        }
        let pos = self.arrival.pos;
        dest.publish_chunk_actors(actors.into_iter().map(|actor| (pos, actor)).collect());
        for (player, vehicle) in travelers.riders {
            self.follow(server, player, vehicle);
        }
        true
    }

    fn try_guards<'a>(&'a self, server: &'a Server) -> Option<impl Sized + 'a> {
        let dest = &self.exit.new_world;
        Some((
            server.try_entity_save_guard()?,
            self.source.region_activity.try_write().ok()?,
            dest.region_activity.try_write().ok()?,
            self.source.entity_chunk_changes.snapshot.try_write().ok()?,
            dest.entity_chunk_changes.snapshot.try_write().ok()?,
            self.source.level.try_entity_storage_access()?,
            dest.level.try_entity_storage_access()?,
        ))
    }

    fn place(&self, actor: &Actor) {
        let base = actor.get_entity();
        let _motion = base.hold_actor_motion();
        let yaw = if Arc::ptr_eq(actor, &self.root) {
            self.exit.yaw.unwrap_or_else(|| base.yaw.load())
        } else {
            base.yaw.load() + self.rotation
        };
        let pitch = self.exit.pitch.unwrap_or_else(|| base.pitch.load());
        base.set_world(self.exit.new_world.clone());
        base.set_pos(self.exit.position);
        base.set_rotation(yaw, pitch);
        base.last_pos.store(self.exit.position);
        base.last_sent_pos.store(self.exit.position);
        base.last_sent_yaw.store(pack_degrees(yaw), Relaxed);
        base.last_sent_head_yaw.store(pack_degrees(yaw), Relaxed);
        base.last_sent_pitch.store(pack_degrees(pitch), Relaxed);
        if self.rotation != 0.0 {
            let (sin, cos) = f64::from(self.rotation).to_radians().sin_cos();
            let mut velocity = base.velocity.load();
            let x = velocity.x;
            velocity.x = x.mul_add(cos, -velocity.z * sin);
            velocity.z = x.mul_add(sin, velocity.z * cos);
            base.store_velocity(velocity);
        }
        base.last_sent_velocity.store(base.velocity.load());
        base.portal_cooldown
            .store(base.default_portal_cooldown(), Relaxed);
        if let Some(mob) = actor.get_mob() {
            mob.get_mob_entity().set_target(None);
        }
    }

    fn follow(&self, server: &Server, player: Arc<Player>, vehicle: Actor) {
        let arrival = self.arrival.clone();
        let source = self.source.clone();
        let position = self.exit.position;
        let yaw = player.get_entity().yaw.load() + self.rotation;
        server.spawn_task(async move {
            if !Arc::ptr_eq(&player.world(), &source) || player.get_entity().has_vehicle() {
                return;
            }
            let Some(task) = player.start_world_teleport(
                arrival.world.clone(),
                position,
                Some(yaw),
                None,
                Some(&source),
            ) else {
                return;
            };
            if task.await.is_err() {
                return;
            }
            let Some(host) = arrival.world.server.upgrade() else {
                return;
            };
            // A plugin may cancel, redirect the player, or retire the vehicle.
            // Revalidate both registrations under the destination owner.
            host.submit_world_phase(arrival.world.clone(), move |server, world| {
                let _pin = arrival;
                let rider = player.get_entity();
                let base = vehicle.get_entity();
                if !server.stop_token.is_cancelled()
                    && world.is_open()
                    && player.has_stable_world_membership()
                    && player.can_simulate_in(world)
                    && world
                        .get_player_by_id(rider.entity_id)
                        .is_some_and(|current| Arc::ptr_eq(&current, &player))
                    && Arc::ptr_eq(&base.world.load(), world)
                    && !base.is_removed()
                    && world
                        .get_entity_by_id(base.entity_id)
                        .is_some_and(|current| Arc::ptr_eq(&current, &vehicle))
                    && !rider.has_vehicle()
                    && rider.pos.load().squared_distance_to_vec(&base.pos.load()) <= 4.0
                {
                    base.add_passenger(vehicle.clone(), player);
                }
            });
        });
    }
}

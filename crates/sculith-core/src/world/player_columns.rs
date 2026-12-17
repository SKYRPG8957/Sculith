//! Chunk centers are independent of the 3D collision grid. Sounds use the
//! center even for players straddling a boundary or at different heights.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_util::math::vector2::Vector2;

use super::{World, chunker::is_within_chebyshev_distance};
use crate::entity::{Entity, EntityBase, player::Player};
use crate::plugin::server::packet::PacketSentEvent;

const MIN_INDEXED_PLAYERS: usize = 32;

type Roster = Vec<Arc<Player>>;
type Column = Vector2<i32>;

#[derive(Default)]
pub struct PlayerColumns {
    columns: Mutex<Columns>,
    tracking_generation: AtomicU64,
}

#[derive(Default)]
struct Columns {
    roster: Weak<Roster>,
    player_trackers: Option<(u64, bool)>,
    slots: FxHashMap<Column, Vec<usize>>,
}

impl Columns {
    fn refresh(&mut self, world: &World, players: &Arc<Roster>) -> Option<()> {
        if self.roster.as_ptr() == Arc::as_ptr(players) {
            return Some(());
        }
        self.roster = Weak::new();
        self.player_trackers = None;
        self.slots.clear();
        let mut seen = FxHashSet::default();
        for (slot, player) in players.iter().enumerate() {
            let entity = player.get_entity();
            // A transfer can briefly leave a player on the old world's roster.
            if !std::ptr::eq(entity.world.load().as_ref(), world)
                || !seen.insert(Arc::as_ptr(player))
            {
                return None;
            }
            self.slots
                .entry(entity.chunk_pos.load())
                .or_default()
                .push(slot);
        }
        self.roster = Arc::downgrade(players);
        Some(())
    }

    fn relocate(&mut self, players: &Arc<Roster>, entity: &Entity, next: Column) {
        if self.roster.as_ptr() != Arc::as_ptr(players) {
            self.roster = Weak::new();
            return;
        }
        let old = entity.chunk_pos.load();
        if let std::collections::hash_map::Entry::Occupied(mut bucket) = self.slots.entry(old)
            && let Some(index) = bucket
                .get()
                .iter()
                .position(|&slot| std::ptr::eq(players[slot].get_entity(), entity))
        {
            let slot = bucket.get_mut().swap_remove(index);
            if bucket.get().is_empty() {
                bucket.remove();
            }
            self.slots.entry(next).or_default().push(slot);
        }
    }

    fn nearby(&self, center: Column, radius: i32, count: usize) -> Option<Vec<usize>> {
        let mut slots = Vec::new();
        for x in center.x.saturating_sub(radius)..=center.x.saturating_add(radius) {
            for z in center.y.saturating_sub(radius)..=center.y.saturating_add(radius) {
                if let Some(bucket) = self.slots.get(&Column::new(x, z)) {
                    // A dense audience is cheaper to visit in registry order.
                    if slots.len() + bucket.len() > count / 2 {
                        return None;
                    }
                    slots.extend_from_slice(bucket);
                }
            }
        }
        slots.sort_unstable();
        Some(slots)
    }
}

impl PlayerColumns {
    /// Regional movement already holds the collision index. This guard never
    /// acquires it, and no packet callback runs under the guard.
    pub(crate) fn move_player(entity: &Entity, next: Column) {
        loop {
            let world = entity.world.load();
            let index = &world.entity_index.player_columns;
            let mut columns = index.columns.lock().unwrap_or_else(PoisonError::into_inner);
            if Arc::ptr_eq(&world, &entity.world.load()) {
                columns.relocate(&world.players.load(), entity, next);
                entity.chunk_pos.store(next);
                return;
            }
        }
    }

    pub(crate) fn transfer(entity: &Entity, next: Arc<World>) {
        loop {
            let world = entity.world.load();
            let index = &world.entity_index.player_columns;
            let mut columns = index.columns.lock().unwrap_or_else(PoisonError::into_inner);
            if Arc::ptr_eq(&world, &entity.world.load()) {
                columns.roster = Weak::new();
                entity.world.store(next);
                return;
            }
        }
    }

    pub(super) fn tracking_changed(&self) {
        self.tracking_generation.fetch_add(1, Ordering::Release);
    }

    /// An empty column is conclusive only when every tracked actor belongs
    /// to this roster. Any other actor needs the ordinary live pairing pass.
    pub(super) fn known_empty(&self, world: &World, chunks: &[Column]) -> bool {
        let players = world.players.load();
        if players.len() < MIN_INDEXED_PLAYERS || !world.entities.load().is_empty() {
            return false;
        }
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let Some(_native) = server.plugin_manager.try_without_native_code() else {
            return false;
        };
        let Ok(mut columns) = self.columns.try_lock() else {
            return false;
        };
        if columns.refresh(world, &players).is_none()
            || chunks.iter().any(|pos| columns.slots.contains_key(pos))
        {
            return false;
        }
        let generation = self.tracking_generation.load(Ordering::Acquire);
        if let Some((checked, players_only)) = columns.player_trackers
            && checked == generation
        {
            return players_only;
        }
        // Never read tracker shards while holding a position guard. Validate
        // the actual objects, since an id can be reused on respawn.
        drop(columns);
        let roster: FxHashSet<_> = players.iter().map(Arc::as_ptr).collect();
        let players_only = world.entity_tracker.entity_map.iter().all(|entry| {
            (entry.entity.as_ref() as &dyn std::any::Any)
                .downcast_ref::<Player>()
                .is_some_and(|player| roster.contains(&std::ptr::from_ref(player)))
        });
        if let Ok(mut columns) = self.columns.try_lock()
            && columns.roster.as_ptr() == Arc::as_ptr(&players)
        {
            columns.player_trackers = Some((generation, players_only));
        }
        // Use a live pass while the roster and tracker are being reconciled.
        false
    }

    fn sound_slots(
        world: &World,
        players: &Arc<Roster>,
        center: Column,
        radius: i32,
    ) -> Option<Vec<usize>> {
        if players.len() < MIN_INDEXED_PLAYERS || !(0..=4).contains(&radius) {
            return None;
        }
        // Packet callbacks can move a later recipient during the broadcast.
        let server = world.server.upgrade()?;
        let _native = server.plugin_manager.try_without_native_code()?;
        if server.plugin_manager.has_handlers::<PacketSentEvent>() {
            return None;
        }
        let mut columns = world.entity_index.player_columns.columns.try_lock().ok()?;
        columns.refresh(world, players)?;
        columns.nearby(center, radius, players.len())
    }
}

impl World {
    pub(super) fn sound_audience<'p>(
        &self,
        players: &'p Arc<Roster>,
        center: Column,
        radius: i32,
    ) -> impl Iterator<Item = &'p Arc<Player>> + use<'p> {
        let slots = PlayerColumns::sound_slots(self, players, center, radius);
        let linear = if slots.is_some() {
            &[][..]
        } else {
            players.as_slice()
        };
        slots
            .into_iter()
            .flatten()
            .map(|slot| &players[slot])
            .chain(linear)
            .filter(move |player| {
                is_within_chebyshev_distance(center, player.get_entity().chunk_pos.load(), radius)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::{GameMode, math::vector3::Vector3};
    use uuid::Uuid;

    fn roster(world: &Arc<World>, bedrock: &Arc<Player>, java: &Arc<Player>) -> Arc<Roster> {
        let mut players = vec![bedrock.clone(), java.clone()];
        for slot in players.len()..MIN_INDEXED_PLAYERS {
            let mut profile = java.gameprofile.clone();
            profile.id = Uuid::new_v4();
            profile.name = format!("Listener{slot}");
            let player = Arc::new(Player::new(
                java.client.clone(),
                profile,
                crate::net::PlayerConfig::default(),
                world,
                GameMode::Survival,
            ));
            player
                .get_entity()
                .set_pos(Vector3::new(slot as f64 * 16.0, 100.0, -64.25));
            players.push(player);
        }
        let players = Arc::new(players);
        world.players.store(players.clone());
        players
    }

    #[tokio::test]
    async fn sound_slots_follow_crossings_and_roster_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], _) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let players = roster(&world, &bedrock, &java);
        let origin = Column::new(0, 0);
        let check = |players: &Arc<Roster>, center, radius| {
            let linear = players.iter().filter(|p| {
                is_within_chebyshev_distance(center, p.get_entity().chunk_pos.load(), radius)
            });
            assert!(
                world
                    .sound_audience(players, center, radius)
                    .map(Arc::as_ptr)
                    .eq(linear.map(Arc::as_ptr))
            );
        };
        assert_eq!(
            PlayerColumns::sound_slots(&world, &players, origin, 1),
            Some(vec![0, 1])
        );
        for x in [-16.01, -16.0, -0.01, 0.0, 15.99, 16.0, 32.0, -96.5] {
            bedrock.get_entity().set_pos(Vector3::new(x, -45.0, -0.25));
            java.get_entity().set_pos(Vector3::new(-x, 240.0, 15.0));
            for center in [origin, Column::new(-2, -1), Column::new(1, -5)] {
                for radius in [0, 1, 2, 4, 5, i32::MAX] {
                    check(&players, center, radius);
                }
            }
        }
        java.get_entity().set_pos(Vector3::new(1.0, 45.0, 1.0));
        let revised = Arc::new(players.iter().rev().cloned().collect::<Vec<_>>());
        world.players.store(revised.clone());
        assert_eq!(
            PlayerColumns::sound_slots(&world, &revised, origin, 1),
            Some(vec![players.len() - 2])
        );
        check(&revised, origin, 1);
        for player in revised.iter() {
            player.get_entity().set_pos(Vector3::new(1.0, 64.0, -1.0));
        }
        assert!(PlayerColumns::sound_slots(&world, &revised, origin, 1).is_none());
        check(&revised, origin, 1);
        world.players.store(Arc::default());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn empty_columns_stop_skipping_when_players_or_other_trackers_arrive()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let (_server, world, [bedrock, java], _) =
            crate::net::bedrock::mixed_block_session(&folder).await;
        let _players = roster(&world, &bedrock, &java);
        let indexes = &world.entity_index.player_columns;
        let next = [Column::new(-1, 0)];
        let empty = || indexes.known_empty(&world, &next);
        let tracker = &world.entity_tracker;
        let actor = java.clone() as Arc<dyn EntityBase>;
        tracker.add_entity(&actor, &world);
        assert!(!empty());
        assert!(empty());
        let home = java.get_entity().pos.load();
        let far = Vector3::new(-0.5, 100.0, 10.5);
        java.get_entity().set_pos(far);
        assert!(!empty());
        java.get_entity().set_pos(home);
        assert!(empty());
        let pig = crate::entity::r#type::from_type(
            &sculith_data::entity::EntityType::PIG,
            far,
            &world,
            Uuid::new_v4(),
        );
        tracker.add_entity(&pig, &world);
        assert!(!empty());
        assert!(!empty());
        tracker.remove_entity(pig.as_ref(), &world);
        assert!(!empty());
        assert!(empty());
        tracker.remove_entity(actor.as_ref(), &world);
        world.players.store(Arc::default());
        world.level.shutdown().await;
        Ok(())
    }
}

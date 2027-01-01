use std::cell::{Cell as LocalCell, RefCell};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use rustc_hash::{FxHashMap, FxHashSet};
use sculith_data::entity::EntityType;
use sculith_util::arc_cell::ArcCell;
use sculith_util::math::boundingbox::BoundingBox;
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::boss::ender_dragon::EnderDragonEntity;
use crate::entity::mob::has_game_event_listener;
use crate::entity::player::Player;
use crate::entity::projectile::{arrow::ArrowEntity, trident::TridentEntity};
use sculith_util::atomic_cell::AtomicCell;

use super::World;

type Registry = Vec<Arc<dyn EntityBase>>;
type PlayerRegistry = Vec<Arc<Player>>;
type Cell = [i32; 3];

const CELL_SIZE: f64 = 4.0;
// This limits index allocation, not entity size or query coverage.
const MAX_ENTITY_CELLS: u64 = 64;
const MAX_SPARE_REGISTRY_CAPACITY: usize = 4096;

pub struct IsolatedMovement {
    pub swept: BoundingBox,
    pub player_clearance: BoundingBox,
    pub bounds: BoundingBox,
    pub listener_clearance: Option<BoundingBox>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellRange {
    min: Cell,
    max: Cell,
}

impl CellRange {
    fn of(area: &BoundingBox) -> Option<Self> {
        let min = [area.min.x, area.min.y, area.min.z];
        let max = [area.max.x, area.max.y, area.max.z];
        if min
            .iter()
            .zip(max)
            .any(|(min, max)| !min.is_finite() || !max.is_finite() || *min > max)
        {
            return None;
        }
        Some(Self {
            min: min.map(|n| (n / CELL_SIZE).floor() as i32),
            max: max.map(|n| (n / CELL_SIZE).floor() as i32),
        })
    }

    fn count(self) -> u64 {
        self.min
            .into_iter()
            .zip(self.max)
            .fold(1u64, |count, (min, max)| {
                count.saturating_mul((i64::from(max) - i64::from(min) + 1) as u64)
            })
    }

    fn cells(self) -> impl Iterator<Item = Cell> {
        (self.min[0]..=self.max[0]).flat_map(move |x| {
            (self.min[1]..=self.max[1])
                .flat_map(move |y| (self.min[2]..=self.max[2]).map(move |z| [x, y, z]))
        })
    }

    fn contains(self, cell: Cell) -> bool {
        (0..3).all(|axis| self.min[axis] <= cell[axis] && cell[axis] <= self.max[axis])
    }

    fn indexed_members(
        self,
        cells: &FxHashMap<Cell, Vec<usize>>,
    ) -> impl Iterator<Item = usize> + '_ {
        self.cells()
            .filter_map(|cell| cells.get(&cell))
            .flatten()
            .copied()
    }

    fn any_bucket<T>(
        self,
        cells: &FxHashMap<Cell, T>,
        mut matches: impl FnMut(&T) -> bool,
    ) -> bool {
        if self.count() <= cells.len() as u64 {
            self.cells()
                .filter_map(|cell| cells.get(&cell))
                .any(matches)
        } else {
            cells
                .iter()
                .any(|(&cell, members)| self.contains(cell) && matches(members))
        }
    }
}

#[derive(Default)]
struct CellMembers {
    possible_targets: Vec<usize>,
    excluded_projectiles: FxHashSet<usize>,
}

impl CellMembers {
    fn slots(&self, projectile_targets_only: bool) -> impl Iterator<Item = usize> + '_ {
        let excluded = (!projectile_targets_only)
            .then_some(&self.excluded_projectiles)
            .into_iter()
            .flatten();
        self.possible_targets.iter().chain(excluded).copied()
    }

    fn insert(&mut self, slot: usize, excluded: bool) {
        if excluded {
            self.excluded_projectiles.insert(slot);
        } else {
            self.possible_targets.push(slot);
        }
    }

    fn remove(&mut self, slot: usize, excluded: bool) {
        if excluded {
            self.excluded_projectiles.remove(&slot);
        } else {
            self.possible_targets.retain(|&member| member != slot);
        }
    }

    fn is_empty(&self) -> bool {
        self.possible_targets.is_empty() && self.excluded_projectiles.is_empty()
    }
}

#[derive(Default)]
struct Index {
    registry: Weak<Registry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    /// Copy of each entity's bounds, so exact tests skip the entity itself.
    bounds: Vec<AtomicCell<BoundingBox>>,
    types: Vec<&'static EntityType>,
    /// Slots of each type in registry order. Types that left the world stay without slots.
    by_type: FxHashMap<&'static EntityType, Vec<usize>>,
    excluded_projectiles: Vec<bool>,
    // Parts move independently of the parent's spatial cells. They have no
    // registry slots of their own and must not affect push or block queries.
    dragons: Vec<usize>,
    /// Mobs in registry order. A block update can use this after releasing the index lock.
    mobs: Arc<[usize]>,
    /// Mobs with game event listeners, in list order.
    listeners: Vec<usize>,
    cells: FxHashMap<Cell, CellMembers>,
    oversized: CellMembers,
}

impl Index {
    fn matches(&self, registry: &Arc<Registry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<Registry>) {
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized = CellMembers::default();
        self.types.clear();
        self.by_type.values_mut().for_each(Vec::clear);
        self.excluded_projectiles.clear();
        self.dragons.clear();
        self.bounds.clear();
        self.listeners.clear();
        let mut mobs = Vec::new();
        for (slot, registered) in registry.iter().enumerate() {
            let entity = registered.get_entity();
            self.slots.insert(entity.entity_id, slot);
            // The first in list order wins, like a linear search.
            self.uuids.entry(entity.entity_uuid).or_insert(slot);
            self.types.push(entity.entity_type);
            self.by_type
                .entry(entity.entity_type)
                .or_default()
                .push(slot);
            if entity.entity_type.id == EntityType::ENDER_DRAGON.id {
                self.dragons.push(slot);
            }
            // These concrete projectiles inherit can_hit and is_pushable = false.
            // An entity with the same type ID can still be hit or pushed.
            let concrete = registered.as_ref() as &dyn std::any::Any;
            self.excluded_projectiles
                .push(concrete.is::<ArrowEntity>() || concrete.is::<TridentEntity>());
            if let Some(mob) = registered.get_mob() {
                mobs.push(slot);
                if has_game_event_listener(mob) {
                    self.listeners.push(slot);
                }
            }
            let bounds = entity.bounding_box.load();
            self.bounds.push(AtomicCell::new(bounds));
            let range = Self::entity_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.mobs = mobs.into();
        self.registry = Arc::downgrade(registry);
    }

    fn entity_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        let excluded = self.excluded_projectiles[slot];
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().insert(slot, excluded);
            }
        } else {
            self.oversized.insert(slot, excluded);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Self::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        let excluded = self.excluded_projectiles[slot];
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    entry.get_mut().remove(slot, excluded);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            self.oversized.remove(slot, excluded);
        }
        self.ranges[slot] = next;
        self.insert(slot, next);
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn indexed_members(&self, range: CellRange) -> impl Iterator<Item = usize> + '_ {
        range
            .cells()
            .filter_map(|cell| self.cells.get(&cell))
            .flat_map(|members| members.slots(false))
    }

    fn any_intersects(&self, area: &BoundingBox, ignored: Option<usize>) -> bool {
        let overlaps = |slot| Some(slot) != ignored && self.intersects(slot, area);
        let Some(range) = CellRange::of(area) else {
            return (0..self.bounds.len()).any(overlaps);
        };
        self.oversized.slots(false).any(overlaps)
            || range.any_bucket(&self.cells, |members| members.slots(false).any(overlaps))
    }

    fn dragon_parts_at<'a>(
        &'a self,
        registry: &'a Registry,
        area: &'a BoundingBox,
    ) -> impl Iterator<Item = usize> + 'a {
        self.dragons.iter().copied().filter(move |&slot| {
            let actor = registry[slot].as_ref() as &dyn std::any::Any;
            let Some(dragon) = actor.downcast_ref::<EnderDragonEntity>() else {
                return false;
            };
            dragon.parts.iter().any(|part| {
                !part.entity.is_removed() && area.intersects(&part.entity.bounding_box.load())
            })
        })
    }

    /// Slots in registry order whose type passes `matches` and whose bounds intersect `area`.
    fn candidates(
        &self,
        area: &BoundingBox,
        projectile_targets_only: bool,
        matches: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<usize> {
        let matches = |slot: &usize| matches(self.types[*slot]) && self.intersects(*slot, area);
        let Some(range) = CellRange::of(area) else {
            return (0..self.types.len())
                .filter(|&slot| !projectile_targets_only || !self.excluded_projectiles[slot])
                .filter(matches)
                .collect();
        };
        let mut slots: Vec<usize> = self
            .oversized
            .slots(projectile_targets_only)
            .filter(matches)
            .collect();
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    slots.extend(members.slots(projectile_targets_only).filter(matches));
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    slots.extend(members.slots(projectile_targets_only).filter(matches));
                }
            }
        }
        // Keep the registry order, including entities spanning several cells.
        if slots.len() > 1 {
            slots.sort_unstable();
            slots.dedup();
        }
        slots
    }

    /// The same slots as [`Self::candidates`] finds. A target search often covers thousands of
    /// cells for a type with few or no members, so those are read without visiting the cells.
    fn candidates_of_types(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<usize> {
        let mut matching = self.by_type.iter().filter_map(|(kind, slots)| {
            (!slots.is_empty() && matches(kind)).then_some((kind.id, slots.as_slice()))
        });
        let Some(first) = matching.next() else {
            return Vec::new();
        };
        // Most goals look for a single type. Keep its already sorted slots without
        // allocating another list of groups or testing the goal for every cell hit.
        let rest: Vec<_> = matching.collect();
        let groups = || std::iter::once(&first).chain(&rest);
        let members: usize = groups().map(|(_, slots)| slots.len()).sum();
        let cells = CellRange::of(area)
            .map_or(u64::MAX, |range| range.count().min(self.cells.len() as u64));
        if members as u64 * 2 > cells {
            if members == self.types.len() {
                return self.candidates(area, false, |_| true);
            }
            if rest.is_empty() {
                return self.candidates(area, false, |kind| kind.id == first.0);
            }
            let ids: FxHashSet<_> = groups().map(|&(id, _)| id).collect();
            return self.candidates(area, false, |kind| ids.contains(&kind.id));
        }
        let mut slots: Vec<usize> = groups()
            .flat_map(|(_, slots)| slots.iter().copied())
            .filter(|&slot| self.intersects(slot, area))
            .collect();
        if !rest.is_empty() {
            slots.sort_unstable();
        }
        slots
    }
}

#[derive(Default)]
struct PlayerIndex {
    registry: Weak<PlayerRegistry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    bounds: Vec<AtomicCell<BoundingBox>>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl PlayerIndex {
    fn matches(&self, registry: &Arc<PlayerRegistry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<PlayerRegistry>) {
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.bounds.clear();
        for (slot, player) in registry.iter().enumerate() {
            let entity = player.get_entity();
            self.slots.insert(entity.entity_id, slot);
            self.uuids.entry(player.gameprofile.id).or_insert(slot);
            let bounds = entity.bounding_box.load();
            self.bounds.push(AtomicCell::new(bounds));
            let range = Index::entity_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.registry = Arc::downgrade(registry);
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Index::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    entry.get_mut().retain(|member| *member != slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            self.oversized.retain(|member| *member != slot);
        }
        self.ranges[slot] = next;
        self.insert(slot, next);
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn any_intersects(&self, area: &BoundingBox, ignored: Option<usize>) -> bool {
        let overlaps = |slot| Some(slot) != ignored && self.intersects(slot, area);
        let Some(range) = CellRange::of(area) else {
            return (0..self.bounds.len()).any(overlaps);
        };
        self.oversized.iter().copied().any(overlaps)
            || range.any_bucket(&self.cells, |members| members.iter().copied().any(overlaps))
    }

    fn candidates(&self, area: &BoundingBox) -> Vec<usize> {
        let overlaps = |slot: &usize| self.intersects(*slot, area);
        let Some(range) = CellRange::of(area) else {
            return (0..self.bounds.len()).filter(overlaps).collect();
        };
        // Players often span several grid cells. In small registries a bit
        // per slot lets us read each bounding box once, in registry order.
        let compact = self.bounds.len() <= u128::BITS as usize;
        let mut mask = 0u128;
        let mut slots = Vec::new();
        let mut gather = |members: &[usize]| {
            if compact {
                for &slot in members {
                    mask |= 1u128 << slot;
                }
            } else {
                slots.extend(members.iter().copied().filter(overlaps));
            }
        };
        gather(&self.oversized);
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    gather(members);
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    gather(members);
                }
            }
        }
        if compact {
            while mask != 0 {
                let slot = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if self.intersects(slot, area) {
                    slots.push(slot);
                }
            }
        } else if slots.len() > 1 {
            slots.sort_unstable();
            slots.dedup();
        }
        slots
    }
}

#[derive(Default)]
struct LiveEntityUuids {
    registry: Weak<Registry>,
    ids: FxHashSet<Uuid>,
}

impl LiveEntityUuids {
    fn matches(&self, registry: &Arc<Registry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn refresh(&mut self, registry: &Arc<Registry>) {
        // Removals, reordering and direct plugin writes can publish a new snapshot.
        if !self.matches(registry) {
            self.registry = Weak::new();
            // Keep a similarly sized table across world changes, not the capacity
            // from an old crowded world after moving to a small one.
            if self.ids.capacity() > registry.len().saturating_mul(2) {
                self.ids = FxHashSet::default();
            } else {
                self.ids.clear();
            }
            self.ids.reserve(registry.len());
            self.ids
                .extend(registry.iter().map(|actor| actor.get_entity().entity_uuid));
            self.registry = Arc::downgrade(registry);
        }
    }

    fn contains(&mut self, registry: &Arc<Registry>, uuid: Uuid) -> bool {
        self.refresh(registry);
        self.ids.contains(&uuid)
    }

    fn extend(
        &mut self,
        current: &Arc<Registry>,
        add: impl FnOnce(&mut FxHashSet<Uuid>) -> Arc<Registry>,
    ) -> Arc<Registry> {
        self.refresh(current);
        // An interrupted append must not leave the predecessor marked as current.
        self.registry = Weak::new();
        let next = add(&mut self.ids);
        // On an RCU retry a losing proposal cannot match the winner's allocation.
        self.registry = Arc::downgrade(&next);
        next
    }
}

#[derive(Default)]
struct SpareRegistry {
    entries: Registry,
    successor: Option<Weak<Registry>>,
    // Set only for a snapshot with distinct IDs and UUIDs. The next target
    // often shifted into this slot, or the preceding one in reverse order.
    next_removal_slot: Option<usize>,
}

impl SpareRegistry {
    fn slot_for(&self, registry: &Arc<Registry>) -> Option<usize> {
        self.next_removal_slot.filter(|_| {
            self.successor
                .as_ref()
                .is_some_and(|snapshot| snapshot.as_ptr() == Arc::as_ptr(registry))
        })
    }
}

thread_local! {
    // A sequence of spawns can reuse the set without changing the world index layout.
    static LIVE_ENTITY_UUIDS: RefCell<LiveEntityUuids> = RefCell::default();
    static SPARE_REGISTRY: LocalCell<SpareRegistry> = const { LocalCell::new(SpareRegistry {
        entries: Vec::new(),
        successor: None,
        next_removal_slot: None,
    }) };
    static RETAIN_REGISTRY_ENTRIES: LocalCell<bool> = const { LocalCell::new(false) };
}

struct RegistryReuseScope;

impl Drop for RegistryReuseScope {
    fn drop(&mut self) {
        let _ = RETAIN_REGISTRY_ENTRIES.try_with(|retain| retain.set(false));
        if let Ok(SpareRegistry { entries, .. }) = SPARE_REGISTRY.try_with(LocalCell::take) {
            recycle_registry_buffer(entries, None, None);
        }
    }
}

/// Reuses an owned predecessor during synchronous registry updates inside a command dispatch.
pub fn with_registry_reuse_scope<T>(run: impl FnOnce() -> T) -> T {
    if !matches!(
        RETAIN_REGISTRY_ENTRIES.try_with(|retain| retain.replace(true)),
        Ok(false)
    ) {
        // A nested command starts its own selection, e.g. a command block
        // invoking kill. It can establish a fresh slot from the current index.
        let _ = SPARE_REGISTRY.try_with(|spare| {
            let mut saved = spare.take();
            saved.next_removal_slot = None;
            spare.set(saved);
        });
        return run();
    }
    let _scope = RegistryReuseScope;
    run()
}

pub(super) fn contains_live_uuid(registry: &Arc<Registry>, uuid: Uuid) -> bool {
    LIVE_ENTITY_UUIDS.with(|state| {
        if let Ok(mut state) = state.try_borrow_mut() {
            return state.contains(registry, uuid);
        }
        registry
            .iter()
            .any(|actor| actor.get_entity().entity_uuid == uuid)
    })
}

/// Append only actors whose UUID was inserted into the set by this operation.
pub(super) fn extend_registry(
    current: &Arc<Registry>,
    add: impl FnOnce(&mut FxHashSet<Uuid>) -> Arc<Registry>,
) -> Arc<Registry> {
    LIVE_ENTITY_UUIDS.with(|state| {
        if let Ok(mut state) = state.try_borrow_mut() {
            state.extend(current, add)
        } else {
            LiveEntityUuids::default().extend(current, add)
        }
    })
}

fn take_spare_registry(current: &Arc<Registry>, len: usize) -> Registry {
    let SpareRegistry {
        entries: mut buffer,
        successor,
        ..
    } = if len <= MAX_SPARE_REGISTRY_CAPACITY {
        SPARE_REGISTRY.try_with(LocalCell::take).unwrap_or_default()
    } else {
        SpareRegistry::default()
    };
    // Only the exact successor contains the retired entries as its prefix.
    if successor.is_none_or(|successor| successor.as_ptr() != Arc::as_ptr(current)) {
        buffer.clear();
    }
    buffer
}

pub(super) fn append_registry_buffer(current: &Arc<Registry>, additional: usize) -> Registry {
    let len = current.len() + additional;
    let mut buffer = take_spare_registry(current, len);
    if buffer.capacity() < len {
        let capacity = if buffer.capacity() == 0 {
            len
        } else {
            len.next_power_of_two()
        };
        buffer.reserve_exact(capacity - buffer.len());
    }
    buffer.extend_from_slice(&current[buffer.len()..]);
    buffer
}

fn can_retain_registry_entries(world: &World) -> bool {
    RETAIN_REGISTRY_ENTRIES
        .try_with(LocalCell::get)
        .unwrap_or_default()
        && world
            .server
            .upgrade()
            .is_none_or(|server| server.plugin_manager.try_without_native_code().is_some())
}

pub(super) fn finish_registry_append(
    world: &World,
    previous: Arc<Registry>,
    published: Weak<Registry>,
    entities: &[Arc<dyn EntityBase>],
) {
    // Native actors can release plugin resources in Drop. Check again before
    // keeping references because a plugin can load during command dispatch.
    let successor = can_retain_registry_entries(world).then(|| published.clone());
    LIVE_ENTITY_UUIDS.with(|state| {
        if let Ok(mut state) = state.try_borrow_mut()
            && state.matches(&previous)
        {
            state
                .ids
                .extend(entities.iter().map(|actor| actor.get_entity().entity_uuid));
            state.registry = published;
        }
    });

    if (1..=MAX_SPARE_REGISTRY_CAPACITY).contains(&previous.capacity())
        && let Some(buffer) = Arc::into_inner(previous)
    {
        recycle_registry_buffer(buffer, successor, None);
    }
}

fn next_removal_slot(current: &Arc<Registry>) -> Option<usize> {
    SPARE_REGISTRY
        .try_with(|spare| {
            let saved = spare.take();
            let slot = saved.slot_for(current);
            spare.set(saved);
            slot
        })
        .unwrap_or_default()
}

/// A selector need not build the spatial index. Before a batch of arrows,
/// check uniqueness once to avoid filtering the registry at each removal.
pub(super) fn prepare_group_removals(world: &World, count: usize) {
    // Do not allocate two sets for a short selection.
    const MIN_GROUP: usize = 16;
    if count < MIN_GROUP || !can_retain_registry_entries(world) {
        return;
    }
    let current = world.entities.load_full();
    if !(count..=MAX_SPARE_REGISTRY_CAPACITY).contains(&current.len())
        || next_removal_slot(&current).is_some()
        || world
            .entity_index
            .inner
            .try_read()
            .is_ok_and(|index| index.matches(&current))
    {
        return;
    }
    let mut ids = FxHashSet::default();
    let mut uuids = FxHashSet::default();
    ids.reserve(current.len());
    uuids.reserve(current.len());
    if current.iter().all(|actor| {
        let base = actor.get_entity();
        ids.insert(base.entity_id) && uuids.insert(base.entity_uuid)
    }) {
        recycle_registry_buffer(Vec::new(), Some(Arc::downgrade(&current)), Some(0));
    }
}

/// A selector may skip survivors or walk backwards. Remember the actual slot
/// for the matching UUID lookup, provided no callback has changed the snapshot.
fn seek_removal_slot(registry: &Arc<Registry>, start: usize, id: i32) -> Option<usize> {
    let (before, after) = registry.split_at_checked(start)?;
    let matches = |a: &Arc<dyn EntityBase>| a.get_entity().entity_id == id;
    if after.first().is_some_and(matches) {
        return Some(start);
    }
    // A descending selection can skip a few survivors. Bound the
    // look-back before walking the suffix for a forward selection.
    let near = start.saturating_sub(8);
    let slot = if let Some(offset) = before[near..].iter().rposition(matches) {
        near + offset
    } else if let Some(offset) = after.iter().skip(1).position(matches) {
        start + 1 + offset
    } else {
        before[..near].iter().rposition(matches)?
    };
    let _ = SPARE_REGISTRY.try_with(|spare| {
        let mut state = spare.take();
        if state.slot_for(registry) == Some(start) {
            state.next_removal_slot = Some(slot);
        }
        spare.set(state);
    });
    Some(slot)
}

fn unique_removal_slot(index: &EntityIndex, current: &Arc<Registry>, uuid: Uuid) -> Option<usize> {
    if let Some(slot) = next_removal_slot(current) {
        return (current.get(slot)?.get_entity().entity_uuid == uuid).then_some(slot);
    }
    // Without a hint, consult only a matching index. Duplicate IDs require
    // last-match lookup, and duplicate UUIDs must all be removed.
    let index = index.inner.try_read().ok()?;
    if !index.matches(current)
        || index.slots.len() != current.len()
        || index.uuids.len() != current.len()
    {
        return None;
    }
    index.uuids.get(&uuid).copied()
}

pub(super) fn remove_from_registry(world: &World, uuid: Uuid) {
    let keeps = |entity: &Arc<dyn EntityBase>| entity.get_entity().entity_uuid != uuid;
    if !can_retain_registry_entries(world) {
        world.entities.rcu(|current| {
            let mut remaining = Vec::with_capacity(current.len());
            remaining.extend(current.iter().filter(|entity| keeps(entity)).cloned());
            remaining
        });
        return;
    }

    let mut published = Weak::new();
    let mut first_attempt = true;
    let mut removed_slot = None;
    let previous = world.entities.rcu(|current| {
        removed_slot = if std::mem::take(&mut first_attempt) {
            unique_removal_slot(&world.entity_index, current, uuid)
        } else {
            None
        };
        let mut remaining = take_spare_registry(current, current.len());
        if remaining.len() == current.len() {
            if let Some(slot) = removed_slot {
                remaining.remove(slot);
            } else {
                remaining.retain(keeps);
            }
        } else {
            // An append can leave a prefix of this snapshot in the spare buffer.
            remaining.clear();
            remaining.reserve_exact(current.len());
            if let Some(slot) = removed_slot {
                remaining.extend_from_slice(&current[..slot]);
                remaining.extend_from_slice(&current[slot + 1..]);
            } else {
                remaining.extend(current.iter().filter(|entity| keeps(entity)).cloned());
            }
        }
        let remaining = Arc::new(remaining);
        published = Arc::downgrade(&remaining);
        remaining
    });

    if previous.capacity() > MAX_SPARE_REGISTRY_CAPACITY || !can_retain_registry_entries(world) {
        return;
    }
    let Some(successor) = published.upgrade() else {
        return;
    };
    if previous.len() != successor.len() + 1 {
        return;
    }
    // The old tail may have been removed. Starting at len() lets a reverse
    // selection resume at the preceding entry, including across a reader pin.
    let next = removed_slot.filter(|_| !successor.is_empty());
    if let Some(mut buffer) = Arc::into_inner(previous) {
        // Filtering preserves order: a single deletion is at the first changed
        // pointer or the old tail.
        let slot = removed_slot.unwrap_or_else(|| {
            buffer
                .iter()
                .zip(successor.iter())
                .position(|(a, b)| !Arc::ptr_eq(a, b))
                .unwrap_or(successor.len())
        });
        buffer.remove(slot);
        recycle_registry_buffer(buffer, Some(published), next);
    } else if next.is_some() {
        // A reader still owns the predecessor. Keep only the weak hint.
        recycle_registry_buffer(Vec::new(), Some(published), next);
    }
}

fn recycle_registry_buffer(
    mut entries: Registry,
    successor: Option<Weak<Registry>>,
    next_removal_slot: Option<usize>,
) {
    // Entity destructors can reenter registration, including during scope teardown.
    if successor.is_none() {
        entries.clear();
    }
    let _ = SPARE_REGISTRY.try_with(|spare| {
        spare.replace(SpareRegistry {
            entries,
            successor,
            next_removal_slot,
        })
    });
}

/// Live broad phase for the world's non-player entity queries.
#[derive(Default)]
pub struct EntityIndex {
    inner: RwLock<Index>,
    players: RwLock<PlayerIndex>,
    pub(super) player_columns: super::PlayerColumns,
    pub(super) registering: Mutex<FxHashSet<Uuid>>,
}

impl EntityIndex {
    /// Regions can publish registry changes while the world is busy. Use the current
    /// generation even when a world query has not refreshed this index yet.
    fn try_read_current<'index, T, R>(
        lock: &'index RwLock<T>,
        source: &ArcCell<R>,
        matches: impl Fn(&T, &Arc<R>) -> bool,
        rebuild: impl FnOnce(&mut T, &Arc<R>),
    ) -> Option<(Arc<R>, RwLockReadGuard<'index, T>)> {
        let index = lock.try_read().ok()?;
        let registry = source.load_full();
        if matches(&index, &registry) {
            return Some((registry, index));
        }
        drop(index);
        let mut index = lock.try_write().ok()?;
        let registry = source.load_full();
        if !matches(&index, &registry) {
            rebuild(&mut index, &registry);
        }
        Some((registry, RwLockWriteGuard::downgrade(index)))
    }

    fn with_index<T>(&self, registry: &Arc<Registry>, query: impl FnOnce(&Index) -> T) -> T {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    fn with_players<T>(
        &self,
        registry: &Arc<PlayerRegistry>,
        query: impl FnOnce(&PlayerIndex) -> T,
    ) -> T {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    /// Find the slots in the cells touched by an inclusive position query.
    /// A box intersection would lose zero-width entities and exact radius hits.
    /// Fall back to the registry for broad, dense or out-of-date queries.
    fn position_slots(&self, registry: &Arc<Registry>, area: &BoundingBox) -> Option<Vec<usize>> {
        let range = CellRange::of(area)?;
        let budget = registry.len() / 2;
        if range.count() >= budget as u64 {
            return None;
        }
        let index = self.inner.try_read().ok()?;
        if !index.matches(registry) {
            return None;
        }
        let mut slots = Vec::new();
        for slot in index
            .indexed_members(range)
            .chain(index.oversized.slots(false))
        {
            if slots.len() == budget {
                return None;
            }
            slots.push(slot);
        }
        drop(index);
        slots.sort_unstable();
        slots.dedup();
        Some(slots)
    }

    pub(super) fn within_radius<'a>(
        &self,
        registry: &'a Arc<Registry>,
        pos: sculith_util::math::vector3::Vector3<f64>,
        radius: f64,
    ) -> impl Iterator<Item = (&'a Arc<dyn EntityBase>, f64)> + use<'a> {
        let size = radius.abs();
        let area = BoundingBox::new(pos, pos).expand(size, size, size);
        let candidates = self.position_slots(registry, &area);
        let full = if candidates.is_none() {
            0..registry.len()
        } else {
            0..0
        };
        let limit = radius * radius;
        full.chain(candidates.into_iter().flatten())
            .filter_map(move |slot| {
                let entity = &registry[slot];
                let distance = entity.get_entity().pos.load().squared_distance_to_vec(&pos);
                (distance <= limit).then(|| {
                    super::entity_islands::check_reached(entity.get_entity());
                    (entity, distance)
                })
            })
    }

    pub fn query(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let slots = self.with_index(&registry, |index| index.candidates(&area, false, |_| true));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    /// Like [`Self::query`], limited to entity types that pass `matches`.
    pub fn query_types<F: Fn(&'static EntityType) -> bool>(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
        matches: F,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<F> {
        let slots = self.with_index(&registry, |index| index.candidates_of_types(&area, matches));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub(super) fn query_projectile_targets(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let slots = self.with_index(&registry, |index| index.candidates(&area, true, |_| true));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub(super) fn query_flight_targets(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
        skip_arrows: bool,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let slots = self.with_index(&registry, |index| {
            let mut slots = index.candidates(&area, skip_arrows, |_| true);
            for slot in index.dragon_parts_at(&registry, &area) {
                if let Err(at) = slots.binary_search(&slot) {
                    slots.insert(at, slot);
                }
            }
            slots
        });
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub fn query_players(
        &self,
        registry: Arc<PlayerRegistry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<Player>> + use<> {
        let slots = self.with_players(&registry, |index| index.candidates(&area));
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    /// A block update can still use the live registry when the index is busy or outdated.
    pub(super) fn cached_mob_slots(&self, registry: &Arc<Registry>) -> Option<Arc<[usize]>> {
        let index = self.inner.try_read().ok()?;
        index.matches(registry).then(|| index.mobs.clone())
    }

    pub(super) fn try_has_game_event_listener(
        &self,
        source: &ArcCell<Registry>,
        area: &BoundingBox,
    ) -> Option<bool> {
        if source.load().is_empty() {
            return Some(false);
        }
        let (registry, index) =
            Self::try_read_current(&self.inner, source, Index::matches, Index::rebuild)?;
        let has_listener = index
            .listeners
            .iter()
            .any(|&slot| index.intersects(slot, area));
        Arc::ptr_eq(&registry, &source.load()).then_some(has_listener)
    }

    /// Mobs with game event listeners whose body overlaps `area`, in list order.
    pub fn listeners(
        &self,
        registry: Arc<Registry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let slots: Vec<usize> = self.with_index(&registry, |index| {
            index
                .listeners
                .iter()
                .copied()
                .filter(|&slot| index.intersects(slot, &area))
                .collect()
        });
        slots.into_iter().map(move |slot| registry[slot].clone())
    }

    pub fn by_id(&self, registry: &Arc<Registry>, id: i32) -> Option<Arc<dyn EntityBase>> {
        let slot = self.with_index(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    pub(super) fn by_id_for_removal(
        &self,
        registry: &Arc<Registry>,
        id: i32,
    ) -> Option<Arc<dyn EntityBase>> {
        if let Ok(index) = self.inner.try_read()
            && index.matches(registry)
        {
            return index.slots.get(&id).map(|&slot| registry[slot].clone());
        }

        if RETAIN_REGISTRY_ENTRIES
            .try_with(LocalCell::get)
            .unwrap_or_default()
            && let Some(slot) = next_removal_slot(registry)
        {
            return seek_removal_slot(registry, slot, id).map(|slot| registry[slot].clone());
        }

        // Rebuilding here would be wasted by the removal. The last matching ID wins in the index.
        registry
            .iter()
            .rev()
            .find(|entity| entity.get_entity().entity_id == id)
            .cloned()
    }

    /// The first entity with `uuid` in registry order, without a scan.
    pub fn by_uuid(&self, registry: &Arc<Registry>, uuid: Uuid) -> Option<Arc<dyn EntityBase>> {
        let slot = self.with_index(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_id(&self, registry: &Arc<PlayerRegistry>, id: i32) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_uuid(
        &self,
        registry: &Arc<PlayerRegistry>,
        uuid: Uuid,
    ) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn set_bounds(&self, entity_id: i32, bounds: &AtomicCell<BoundingBox>, area: BoundingBox) {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }

    /// Pins both current indices while committing an isolated movement.
    /// The caller holds the actor's bounds owner exclusively and publishes the bounds in `apply`.
    pub fn try_update_isolated_actor_bounds(
        &self,
        world: &World,
        entity_id: i32,
        swept: BoundingBox,
        player_clearance: BoundingBox,
        bounds: BoundingBox,
        apply: impl FnOnce() -> bool,
    ) {
        self.try_apply_isolated_movement(
            world,
            entity_id,
            &IsolatedMovement {
                swept,
                player_clearance,
                bounds,
                listener_clearance: None,
            },
            apply,
        );
    }

    pub(crate) fn try_apply_isolated_movement(
        &self,
        world: &World,
        entity_id: i32,
        movement: &IsolatedMovement,
        apply: impl FnOnce() -> bool,
    ) {
        let &IsolatedMovement {
            swept,
            player_clearance,
            bounds,
            listener_clearance,
        } = movement;
        let Some((players, player_index)) = Self::try_read_current(
            &self.players,
            &world.players,
            PlayerIndex::matches,
            PlayerIndex::rebuild,
        ) else {
            return;
        };
        let Some((entities, index)) =
            Self::try_read_current(&self.inner, &world.entities, Index::matches, Index::rebuild)
        else {
            return;
        };
        let registries_unchanged = || {
            Arc::ptr_eq(&entities, &world.entities.load())
                && Arc::ptr_eq(&players, &world.players.load())
        };
        let Some(&own_slot) = index.slots.get(&entity_id) else {
            return;
        };
        // An isolated throw must not pass through a head or tail outside
        // the parent box. Resolve that contact on the owning world tick.
        if index.dragon_parts_at(&entities, &swept).next().is_some() {
            return;
        }
        let next_range = Index::entity_range(&bounds);
        if (listener_clearance.is_none() || index.listeners.is_empty())
            && let Some(swept_range) = Index::entity_range(&swept)
            && let Some(player_range) = Index::entity_range(&player_clearance)
            && next_range.is_some()
            && next_range == index.ranges[own_slot]
            && index.oversized.is_empty()
            && player_index.oversized.is_empty()
            && index
                .indexed_members(swept_range)
                .all(|slot| slot == own_slot)
            && player_range
                .indexed_members(&player_index.cells)
                .next()
                .is_none()
        {
            // A same-cell bounds update cannot introduce a new candidate while membership is pinned.
            if registries_unchanged() && apply() {
                index.bounds[own_slot].store(bounds);
            }
            return;
        }
        drop(index);
        drop(player_index);

        // Nearby candidates and checked listeners can change their exact bounds under shared membership.
        let (Ok(player_index), Ok(mut index)) = (self.players.try_write(), self.inner.try_write())
        else {
            return;
        };
        if !index.matches(&entities) || !player_index.matches(&players) {
            return;
        }
        let Some(&own_slot) = index.slots.get(&entity_id) else {
            return;
        };
        if index.any_intersects(&swept, Some(own_slot))
            || index.dragon_parts_at(&entities, &swept).next().is_some()
            || player_index.any_intersects(&player_clearance, None)
            || listener_clearance.is_some_and(|area| {
                index
                    .listeners
                    .iter()
                    .any(|&slot| index.intersects(slot, &area))
            })
        {
            return;
        }
        if registries_unchanged() && apply() {
            index.update(entity_id, &bounds);
        }
    }

    /// The caller owns the player's bounds guard through the indexed commit.
    pub(crate) fn try_move_regional_player<T>(
        &self,
        world: &World,
        player: &Player,
        bounds: BoundingBox,
        clear_area: Option<BoundingBox>,
        apply: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let entity_id = player.get_entity().entity_id;
        if let Ok(index) = self.players.try_read() {
            let players = world.players.load();
            if index.matches(&players)
                && let Some(&slot) = index.slots.get(&entity_id)
                && std::ptr::eq(players[slot].as_ref(), player)
                && Index::entity_range(&bounds).is_some_and(|next| index.ranges[slot] == Some(next))
            {
                let active_actors = clear_area.and_then(|area| {
                    let range = Index::entity_range(&area)?;
                    // Bounds may move under a reader, but cell membership cannot.
                    if !index.oversized.is_empty()
                        || range
                            .indexed_members(&index.cells)
                            .any(|other| other != slot)
                    {
                        return None;
                    }
                    let actors = self.inner.try_read().ok()?;
                    let entities = world.entities.load();
                    let isolated = actors.matches(&entities)
                        && actors.oversized.is_empty()
                        && actors.indexed_members(range).next().is_none();
                    isolated.then_some((entities, actors))
                });
                if (clear_area.is_none() || active_actors.is_some())
                    && Arc::ptr_eq(&players, &world.players.load())
                    && active_actors
                        .as_ref()
                        .is_none_or(|(entities, _)| Arc::ptr_eq(entities, &world.entities.load()))
                {
                    let result = apply()?;
                    index.bounds[slot].store(bounds);
                    return Some(result);
                }
            }
        }

        let mut index = self.players.try_write().ok()?;
        let players = world.players.load_full();
        if !index.matches(&players) {
            index.rebuild(&players);
        }
        let &slot = index.slots.get(&entity_id)?;
        let active_actors = if let Some(area) = clear_area {
            let mut actors = self.inner.try_write().ok()?;
            let entities = world.entities.load_full();
            if !actors.matches(&entities) {
                actors.rebuild(&entities);
            }
            if actors.any_intersects(&area, None) || index.any_intersects(&area, Some(slot)) {
                return None;
            }
            Some((entities, actors))
        } else {
            None
        };
        if !std::ptr::eq(players[slot].as_ref(), player)
            || !Arc::ptr_eq(&players, &world.players.load())
            || active_actors
                .as_ref()
                .is_some_and(|(entities, _)| !Arc::ptr_eq(entities, &world.entities.load()))
        {
            return None;
        }
        let result = apply()?;
        index.update(entity_id, &bounds);
        Some(result)
    }

    /// Keeps neighboring cells free of actors while the player places a full block.
    /// The caller already holds the placing player's bounds guard.
    pub(super) fn try_with_placement_space<R>(
        &self,
        world: &World,
        player: &Player,
        area: &BoundingBox,
        apply: impl FnOnce(&dyn Fn() -> bool) -> Option<R>,
    ) -> Option<R> {
        let entity = player.get_entity();
        if entity.bounding_box.load().intersects(area) {
            return None;
        }
        let range = Index::entity_range(area)?;
        let (players, player_index) = Self::try_read_current(
            &self.players,
            &world.players,
            PlayerIndex::matches,
            PlayerIndex::rebuild,
        )?;
        let &owner = player_index.slots.get(&entity.entity_id)?;
        let (entities, index) =
            Self::try_read_current(&self.inner, &world.entities, Index::matches, Index::rebuild)?;
        // Same-cell movement can update bounds under a read guard. Exclude
        // other members of the cells as well as those intersecting the block.
        if !std::ptr::eq(players[owner].as_ref(), player)
            || !player_index.oversized.is_empty()
            || !index.oversized.is_empty()
            || range
                .indexed_members(&player_index.cells)
                .any(|slot| slot != owner)
            || index.indexed_members(range).next().is_some()
        {
            return None;
        }
        let same_members = || {
            Arc::ptr_eq(&players, &world.players.load())
                && Arc::ptr_eq(&entities, &world.entities.load())
        };
        same_members().then(|| apply(&same_members)).flatten()
    }

    /// Pins the cell memberships of an isolated drop and its only possible collector.
    pub(super) fn try_with_pickup_contact<R>(
        &self,
        world: &World,
        item: i32,
        area: &BoundingBox,
        collect: impl FnOnce(&Arc<Player>, &dyn Fn(&BoundingBox) -> bool) -> Option<R>,
    ) -> Option<R> {
        let range = Index::entity_range(area)?;
        let (players, player_index) = Self::try_read_current(
            &self.players,
            &world.players,
            PlayerIndex::matches,
            PlayerIndex::rebuild,
        )?;
        let mut candidates = range.indexed_members(&player_index.cells);
        let collector = candidates.next()?;
        if !player_index.oversized.is_empty()
            || candidates.any(|slot| slot != collector)
            || !player_index.intersects(collector, area)
        {
            return None;
        }
        let (entities, index) =
            Self::try_read_current(&self.inner, &world.entities, Index::matches, Index::rebuild)?;
        let &source = index.slots.get(&item)?;
        // A same-cell bounds change can introduce a contact under the read guard.
        // Reserve the whole cells, including possible vehicles, merges and mob collectors.
        if !index.oversized.is_empty() {
            return None;
        }
        let uncontested = |bounds: &BoundingBox| {
            Index::entity_range(bounds).is_some_and(|covered| {
                !index
                    .indexed_members(covered)
                    .any(|slot| slot != source && !entities[slot].get_entity().is_removed())
            }) && Arc::ptr_eq(&players, &world.players.load())
                && Arc::ptr_eq(&entities, &world.entities.load())
        };
        uncontested(area)
            .then(|| collect(&players[collector], &uncontested))
            .flatten()
    }

    pub fn set_player_bounds(
        &self,
        entity_id: i32,
        bounds: &AtomicCell<BoundingBox>,
        area: BoundingBox,
    ) {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{
        Entity,
        ai::test_support::world,
        interaction::InteractionEntity,
        item::ItemEntity,
        living::LivingEntity,
        passive::{allay::AllayEntity, cow::CowEntity},
        projectile::abstract_arrow::{get_entity_hit_result, get_many_entity_hit_result},
        r#type::from_type,
    };
    use crate::server::TickDeadline;
    use sculith_data::{entity::EntityType, item::Item, item_stack::ItemStack};
    use sculith_util::math::{position::BlockPos, vector3::Vector3};
    use sculith_world::chunk::ChunkData;
    use std::time::{Duration, Instant};

    fn ids(world: &super::super::World, area: &BoundingBox) -> Vec<i32> {
        world
            .get_entities_at_box(area)
            .iter()
            .map(|entity| entity.get_entity().entity_id)
            .collect()
    }

    #[test]
    fn player_queries_keep_unique_slots_in_order_after_cell_changes() {
        let area = BoundingBox::new(
            Vector3::new(-0.25, 63.75, -0.25),
            Vector3::new(0.25, 64.25, 0.25),
        );
        let missed = BoundingBox::new(Vector3::new(0.3, 64.0, 0.3), Vector3::new(0.6, 64.3, 0.6));
        let giant = BoundingBox::new(
            Vector3::new(-128.0, 63.0, -128.0),
            Vector3::new(128.0, 66.0, 128.0),
        );
        for count in [1, 63, 64, 65, 127, 128, 129, 512] {
            let mut index = PlayerIndex::default();
            for slot in 0..count {
                let bounds = if slot == 0 {
                    giant
                } else if slot % 3 == 1 {
                    missed
                } else {
                    area
                };
                let range = Index::entity_range(&bounds);
                index.slots.insert(slot as i32, slot);
                index.bounds.push(AtomicCell::new(bounds));
                index.ranges.push(range);
                index.insert(slot, range);
            }
            for (id, bounds) in [(0, giant), (0, missed), (0, area), (count - 1, giant)] {
                index.update(id as i32, &bounds);
                for query in [area, missed, giant] {
                    let expected = (0..count)
                        .filter(|&slot| index.intersects(slot, &query))
                        .collect::<Vec<_>>();
                    assert_eq!(index.candidates(&query), expected);
                }
            }
        }
    }

    #[tokio::test]
    async fn isolated_regional_player_moves_share_index_readers()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::play_input_session;

        let folder = tempfile::tempdir()?;
        let (_server, world, player, client) = play_input_session(&folder).await;
        let entity = player.get_entity();
        let position = Vector3::new(2.0, 100.0, 2.0);
        let destination = Vector3::new(2.125, 100.0, 2.0);
        entity.set_pos(position);

        let bounds_at = |pos| {
            Entity::make_bounding_box(entity.entity_type, pos, &entity.entity_dimension.load())
        };
        let bounds = bounds_at(destination);
        let clearance = entity
            .bounding_box
            .load()
            .minmax(&bounds)
            .expand(1.0, 0.5, 1.0);
        let arrival = BoundingBox::new_array([2.35, 100.1, 1.9], [2.4, 100.3, 2.1]);
        let index = &world.entity_index;
        assert!(
            index
                .query_players(world.players.load_full(), arrival)
                .next()
                .is_none()
        );
        index.with_index(&world.entities.load(), |_| ());

        let commit = |bounds, clearance| {
            entity
                .bounding_box
                .try_with_current_world(&world, || {
                    index.try_move_regional_player(&world, &player, bounds, clearance, || Some(()))
                })
                .flatten()
        };
        let players_read = index.players.read().map_err(|_| "player index lock")?;
        let actors_read = index.inner.read().map_err(|_| "actor index lock")?;
        assert_eq!(commit(bounds, Some(clearance)), Some(()));
        assert!(commit(bounds_at(Vector3::new(5.0, 100.0, 2.0)), None).is_none());
        drop((players_read, actors_read));
        let indexed = index
            .query_players(world.players.load_full(), arrival)
            .next()
            .ok_or("player bounds did not reach the arrival area")?;
        assert!(Arc::ptr_eq(&indexed, &player));
        entity.set_pos(destination);

        let neighbor = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(3.75, 100.0, 3.75),
            &EntityType::INTERACTION,
        ));
        let neighbor_bounds = BoundingBox::new_array([3.6, 100.0, 3.6], [3.9, 101.0, 3.9]);
        assert!(!neighbor_bounds.intersects(&clearance));
        neighbor.get_entity().bounding_box.store(neighbor_bounds);
        world.entities.store(Arc::new(vec![neighbor]));
        index.with_index(&world.entities.load(), |_| ());

        let actors_read = index.inner.read().map_err(|_| "actor index lock")?;
        assert!(commit(bounds, Some(clearance)).is_none());
        drop(actors_read);
        assert_eq!(commit(bounds, Some(clearance)), Some(()));

        world.entities.store(Arc::default());
        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn registration_keeps_uuids_in_sync_with_live_snapshots()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let create_actor = || -> Arc<dyn EntityBase> {
            InteractionEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            ))
        };
        let first = create_actor();
        let first_uuid = first.get_entity().entity_uuid;
        let pending = world
            .reserve_entity_registration(first_uuid)
            .ok_or("new entity UUID was unavailable")?;
        assert!(world.reserve_entity_registration(first_uuid).is_none());
        drop(pending);

        world.add_entity_silent(first.clone());
        let appended = world.entities.load_full();
        LIVE_ENTITY_UUIDS.with(|state| {
            let state = state.borrow();
            assert!(state.matches(&appended));
            assert!(state.ids.contains(&first_uuid));
        });
        assert!(world.reserve_entity_registration(first_uuid).is_none());

        let replacement = create_actor();
        let replacement_uuid = replacement.get_entity().entity_uuid;
        world.entities.store(Arc::new(vec![replacement]));
        assert!(world.reserve_entity_registration(first_uuid).is_some());
        assert!(
            world
                .reserve_entity_registration(replacement_uuid)
                .is_none()
        );

        LIVE_ENTITY_UUIDS.with(|state| {
            let _borrowed = state.borrow_mut();
            world.append_live_entity(&first);
            assert!(world.reserve_entity_registration(first_uuid).is_none());
        });
        assert!(world.reserve_entity_registration(first_uuid).is_none());

        world.entities.store(appended);
        world.remove_entity(first.as_ref());
        assert!(world.reserve_entity_registration(first_uuid).is_some());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn registration_reuses_only_unshared_registry_buffers()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let actor = || -> Arc<dyn EntityBase> {
            InteractionEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            ))
        };
        let first = actor();
        let second = actor();
        let third = actor();

        SPARE_REGISTRY.with(|spare| spare.set(SpareRegistry::default()));
        let mut initial = Vec::with_capacity(8);
        initial.push(first.clone());
        let reused_address = initial.as_ptr();
        world.entities.store(Arc::new(initial));

        world.add_entity_silent(second.clone());
        SPARE_REGISTRY.with(|spare| {
            let buffer = spare.take();
            assert!(buffer.entries.is_empty());
            assert!(buffer.successor.is_none());
            assert_eq!(buffer.entries.as_ptr(), reused_address);
            spare.set(buffer);
        });

        let retained = world.entities.load_full();
        world.add_entity_silent(third.clone());
        let published = world.entities.load_full();
        assert_eq!(published.as_ptr(), reused_address);
        assert_eq!(published.len(), 3);
        assert!(Arc::ptr_eq(&published[0], &first));
        assert!(Arc::ptr_eq(&published[1], &second));
        assert!(Arc::ptr_eq(&published[2], &third));
        assert_eq!(retained.len(), 2);
        assert!(Arc::ptr_eq(&retained[0], &first));
        assert!(Arc::ptr_eq(&retained[1], &second));
        assert_eq!(
            SPARE_REGISTRY.with(|spare| spare.take().entries.capacity()),
            0
        );

        assert!(
            world
                .reserve_entity_registration(third.get_entity().entity_uuid)
                .is_none()
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_registration_reuses_only_the_matching_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let [first, second, third, fourth, fifth] = std::array::from_fn(|_| {
            InteractionEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            )) as Arc<dyn EntityBase>
        });
        SPARE_REGISTRY.with(|spare| spare.set(SpareRegistry::default()));
        let mut initial = Vec::with_capacity(8);
        initial.push(first.clone());
        let initial_address = initial.as_ptr();
        world.entities.store(Arc::new(initial));

        let check_order = |snapshot: &Registry, actors: &[&Arc<dyn EntityBase>]| {
            assert_eq!(snapshot.len(), actors.len());
            assert!(snapshot.iter().zip(actors).all(|(a, b)| Arc::ptr_eq(a, b)));
        };
        with_registry_reuse_scope(|| {
            world.add_entity_silent(second.clone());
            let retained = world.entities.load_full();
            check_order(&retained, &[&first, &second]);
            assert!(
                world
                    .get_entity_by_id(second.get_entity().entity_id)
                    .is_some()
            );
            SPARE_REGISTRY.with(|spare| {
                let saved = spare.take();
                check_order(&saved.entries, &[&first]);
                assert!(
                    saved
                        .successor
                        .as_ref()
                        .is_some_and(|successor| { successor.as_ptr() == Arc::as_ptr(&retained) })
                );
                spare.set(saved);
            });

            with_registry_reuse_scope(|| world.add_entity_silent(third.clone()));
            assert_eq!(world.entities.load().as_ptr(), initial_address);
            check_order(&world.entities.load(), &[&first, &second, &third]);
            check_order(&retained, &[&first, &second]);

            world.add_entity_silent(fourth.clone());
            check_order(&world.entities.load(), &[&first, &second, &third, &fourth]);
            world
                .entities
                .store(Arc::new(vec![third.clone(), first.clone()]));
            world.add_entity_silent(fifth.clone());
            check_order(&world.entities.load(), &[&third, &first, &fifth]);
        });
        let spare = SPARE_REGISTRY.with(LocalCell::take);
        assert!(spare.entries.is_empty());
        assert!(spare.successor.is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_removal_reuses_only_the_matching_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let [first, second, third, fourth] = std::array::from_fn(|_| {
            InteractionEntity::new(Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            )) as Arc<dyn EntityBase>
        });
        SPARE_REGISTRY.with(|spare| spare.set(SpareRegistry::default()));
        let initial = vec![first.clone(), second.clone(), third.clone(), fourth.clone()];
        let initial_address = initial.as_ptr();
        world.entities.store(Arc::new(initial));

        let check_order = |snapshot: &Registry, actors: &[&Arc<dyn EntityBase>]| {
            assert_eq!(snapshot.len(), actors.len());
            assert!(snapshot.iter().zip(actors).all(|(a, b)| Arc::ptr_eq(a, b)));
        };
        with_registry_reuse_scope(|| {
            let next_slot = || next_removal_slot(&world.entities.load());
            world
                .entity_index
                .with_index(&world.entities.load(), |_| ());
            remove_from_registry(&world, first.get_entity().entity_uuid);
            assert_eq!(next_slot(), Some(0));
            let retained = world.entities.load_full();
            assert_eq!(
                next_removal_slot(&Arc::new(retained.as_ref().clone())),
                None
            );
            check_order(&retained, &[&second, &third, &fourth]);

            remove_from_registry(&world, third.get_entity().entity_uuid);
            assert_eq!(next_slot(), None);
            assert_eq!(world.entities.load().as_ptr(), initial_address);
            check_order(&world.entities.load(), &[&second, &fourth]);
            check_order(&retained, &[&second, &third, &fourth]);

            remove_from_registry(&world, second.get_entity().entity_uuid);
            check_order(&world.entities.load(), &[&fourth]);
            assert_ne!(world.entities.load().as_ptr(), retained.as_ptr());
            SPARE_REGISTRY.with(|spare| {
                let saved = spare.take();
                check_order(&saved.entries, &[&fourth]);
                spare.set(saved);
            });

            world.entities.store(Arc::new(vec![first.clone()]));
            remove_from_registry(&world, fourth.get_entity().entity_uuid);
            check_order(&world.entities.load(), &[&first]);

            world.append_live_entity(&second);
            remove_from_registry(&world, first.get_entity().entity_uuid);
            check_order(&world.entities.load(), &[&second]);
            world.append_live_entity(&third);
            check_order(&world.entities.load(), &[&second, &third]);

            let index = &world.entity_index;
            world.entities.store(Arc::new(vec![
                first.clone(),
                second.clone(),
                third.clone(),
                fourth.clone(),
            ]));
            index.with_index(&world.entities.load(), |_| ());
            remove_from_registry(&world, first.get_entity().entity_uuid);
            assert_eq!(next_slot(), Some(0));
            assert!(
                index
                    .by_id_for_removal(&world.entities.load(), second.get_entity().entity_id)
                    .is_some_and(|found| Arc::ptr_eq(&found, &second))
            );
            remove_from_registry(&world, second.get_entity().entity_uuid);
            check_order(&world.entities.load(), &[&third, &fourth]);
            assert_eq!(next_slot(), Some(0));
            with_registry_reuse_scope(|| {
                remove_from_registry(&world, third.get_entity().entity_uuid);
            });
            assert_eq!(next_slot(), None);
            check_order(&world.entities.load(), &[&fourth]);

            // Both occurrences must disappear even though this predecessor cannot be mirrored.
            world.entities.store(Arc::new(vec![
                fourth.clone(),
                first.clone(),
                fourth.clone(),
                second.clone(),
            ]));
            remove_from_registry(&world, fourth.get_entity().entity_uuid);
            check_order(&world.entities.load(), &[&first, &second]);
        });
        let spare = SPARE_REGISTRY.with(LocalCell::take);
        assert!(spare.entries.is_empty());
        assert!(spare.successor.is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn group_removals_follow_skipped_and_reverse_targets_across_readers()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let actors: Registry = (0..32)
            .map(|_| {
                InteractionEntity::new(Entity::new(
                    world.clone(),
                    Vector3::new(0.5, 64.0, 0.5),
                    &EntityType::INTERACTION,
                )) as Arc<dyn EntityBase>
            })
            .collect();
        let original = Arc::new(actors.clone());
        world.entities.store(original.clone());
        let index = &world.entity_index;
        prepare_group_removals(&world, 32);
        assert_eq!(next_removal_slot(&original), None);
        with_registry_reuse_scope(|| {
            prepare_group_removals(&world, 32);
            assert_eq!(next_removal_slot(&original), Some(0));
            let mut survivors = actors.clone();
            for id in (0..32).rev().step_by(2).chain((0..32).step_by(2)) {
                let actor = &actors[id];
                let slot = if id % 2 == 1 { id } else { 0 };
                let current = world.entities.load_full();
                assert!(
                    index
                        .by_id_for_removal(&current, actor.get_entity().entity_id)
                        .is_some_and(|found| Arc::ptr_eq(&found, actor))
                );
                assert_eq!(next_removal_slot(&current), Some(slot));
                assert!(index.cached_mob_slots(&current).is_none());
                remove_from_registry(&world, actor.get_entity().entity_uuid);
                // Every predecessor is still held. Only the weak hint can be reused.
                assert_eq!(current.len(), survivors.len());
                assert!(
                    current
                        .iter()
                        .zip(&survivors)
                        .all(|(a, b)| Arc::ptr_eq(a, b))
                );
                survivors.remove(slot);
                let next = world.entities.load_full();
                assert_eq!(next.len(), survivors.len());
                assert!(next.iter().zip(&survivors).all(|(a, b)| Arc::ptr_eq(a, b)));
                assert_eq!(next_removal_slot(&next), (!next.is_empty()).then_some(slot));
                assert_eq!(next_removal_slot(&current), None);
                SPARE_REGISTRY.with(|spare| {
                    let saved = spare.take();
                    assert!(saved.entries.is_empty());
                    spare.set(saved);
                });
            }
        });
        assert!(world.entities.load().is_empty());
        assert_eq!(original.len(), 32);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn group_removals_recheck_identity_after_snapshot_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let make = |id, uuid| -> Arc<dyn EntityBase> {
            InteractionEntity::new(Entity::from_uuid_with_id(
                id,
                uuid,
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            ))
        };
        let initial: Registry = (0..16)
            .map(|_| make(Entity::reserve_ids(1), Uuid::new_v4()))
            .collect();
        let first = initial[0].get_entity();
        let last_id = make(first.entity_id, Uuid::new_v4());
        let last_uuid = make(Entity::reserve_ids(1), first.entity_uuid);
        with_registry_reuse_scope(|| {
            let old = Arc::new(initial.clone());
            world.entities.store(old.clone());
            prepare_group_removals(&world, 16);
            assert_eq!(next_removal_slot(&old), Some(0));
            for duplicate in [&last_id, &last_uuid] {
                let mut changed = initial.clone();
                changed.push(duplicate.clone());
                world.entities.store(Arc::new(changed));
                prepare_group_removals(&world, 16);
                let current = world.entities.load_full();
                assert_eq!(next_removal_slot(&current), None);
                if Arc::ptr_eq(duplicate, &last_id) {
                    assert!(
                        world
                            .entity_index
                            .by_id_for_removal(&current, first.entity_id)
                            .is_some_and(|found| Arc::ptr_eq(&found, &last_id))
                    );
                } else {
                    remove_from_registry(&world, first.entity_uuid);
                    let next = world.entities.load();
                    assert_eq!(next.len(), 15);
                    assert!(
                        next.iter()
                            .zip(&initial[1..])
                            .all(|(a, b)| Arc::ptr_eq(a, b))
                    );
                }
            }
        });
        world.entities.store(Arc::new(Vec::new()));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn removal_retry_discards_the_old_slot() -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        struct ReplaceOnRead {
            entity: Entity,
            armed: AtomicBool,
            survivor: Arc<dyn EntityBase>,
        }
        impl EntityBase for ReplaceOnRead {
            fn get_entity(&self) -> &Entity {
                if self.armed.swap(false, Relaxed) {
                    self.entity
                        .world
                        .load()
                        .entities
                        .store(Arc::new(vec![self.survivor.clone()]));
                }
                &self.entity
            }

            fn get_living_entity(&self) -> Option<&LivingEntity> {
                None
            }

            fn cast_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let make = || {
            Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            )
        };
        let first: Arc<dyn EntityBase> = InteractionEntity::new(make());
        let target = Arc::new(ReplaceOnRead {
            entity: make(),
            armed: AtomicBool::new(false),
            survivor: first.clone(),
        });
        world
            .entities
            .store(Arc::new(vec![first.clone(), target.clone()]));
        world
            .entity_index
            .with_index(&world.entities.load(), |_| ());
        with_registry_reuse_scope(|| {
            remove_from_registry(&world, first.get_entity().entity_uuid);
            assert_eq!(next_removal_slot(&world.entities.load()), Some(0));
            // A concurrent publication now owns slot zero while the old UUID is checked.
            target.armed.store(true, Relaxed);
            remove_from_registry(&world, target.entity.entity_uuid);
            let current = world.entities.load();
            assert_eq!(current.len(), 1);
            assert!(Arc::ptr_eq(&current[0], &first));
            assert_eq!(next_removal_slot(&current), None);
        });
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_registration_releases_prefix_before_reentrant_drop_on_unwind()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        struct RegisterOnDrop {
            entity: Entity,
            next: Arc<dyn EntityBase>,
            scope_was_active: Arc<AtomicBool>,
        }

        impl EntityBase for RegisterOnDrop {
            fn get_entity(&self) -> &Entity {
                &self.entity
            }

            fn get_living_entity(&self) -> Option<&LivingEntity> {
                None
            }

            fn cast_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        impl Drop for RegisterOnDrop {
            fn drop(&mut self) {
                let world = self.entity.world.load();
                self.scope_was_active
                    .store(RETAIN_REGISTRY_ENTRIES.with(LocalCell::get), Relaxed);
                with_registry_reuse_scope(|| world.add_entity_silent(self.next.clone()));
            }
        }

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let make_entity = || {
            Entity::new(
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            )
        };
        let next: Arc<dyn EntityBase> = InteractionEntity::new(make_entity());
        let appended: Arc<dyn EntityBase> = InteractionEntity::new(make_entity());
        let scope_was_active = Arc::new(AtomicBool::new(true));
        let retiring: Arc<dyn EntityBase> = Arc::new(RegisterOnDrop {
            entity: make_entity(),
            next: next.clone(),
            scope_was_active: scope_was_active.clone(),
        });
        SPARE_REGISTRY.with(|spare| spare.set(SpareRegistry::default()));
        world.entities.store(Arc::new(vec![retiring]));

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_registry_reuse_scope(|| {
                world.append_live_entity(&appended);
                world.entities.store(Arc::new(Vec::new()));
                assert!(world.entities.load().is_empty());
                std::panic::resume_unwind(Box::new(()));
            });
        }));
        assert!(unwind.is_err());
        assert!(!scope_was_active.load(Relaxed));
        assert!(!RETAIN_REGISTRY_ENTRIES.with(LocalCell::get));
        let snapshot = world.entities.load_full();
        assert_eq!(snapshot.len(), 1);
        assert!(Arc::ptr_eq(&snapshot[0], &next));
        let spare = SPARE_REGISTRY.with(LocalCell::take);
        assert!(spare.entries.is_empty());
        assert!(spare.successor.is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn mob_slots_follow_registry_generation_and_skip_busy_indices()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let position = Vector3::new(0.5, 64.0, 0.5);
        let cow = CowEntity::new(Entity::new(world.clone(), position, &EntityType::COW));
        let marker = InteractionEntity::new(Entity::new(
            world.clone(),
            position,
            &EntityType::INTERACTION,
        ));
        world
            .entities
            .store(Arc::new(vec![marker.clone(), cow.clone()]));
        let original = world.entities.load_full();
        let index = &world.entity_index;
        let cow_id = cow.get_entity().entity_id;
        assert!(index.cached_mob_slots(&original).is_none());
        assert!(world.get_entity_by_id(cow_id).is_some());
        let slots = index
            .cached_mob_slots(&original)
            .ok_or("missing mob slots")?;
        assert_eq!(slots.as_ref(), &[1]);

        world.entities.store(Arc::new(vec![cow, marker]));
        let current = world.entities.load_full();
        assert!(index.cached_mob_slots(&current).is_none());
        assert!(world.get_entity_by_id(cow_id).is_some());
        assert!(index.cached_mob_slots(&original).is_none());
        assert_eq!(index.cached_mob_slots(&current).as_deref(), Some(&[0][..]));
        assert_eq!(slots.as_ref(), &[1]);
        let writer = index
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(index.cached_mob_slots(&current).is_none());
        drop(writer);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn removal_lookup_follows_registry_order_without_rebuilding()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let index = &world.entity_index;
        let id = Entity::reserve_ids(1);
        let make_entity = || -> Arc<dyn EntityBase> {
            InteractionEntity::new(Entity::from_uuid_with_id(
                id,
                Uuid::new_v4(),
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            ))
        };

        let original = Arc::new(vec![make_entity()]);
        world.entities.store(original.clone());
        assert!(index.by_id(&original, id).is_some());

        let last = make_entity();
        world
            .entities
            .store(Arc::new(vec![make_entity(), last.clone()]));
        let current = world.entities.load_full();
        let found = index
            .by_id_for_removal(&current, id)
            .ok_or("missing replacement for removal")?;
        assert!(Arc::ptr_eq(&found, &last));
        assert!(index.cached_mob_slots(&original).is_some());
        assert!(index.cached_mob_slots(&current).is_none());

        let indexed = index
            .by_id(&current, id)
            .ok_or("missing indexed replacement")?;
        with_registry_reuse_scope(|| {
            let uuid = last.get_entity().entity_uuid;
            assert!(unique_removal_slot(index, &current, uuid).is_none());
        });
        let cached = index
            .by_id_for_removal(&current, id)
            .ok_or("missing cached removal lookup")?;
        assert!(Arc::ptr_eq(&found, &indexed));
        assert!(Arc::ptr_eq(&cached, &indexed));

        with_registry_reuse_scope(|| {
            let uuid = last.get_entity().entity_uuid;
            let duplicate = InteractionEntity::new(Entity::from_uuid(
                uuid,
                world.clone(),
                Vector3::new(0.5, 64.0, 0.5),
                &EntityType::INTERACTION,
            ));
            world
                .entities
                .store(Arc::new(vec![last.clone(), duplicate]));
            index.with_index(&world.entities.load(), |_| ());
            assert!(unique_removal_slot(index, &world.entities.load(), uuid).is_none());
            remove_from_registry(&world, uuid);
            assert!(world.entities.load().is_empty());
        });
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn game_event_query_refreshes_the_listener_index_when_available()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let position = Vector3::new(0.5, 64.0, 0.5);
        let allay = AllayEntity::new(Entity::new(world.clone(), position, &EntityType::ALLAY));
        let cow = CowEntity::new(Entity::new(world.clone(), position, &EntityType::COW));
        let area = allay.get_entity().bounding_box.load();
        let index = &world.entity_index;
        let query = || index.try_has_game_event_listener(&world.entities, &area);

        world.entities.store(Arc::new(vec![cow.clone()]));
        assert_eq!(query(), Some(false));

        let reader = index
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        world.entities.store(Arc::new(vec![cow.clone(), allay]));
        assert_eq!(query(), None);
        drop(reader);
        assert_eq!(query(), Some(true));

        world.entities.store(Arc::new(vec![cow]));
        assert_eq!(query(), Some(false));
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn isolated_items_can_move_while_both_indices_have_readers()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let items = [-10.0, 102.0].map(|x| {
            let position = Vector3::new(x, 66.0, 2.0);
            let chunk = BlockPos::floored_v(position).chunk_position();
            world
                .level
                .loaded_chunks
                .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
            Arc::new(ItemEntity::new_with_velocity(
                Entity::new(world.clone(), position, &EntityType::ITEM),
                ItemStack::new(1, &Item::STONE),
                Vector3::new(0.3, -0.2, 0.0),
                ItemEntity::DEFAULT_PICKUP_DELAY,
            ))
        });
        world
            .entities
            .store(Arc::new(vec![items[0].clone(), items[1].clone()]));
        let old_bounds = items
            .each_ref()
            .map(|item| item.get_entity().bounding_box.load());
        assert_eq!(
            ids(&world, &old_bounds[0]),
            [items[0].get_entity().entity_id]
        );
        assert!(world.get_players_at_box(&old_bounds[0]).is_empty());

        // The old exclusive path could not move either item with these readers active.
        let entities = world
            .entity_index
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let players = world
            .entity_index
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let started = std::sync::Barrier::new(items.len());
        std::thread::scope(|threads| {
            for (id, item) in items.iter().enumerate() {
                let world = &world;
                let started = &started;
                threads.spawn(move || {
                    let chunk = item.get_entity().chunk_pos.load();
                    started.wait();
                    item.try_regional_motion(
                        world,
                        chunk,
                        id,
                        deadline,
                        &|pos| pos == chunk,
                        || {},
                    );
                });
            }
        });
        drop(players);
        drop(entities);

        for (item, old) in items.iter().zip(old_bounds) {
            let entity = item.get_entity();
            let moved = entity.bounding_box.load();
            assert!(moved.min.x > old.max.x);
            assert!(ids(&world, &old).is_empty());
            assert_eq!(ids(&world, &moved), [entity.entity_id]);
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn regional_motion_uses_new_registries_before_a_world_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let start = Vector3::new(102.0, 66.0, 2.0);
        let chunk = BlockPos::floored_v(start).chunk_position();
        world
            .level
            .loaded_chunks
            .insert(chunk, ChunkData::empty_sync(chunk.x, chunk.y));
        let item = Arc::new(ItemEntity::new_with_velocity(
            Entity::new(world.clone(), start, &EntityType::ITEM),
            ItemStack::new(1, &Item::STONE),
            Vector3::new(0.3, -0.2, 0.0),
            ItemEntity::DEFAULT_PICKUP_DELAY,
        ));
        let entity = item.get_entity();
        let original = entity.bounding_box.load();
        let neighbor = InteractionEntity::new(Entity::new(
            world.clone(),
            start + Vector3::new(0.7, 0.0, 0.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![item.clone()]));
        assert_eq!(ids(&world, &original), [entity.entity_id]);
        assert!(world.get_players_at_box(&original).is_empty());

        // A newly registered neighbor must prevent isolated movement.
        world.entities.store(Arc::new(vec![item.clone(), neighbor]));
        let deadline = TickDeadline {
            at: Instant::now(),
            period: Duration::from_millis(50),
        };
        let mut published = false;
        item.try_regional_motion(&world, chunk, 0, deadline, &|pos| pos == chunk, || {
            published = true;
        });
        assert!(!published);
        assert_eq!(entity.pos.load(), start);
        let current = {
            let index = world
                .entity_index
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            index.matches(&world.entities.load())
        };
        assert!(current);

        // A regional expiry can replace the registry without a coordinated world tick.
        world.entities.store(Arc::new(vec![item.clone()]));
        world.players.store(Arc::default());
        item.try_regional_motion(&world, chunk, 0, deadline, &|pos| pos == chunk, || {
            published = true;
        });
        assert!(published);
        let moved = entity.bounding_box.load();
        assert!(moved.min.x > original.max.x);
        assert!(ids(&world, &original).is_empty());
        assert_eq!(ids(&world, &moved), [entity.entity_id]);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queries_follow_moves_resizes_and_registry_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let body = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.7, 64.0, 0.0),
            &EntityType::COW,
        ));
        world.entities.store(Arc::new(vec![body.clone()]));
        let area = BoundingBox::new(
            Vector3::new(-4.2, 64.0, -0.1),
            Vector3::new(-4.1, 65.0, 0.1),
        );
        assert!(ids(&world, &area).is_empty());
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_some()
        );
        // A bound change within the same grid cells still changes exact membership.
        body.get_entity().set_pos(Vector3::new(-4.6, 64.0, 0.0));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(8.0, 64.0, 0.0));
        assert!(ids(&world, &area).is_empty());
        body.get_entity().bounding_box.store(BoundingBox::new(
            Vector3::new(-5.0, 64.0, -13.0),
            Vector3::new(21.0, 65.0, 13.0),
        ));
        assert_eq!(ids(&world, &area), [body.get_entity().entity_id]);
        body.get_entity()
            .set_pose(sculith_data::entity::EntityPose::Dying);
        assert!(ids(&world, &area).is_empty());
        let replacement = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-4.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        world.entities.store(Arc::new(vec![replacement.clone()]));
        assert_eq!(ids(&world, &area), [replacement.entity.entity_id]);
        assert!(
            world
                .get_entity_by_id(body.get_entity().entity_id)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(body.get_entity().entity_uuid)
                .is_none()
        );
        assert!(
            world
                .get_entity_by_uuid(replacement.entity.entity_uuid)
                .is_some()
        );
        world.entities.store(Arc::new(Vec::new()));
        let removed = Arc::downgrade(&replacement);
        assert!(ids(&world, &area).is_empty());
        drop(replacement);
        assert!(removed.upgrade().is_none());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn queries_keep_order_and_coverage_across_cells_and_oversized_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let near = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(-0.1, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        let wide = InteractionEntity::new(Entity::new(
            world.clone(),
            Vector3::new(100.0, 64.0, 0.0),
            &EntityType::INTERACTION,
        ));
        wide.set_width(220.0);
        world
            .entities
            .store(Arc::new(vec![wide.clone(), near.clone()]));
        let area = BoundingBox::new(Vector3::new(-1.0, 63.0, -1.0), Vector3::new(1.0, 66.0, 1.0));
        assert_eq!(
            ids(&world, &area),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        let huge = BoundingBox::new(
            Vector3::new(-1e20, -1e20, -1e20),
            Vector3::new(1e20, 1e20, 1e20),
        );
        assert_eq!(
            ids(&world, &huge),
            [wide.entity.entity_id, near.entity.entity_id]
        );
        // Registry order can change independently of bounds, including island spawn ordering.
        world
            .entities
            .store(Arc::new(vec![near.clone(), wide.clone()]));
        assert_eq!(
            ids(&world, &area),
            [near.entity.entity_id, wide.entity.entity_id]
        );
        wide.set_width(1.0);
        assert_eq!(ids(&world, &area), [near.entity.entity_id]);
        let mut found = Vec::new();
        world.extend_entities_in_box_where(&mut found, usize::MAX, area, |_| true);
        assert_eq!(
            found
                .iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>(),
            [near.entity.entity_id]
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn collision_probes_match_full_bounds_scan() {
        let bounds_at = |left, right| {
            BoundingBox::new(
                Vector3::new(left, 64.1, 0.2),
                Vector3::new(right, 65.5, 0.8),
            )
        };
        let bounds = [
            bounds_at(0.5, 1.5),
            bounds_at(3.5, 4.5),
            bounds_at(12.1, 12.4),
            bounds_at(128.0, 1024.0),
        ];
        let mut actors = Index {
            types: vec![
                &EntityType::PIG,
                &EntityType::PIG,
                &EntityType::ARROW,
                &EntityType::PIG,
            ],
            bounds: bounds.into_iter().map(AtomicCell::new).collect(),
            excluded_projectiles: vec![false, false, true, false],
            ..Index::default()
        };
        let mut players = PlayerIndex {
            bounds: bounds.into_iter().map(AtomicCell::new).collect(),
            ..PlayerIndex::default()
        };
        for (slot, area) in bounds.iter().enumerate() {
            let range = Index::entity_range(area);
            actors.insert(slot, range);
            players.insert(slot, range);
        }

        for probe in [
            bounds_at(0.7, 1.1),
            bounds_at(1.5, 1.8),
            bounds_at(3.0, 5.0),
            bounds_at(12.0, 12.5),
            bounds_at(200.0, 201.0),
            bounds_at(-100.0, 2000.0),
            bounds_at(f64::NEG_INFINITY, f64::INFINITY),
        ] {
            for ignored in [None, Some(0), Some(1), Some(2), Some(3)] {
                let expected = bounds
                    .iter()
                    .enumerate()
                    .any(|(slot, area)| Some(slot) != ignored && probe.intersects(area));
                assert_eq!(actors.any_intersects(&probe, ignored), expected);
                assert_eq!(players.any_intersects(&probe, ignored), expected);
            }
        }
    }

    #[test]
    fn type_queries_match_a_full_scan_and_test_each_type_once() {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        const TYPES: [&EntityType; 4] = [
            &EntityType::ZOMBIE,
            &EntityType::VILLAGER,
            &EntityType::ARROW,
            &EntityType::IRON_GOLEM,
        ];
        let mut random = StdRng::seed_from_u64(7);
        let mut bounds = |spread: f64, sizes: [f64; 4]| {
            let corner = Vector3::new(
                random.random_range(-spread..spread),
                random.random_range(0.0..32.0),
                random.random_range(-spread..spread),
            );
            let size = sizes[random.random_range(0..4)];
            BoundingBox::new(corner, corner.add_raw(size, size, size))
        };
        let mut index = Index::default();
        for slot in 0..400 {
            // Many zombies, a few of the others, and no golem.
            let entity_type = match slot % 80 {
                0 => TYPES[1],
                40 => TYPES[2],
                _ => TYPES[0],
            };
            let area = bounds(64.0, [0.6, 2.0, 5.0, 200.0]);
            let range = Index::entity_range(&area);
            index.types.push(entity_type);
            index.by_type.entry(entity_type).or_default().push(slot);
            index.bounds.push(AtomicCell::new(area));
            index.excluded_projectiles.push(false);
            index.ranges.push(range);
            index.insert(slot, range);
        }

        let everywhere = BoundingBox::new(
            Vector3::new(f64::NEG_INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY),
            Vector3::new(f64::INFINITY, f64::INFINITY, f64::INFINITY),
        );
        // Include both a single cell (spatial scan) and an unbounded box (type scan).
        let cell = BoundingBox::new(Vector3::new(0.0, 0.0, 0.0), Vector3::new(1.0, 1.0, 1.0));
        let mut areas = vec![cell, everywhere];
        areas.extend((0..60).map(|_| bounds(80.0, [1.0, 8.0, 40.0, 150.0])));
        for area in areas {
            for wanted in [&TYPES[..1], &TYPES[1..2], &TYPES[1..3], &TYPES[3..], &TYPES] {
                let expected: Vec<usize> = (0..index.types.len())
                    .filter(|&slot| {
                        wanted.contains(&index.types[slot]) && index.intersects(slot, &area)
                    })
                    .collect();
                let tested = LocalCell::new(0);
                let actual = index.candidates_of_types(&area, |found| {
                    tested.set(tested.get() + 1);
                    wanted.contains(&found)
                });
                assert_eq!(actual, expected);
                assert_eq!(tested.get(), 3, "wanted {wanted:?} in {area:?}");
            }
        }
    }

    #[tokio::test]
    async fn arrow_queries_skip_concrete_projectiles_and_keep_hit_order()
    -> Result<(), Box<dyn std::error::Error>> {
        struct CustomArrowType(Entity);

        impl EntityBase for CustomArrowType {
            fn can_hit(&self) -> bool {
                true
            }

            fn is_pushable(&self) -> bool {
                true
            }

            fn get_entity(&self) -> &Entity {
                &self.0
            }

            fn get_living_entity(&self) -> Option<&LivingEntity> {
                None
            }

            fn cast_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let from = Vector3::new(0.0, 64.1, 0.5);
        let to = Vector3::new(4.0, 64.1, 0.5);
        let at = |x| Vector3::new(x, 64.0, 0.5);
        let make_projectile = |kind, pos| from_type(kind, pos, &world, Uuid::new_v4());
        let shooter = make_projectile(&EntityType::ARROW, from);
        let arrow = make_projectile(&EntityType::ARROW, at(0.5));
        let spectral = make_projectile(&EntityType::SPECTRAL_ARROW, at(1.0));
        let trident = make_projectile(&EntityType::TRIDENT, at(1.5));
        assert!(
            [&arrow, &spectral, &trident]
                .into_iter()
                .all(|entity| entity.receives_player_touch() && !entity.is_pushable())
        );
        let custom = Arc::new(CustomArrowType(Entity::new(
            world.clone(),
            at(2.0),
            &EntityType::ARROW,
        )));
        let cow = CowEntity::new(Entity::new(world.clone(), at(3.0), &EntityType::COW));
        let wide = |x| {
            BoundingBox::new(
                Vector3::new(x - 0.1, 64.0, -140.0),
                Vector3::new(x + 0.1, 65.0, 140.0),
            )
        };
        trident.get_entity().bounding_box.store(wide(1.5));
        cow.get_entity().bounding_box.store(wide(3.0));
        let registry: Registry = vec![arrow, cow.clone(), spectral, custom.clone(), trident];
        let all_ids = registry
            .iter()
            .map(|entity| entity.get_entity().entity_id)
            .collect::<Vec<_>>();
        world.entities.store(Arc::new(registry));
        let area = BoundingBox::new(from.add_raw(-0.2, -0.2, -0.2), to.add_raw(0.2, 0.2, 0.2));
        assert_eq!(ids(&world, &area), all_ids);
        let targets = || {
            world
                .projectile_targets_at_box(&area, true)
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>()
        };
        let cow_id = cow.get_entity().entity_id;
        let custom_id = custom.get_entity().entity_id;
        assert_eq!(targets(), [cow_id, custom_id]);
        let push_targets = || {
            world
                .push_targets_at_box(&area)
                .into_iter()
                .map(|entity| entity.get_entity().entity_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(push_targets(), [cow_id, custom_id]);

        let flying = shooter.get_entity();
        flying
            .tick_count
            .store(2, std::sync::atomic::Ordering::Relaxed);
        flying.velocity.store(to - from);
        let can_hit = |entity: &dyn EntityBase| entity.can_be_hit_by_projectile();
        let hits = get_many_entity_hit_result(flying, from, to, can_hit);
        assert_eq!(
            hits.iter()
                .map(|(entity, _)| entity.get_entity().entity_id)
                .collect::<Vec<_>>(),
            [cow_id, custom_id]
        );
        let nearest = get_entity_hit_result(flying, from, to, can_hit).ok_or("missing hit")?;
        assert_eq!(nearest.0.get_entity().entity_id, custom_id);

        custom.get_entity().set_pos(at(8.0));
        assert_eq!(targets(), [cow_id]);
        assert_eq!(push_targets(), [cow_id]);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn transferred_bounds_update_the_destination_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let source_folder = tempfile::tempdir()?;
        let destination_folder = tempfile::tempdir()?;
        let source = world(&source_folder);
        let destination = world(&destination_folder);
        let body = CowEntity::new(Entity::new(
            source.clone(),
            Vector3::new(1.0, 64.0, 0.0),
            &EntityType::COW,
        ));
        let area = BoundingBox::new(Vector3::new(0.0, 63.0, -1.0), Vector3::new(2.0, 66.0, 1.0));
        source.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&source, &area), [body.get_entity().entity_id]);
        source.entities.store(Arc::new(Vec::new()));
        body.get_entity().set_world(destination.clone());
        destination.entities.store(Arc::new(vec![body.clone()]));
        assert_eq!(ids(&destination, &area), [body.get_entity().entity_id]);
        body.get_entity().set_pos(Vector3::new(20.0, 64.0, 0.0));
        assert!(ids(&source, &area).is_empty());
        assert!(ids(&destination, &area).is_empty());
        assert_eq!(
            ids(&destination, &area.expand(20.0, 0.0, 0.0)),
            [body.get_entity().entity_id]
        );
        source.level.shutdown().await;
        destination.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sphere_queries_keep_endpoint_hits_deduplicate_and_follow_movement()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let center = Vector3::new(0.0, 64.0, 0.0);
        let cow = |pos| -> Arc<dyn EntityBase> {
            CowEntity::new(Entity::new(world.clone(), pos, &EntityType::COW))
        };
        let first = cow(center);
        let edge = cow(Vector3::new(-4.0, 64.0, 0.0));
        let corner = cow(Vector3::new(3.75, 64.0, 3.75));
        let giant = cow(Vector3::new(0.0, 65.0, 0.0));
        giant
            .get_entity()
            .bounding_box
            .store(BoundingBox::of_size(center, 64.0, 64.0, 64.0));
        let mut registry = vec![first.clone(), edge.clone(), corner.clone(), giant.clone()];
        registry.extend((0..128).map(|n| cow(Vector3::new(32.0 + f64::from(n), 64.0, 12.0))));
        world.entities.store(Arc::new(registry));
        let index = &world.entity_index;
        let registry = world.entities.load_full();
        let area = BoundingBox::of_size(center, 8.0, 8.0, 8.0);
        let _ = index.query(registry.clone(), area).count();
        assert!(index.position_slots(&registry, &area).is_some());
        for radius in [0.0, -4.0, 4.0, 4.5, 1_000_000.0, f64::INFINITY, f64::NAN] {
            let expected: Vec<_> = registry
                .iter()
                .filter(|e| {
                    e.get_entity().pos.load().squared_distance_to_vec(&center) <= radius * radius
                })
                .map(|e| e.get_entity().entity_id)
                .collect();
            let actual: Vec<_> = index
                .within_radius(&registry, center, radius)
                .map(|(e, _)| e.get_entity().entity_id)
                .collect();
            assert_eq!(actual, expected, "radius {radius}");
        }
        assert_eq!(world.get_nearby_entities(center, 4.0).len(), 3);
        let nearest = world.get_nearest_entity(center, 4.0, Some(&[&EntityType::COW]), |e| {
            !Arc::ptr_eq(e, &first)
        });
        assert!(nearest.is_some_and(|e| Arc::ptr_eq(&e, &giant)));
        assert!(
            world
                .get_closest_entity(center, 4.0, Some(&[&EntityType::FOX]))
                .is_none()
        );
        first.get_entity().set_pos(Vector3::new(45.0, 64.0, 0.0));
        assert_eq!(world.get_nearby_entities(center, 4.0).len(), 2);
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn candidates_filter_same_cell_non_intersecting_and_keep_registry_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::play_input_session;

        let folder = tempfile::tempdir()?;
        let (_server, world, player_a, client_a) = play_input_session(&folder).await;

        let same_cell_far = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(0.5, 64.0, 0.5),
            &EntityType::COW,
        ));
        let hit_first = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(3.2, 64.0, 3.2),
            &EntityType::COW,
        ));
        let hit_second = CowEntity::new(Entity::new(
            world.clone(),
            Vector3::new(3.5, 64.0, 3.5),
            &EntityType::COW,
        ));
        // Span multiple cells for hit_first so it appears in multiple buckets.
        let wide_box = BoundingBox::new(Vector3::new(2.8, 64.0, 2.8), Vector3::new(9.0, 65.0, 9.0));
        hit_first.get_entity().bounding_box.store(wide_box);

        let registry: Registry = vec![same_cell_far.clone(), hit_first.clone(), hit_second.clone()];
        world.entities.store(Arc::new(registry));

        let query_box =
            BoundingBox::new(Vector3::new(2.9, 64.0, 2.9), Vector3::new(4.1, 65.5, 4.1));
        assert_eq!(
            ids(&world, &query_box),
            [
                hit_first.get_entity().entity_id,
                hit_second.get_entity().entity_id
            ]
        );

        // Move same_cell_far inside the query box while still updating bounds dynamically.
        same_cell_far
            .get_entity()
            .set_pos(Vector3::new(3.4, 64.0, 3.4));
        assert_eq!(
            ids(&world, &query_box),
            [
                same_cell_far.get_entity().entity_id,
                hit_first.get_entity().entity_id,
                hit_second.get_entity().entity_id,
            ]
        );

        // Player index query in the same 8-block cell excludes non-intersecting player bounds.
        player_a.get_entity().set_pos(Vector3::new(0.5, 64.0, 0.5));
        assert!(world.get_players_at_box(&query_box).is_empty());
        player_a.get_entity().set_pos(Vector3::new(3.5, 64.0, 3.5));
        assert_eq!(
            world
                .get_players_at_box(&query_box)
                .iter()
                .map(|p| p.entity_id())
                .collect::<Vec<_>>(),
            [player_a.entity_id()]
        );

        drop(client_a);
        world.level.shutdown().await;
        Ok(())
    }
}

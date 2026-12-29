//! Explorer maps are rolled before the container transaction is committed.
//! Do not permanently charge a map ID or a structure reference for a vetoed
//! second half, a filtered output or a container with no free slots.
use super::{MAX_MAPS, MapData, MapManager, World, preview};
use crate::server::Server;
use sculith_data::{
    data_component_impl::{MapDecorationsImpl, MapIdImpl},
    item_stack::ItemStack,
    map_decoration::MapDecorationType,
    structures::{StructureKeys, StructureSet},
    tag::{self, RegistryKey},
};
use sculith_nbt::{compound::NbtCompound, tag::NbtTag};
use sculith_util::{loot_table::LootRegistryOptions, math::position::BlockPos};
use sculith_world::generation::generator::{
    VanillaGenerator, WorldGenerator,
    structure_finder::{find_structure_start_matching, structure_containing},
};
use std::sync::{Arc, PoisonError};
use uuid::Uuid;

const EXPLORED: &str = "sculith:explorer_map_starts";

// These limits apply to one loot context, including nested tables. Remember
// failed searches only here: another origin or a later table can see new starts.
const SEARCHES_PER_ROLL: usize = 16;

#[derive(Default)]
pub struct ExplorerSearches {
    started: usize,
    retry: bool,
    misses: Vec<(Vec<StructureKeys>, i32, bool)>,
}

impl ExplorerSearches {
    #[must_use]
    pub(crate) const fn needs_retry(&self) -> bool {
        self.retry
    }

    fn try_search<T>(
        &mut self,
        keys: Vec<StructureKeys>,
        radius: i32,
        skip_existing: bool,
        search: impl FnOnce(&[StructureKeys]) -> std::io::Result<Option<T>>,
    ) -> Option<T> {
        if self.retry
            || self.started >= SEARCHES_PER_ROLL
            || self
                .misses
                .iter()
                .any(|(k, r, s)| *k == keys && *r == radius && *s == skip_existing)
        {
            return None;
        }
        self.started += 1;
        match search(&keys) {
            Ok(None) => {
                self.misses.push((keys, radius, skip_existing));
                None
            }
            Ok(found) => found,
            Err(error) => {
                // A locked or unreadable region is not evidence of a missing
                // structure. The container must retain its deferred loot key.
                self.retry = true;
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    tracing::warn!(%error, "Cannot read explorer map destination");
                }
                None
            }
        }
    }
}

pub struct ExplorerRequest<'a> {
    pub destination: &'a LootRegistryOptions,
    pub decoration: &'a str,
    pub zoom: i8,
    pub search_radius: i32,
    pub skip_existing: bool,
}

fn destination_sets<'a>(
    noise: &VanillaGenerator,
    keys: &'a [StructureKeys],
) -> Vec<(&'static StructureSet, &'a [StructureKeys])> {
    StructureSet::ALL
        .iter()
        .enumerate()
        .filter(|(index, set)| {
            set.structures.iter().any(|entry| {
                keys.contains(&entry.structure)
                    && noise.can_locate_structure(*index, entry.structure)
            })
        })
        .map(|(_, set)| (set, keys))
        .collect()
}

fn structure_keys(destination: &LootRegistryOptions) -> Vec<StructureKeys> {
    let resolve =
        |name: &str| StructureKeys::from_name(name.strip_prefix("minecraft:").unwrap_or(name));
    match destination {
        LootRegistryOptions::Tag(tag) => {
            let full = if tag.contains(':') {
                std::borrow::Cow::Borrowed(tag.as_ref())
            } else {
                std::borrow::Cow::Owned(format!("minecraft:{tag}"))
            };
            tag::get_tag_values(RegistryKey::WorldgenStructure, &full)
                .unwrap_or_default()
                .iter()
                .filter_map(|name| resolve(name))
                .collect()
        }
        LootRegistryOptions::Names(names) => names.iter().filter_map(|s| resolve(s)).collect(),
        LootRegistryOptions::All => StructureKeys::all_names()
            .iter()
            .filter_map(|name| resolve(name))
            .collect(),
    }
}

struct Target {
    world: Arc<World>,
    name: (Uuid, String),
}

impl Target {
    fn new(world: &Arc<World>, key: StructureKeys, pos: BlockPos) -> Self {
        let start = format!("{}:{}:{}", key.to_name(), pos.0.x >> 4, pos.0.z >> 4);
        Self {
            world: world.clone(),
            name: (world.uuid, start),
        }
    }

    fn history_available(world: &World) -> bool {
        if world.custom_data_file.read_failed() {
            return false;
        }
        let saved = world
            .custom_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        matches!(saved.get(EXPLORED), None | Some(NbtTag::Compound(_)))
    }

    fn visited(&self) -> bool {
        let saved = self
            .world
            .custom_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match saved.child_tags.get(EXPLORED) {
            None => false,
            Some(NbtTag::Compound(starts)) => starts.child_tags.contains_key(self.name.1.as_str()),
            Some(_) => true,
        }
    }

    fn record(&self) {
        let mut saved = self
            .world
            .custom_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let NbtTag::Compound(starts) = saved
            .child_tags
            .entry(EXPLORED.into())
            .or_insert_with(|| NbtTag::Compound(NbtCompound::new()))
        {
            starts.put_bool(&self.name.1, true);
        }
    }
}

impl MapManager {
    fn has_room(&self) -> bool {
        let ids = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        self.maps.len() + ids.len() < MAX_MAPS
    }

    // Do not hold the reservation lock while the generator samples terrain.
    fn available(&self, target: &Target) -> bool {
        let reserved = self
            .explorer_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        !reserved.contains_key(&target.name) && !target.visited()
    }

    fn claim(&self, target: &Target, source: Option<&Target>) -> bool {
        let mut reserved = self
            .explorer_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if target.visited() || reserved.contains_key(&target.name) {
            return false;
        }
        reserved.insert(target.name.clone(), 1);
        // Two pending halves of one chest may share their origin. Keep it
        // reserved until both resolve, even if only the second pays out.
        if let Some(source) = source {
            *reserved.entry(source.name.clone()).or_default() += 1;
        }
        true
    }

    fn release(&self, target: &Target) {
        let mut reserved = self
            .explorer_targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = reserved.get_mut(&target.name) {
            *count -= 1;
            if *count == 0 {
                reserved.remove(&target.name);
            }
        }
    }
}

pub struct PendingExplorer {
    server: Arc<Server>,
    id: i32,
    data: Option<MapData>,
    destination: Option<Target>,
    source: Option<Target>,
    marker: MapDecorationsImpl,
}

impl PendingExplorer {
    pub fn prepare(
        searches: &mut ExplorerSearches,
        world: &World,
        origin: BlockPos,
        request: &ExplorerRequest<'_>,
    ) -> Option<Self> {
        let server = world.server.upgrade()?;
        if searches.retry || searches.started >= SEARCHES_PER_ROLL || !server.map_manager.has_room()
        {
            return None;
        }
        let world = world.weak_self()?.upgrade()?;
        let kind = MapDecorationType::from_name(
            request
                .decoration
                .strip_prefix("minecraft:")
                .unwrap_or(request.decoration),
        )?;
        let keys = structure_keys(request.destination);
        if keys.is_empty()
            || !(0..=4).contains(&request.zoom)
            || !(0..=100).contains(&request.search_radius)
        {
            return None;
        }
        searches.try_search(keys, request.search_radius, request.skip_existing, |keys| {
            Self::generate(&server, &world, origin, request, keys, kind)
        })
    }

    fn generate(
        server: &Arc<Server>,
        world: &Arc<World>,
        origin: BlockPos,
        request: &ExplorerRequest<'_>,
        keys: &[StructureKeys],
        kind: &'static MapDecorationType,
    ) -> std::io::Result<Option<Self>> {
        let generate = || {
            let generator = world.level.world_gen();
            let WorldGenerator::Noise(noise) = generator.as_ref() else {
                return Ok(None);
            };
            let sets = destination_sets(noise, keys);
            if sets.is_empty() {
                return Ok(None);
            }
            if request.skip_existing && !Target::history_available(world) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Explorer map history is unreadable",
                ));
            }
            let maps = &server.map_manager;
            let source = if request.skip_existing {
                structure_containing(noise, origin, keys)
                    .map(|(pos, key)| Target::new(world, key, pos))
            } else {
                None
            };
            // Two players may open independent containers with overlapping
            // pools. Recheck after searching without serializing the search.
            for _ in 0..4 {
                let mut failure = None;
                let found = find_structure_start_matching(
                    origin,
                    &sets,
                    request.search_radius,
                    &generator,
                    |pos, key, _| {
                        if request.skip_existing {
                            let target = Target::new(world, key, *pos);
                            if source.as_ref().is_some_and(|s| s.name == target.name)
                                || !maps.available(&target)
                            {
                                return Some(false);
                            }
                        }
                        // No map or chunk lock may cross a cold Anvil read.
                        match world.level.explorer_structure_available(
                            pos.chunk_position(),
                            key,
                            request.skip_existing,
                        ) {
                            Ok(available) => Some(available),
                            Err(error) => {
                                failure = Some(error);
                                None
                            }
                        }
                    },
                );
                if let Some(error) = failure {
                    if error.kind() != std::io::ErrorKind::WouldBlock {
                        return Err(error);
                    }
                    std::thread::yield_now();
                    continue;
                }
                let Some((pos, key)) = found else {
                    return Ok(None);
                };
                let target = request.skip_existing.then(|| Target::new(world, key, pos));
                if target
                    .as_ref()
                    .is_some_and(|start| !maps.claim(start, source.as_ref()))
                {
                    continue;
                }
                let Some(id) = server.provisional_map_id() else {
                    for start in target.iter().chain(&source) {
                        maps.release(start);
                    }
                    return Ok(None);
                };
                let mut data =
                    MapData::explorer(world, pos.0.x, pos.0.z, request.zoom, kind.id as i32);
                preview::render_explorer_preview(&generator, &mut data);
                return Ok(Some(Self {
                    server: server.clone(),
                    id,
                    data: Some(data),
                    destination: target,
                    source,
                    marker: MapDecorationsImpl::target(kind, pos.0.x, pos.0.z),
                }));
            }
            Err(std::io::ErrorKind::WouldBlock.into())
        };
        let compute = || server.compute_pool.install(generate);
        if rayon::current_thread_index().is_none()
            && tokio::runtime::Handle::try_current().is_ok_and(|handle| {
                handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            })
        {
            tokio::task::block_in_place(compute)
        } else {
            compute()
        }
    }

    pub fn attach(&self, item: &mut ItemStack) {
        item.set_data_component(MapIdImpl { id: self.id });
        item.set_data_component(self.marker.clone());
    }

    pub fn publish_for(maps: &mut [Self], item: &ItemStack) {
        if maps.is_empty() {
            return;
        }
        let Some(id) = item.get_data_component::<MapIdImpl>() else {
            return;
        };
        if let Some(map) = maps.iter_mut().find(|map| map.id == id.id)
            && let Some(data) = map.data.take()
        {
            if !map.server.map_manager.publish_explorer(map.id, data) {
                tracing::error!(id = map.id, "Explorer map reservation was lost");
                return;
            }
            map.server.commit_explorer_id(map.id);
            for target in map.destination.iter().chain(&map.source) {
                target.record();
            }
        }
    }
}

impl Drop for PendingExplorer {
    fn drop(&mut self) {
        let maps = &self.server.map_manager;
        if self.data.is_some() {
            maps.reserved
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.id);
        }
        for target in self.destination.iter().chain(&self.source) {
            maps.release(target);
        }
    }
}

#[cfg(test)]
mod tests;

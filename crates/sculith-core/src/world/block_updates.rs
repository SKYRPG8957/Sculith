use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, atomic::Ordering::Relaxed},
};

use crate::net::java::JavaByVersion;
use bytes::Bytes;
use sculith_data::{BlockState, BlockStateId};
use sculith_protocol::{
    bedrock::client::{CUpdateBlock, CUpdateSubChunkBlocks, SubChunkBlockChange},
    java::client::play::{CBlockUpdate, CMultiBlockUpdate},
};
use sculith_util::math::{
    position::{BlockPos, chunk_section_from_pos},
    vector2::Vector2,
    vector3::Vector3,
};
use sculith_util::version::JavaMinecraftVersion;
use sculith_world::chunk::palette::bedrock_water_state;

use crate::{
    entity::player::Player,
    net::{ClientPlatform, PacketObserverHint, bedrock::BedrockClient, java::JavaClient},
    plugin::server::packet::PacketSentEvent,
};

use super::World;

#[derive(Clone, Copy)]
pub(super) enum Layer {
    Blocks,
    Water,
}

type BlockStates = HashMap<BlockPos, BlockStateId>;
type BlockChanges = Vec<(BlockPos, BlockStateId)>;
type SectionUpdates = HashMap<Vector3<i32>, BlockChanges>;
type WorldSectionUpdates = HashMap<(Vector3<i32>, SentViewers), BlockChanges>;

const REGIONAL_UPDATE_LIMIT: usize = 128;
const MIN_SECTION_CHANGES: usize = 16;

#[derive(Default)]
pub(super) struct BlockUpdates {
    pending: Mutex<PendingBlockUpdates>,
    // World and region batches must enter each connection's FIFO in order.
    // Packet hooks may reenter a world flush, so a busy publisher leaves work queued.
    publisher: Mutex<()>,
}

#[derive(Default)]
struct PendingBlockUpdates {
    world: BlockStates,
    regional: HashMap<BlockPos, RegionalBlockUpdate>,
    navigation: HashMap<BlockPos, u64>,
}

struct RegionalBlockUpdate {
    state: BlockStateId,
    sent: SentViewers,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct SentViewers(Option<Arc<[(i32, u32)]>>);

impl SentViewers {
    fn new(mut viewers: Vec<(i32, u32)>) -> Self {
        if viewers.is_empty() {
            return Self::default();
        }
        viewers.sort_unstable();
        Self(Some(viewers.into()))
    }

    pub(super) fn contains(&self, player: &Player) -> bool {
        self.0.as_ref().is_some_and(|viewers| {
            viewers
                .binary_search(&(player.entity_id(), player.chunk_send_epoch.load(Relaxed)))
                .is_ok()
        })
    }
}

fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
    }
}

impl BlockUpdates {
    pub(super) fn queue_world(&self, changes: impl IntoIterator<Item = (BlockPos, BlockStateId)>) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .world
            .extend(changes);
    }

    fn queue_regional(&self, changes: impl IntoIterator<Item = (BlockPos, BlockStateId)>) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .regional
            .extend(changes.into_iter().map(|(pos, state)| {
                (
                    pos,
                    RegionalBlockUpdate {
                        state,
                        sent: SentViewers::default(),
                    },
                )
            }));
    }

    fn defer_regional(&self, changes: BlockChanges, sent: &SentViewers) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        for (pos, state) in changes {
            pending
                .regional
                .entry(pos)
                .or_insert_with(|| RegionalBlockUpdate {
                    state,
                    sent: sent.clone(),
                });
        }
    }

    fn queue_regional_edits(
        &self,
        changes: impl IntoIterator<Item = (BlockPos, BlockStateId, Option<u64>)>,
    ) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        for (pos, state, sequence) in changes {
            pending.regional.insert(
                pos,
                RegionalBlockUpdate {
                    state,
                    sent: SentViewers::default(),
                },
            );
            if let Some(sequence) = sequence {
                let last = pending.navigation.entry(pos).or_default();
                *last = (*last).max(sequence);
            }
        }
    }

    fn take_navigation_changes(&self) -> Vec<(BlockPos, u64)> {
        let changes = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut pending.navigation)
        };
        let mut changes: Vec<_> = changes.into_iter().collect();
        changes.sort_unstable_by_key(|(_, sequence)| *sequence);
        changes
    }

    pub(super) fn try_publish(&self) -> Option<MutexGuard<'_, ()>> {
        try_lock(&self.publisher)
    }

    pub(super) fn take_world_sections(
        &self,
        current_state: impl Fn(&BlockPos) -> Option<BlockStateId>,
    ) -> WorldSectionUpdates {
        let (world, regional) = {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            (
                std::mem::take(&mut pending.world),
                std::mem::take(&mut pending.regional),
            )
        };
        let mut sections = WorldSectionUpdates::new();
        let remaining = regional.into_iter().filter_map(|(pos, update)| {
            (!world.contains_key(&pos)).then_some((pos, update.state, update.sent))
        });
        let ordinary = world
            .iter()
            .map(|(&pos, &state)| (pos, state, SentViewers::default()));
        for (pos, state, mut sent) in remaining.chain(ordinary) {
            let current = current_state(&pos).unwrap_or(state);
            if current != state {
                sent = SentViewers::default();
            }
            sections
                .entry((chunk_section_from_pos(&pos), sent))
                .or_default()
                .push((pos, current));
        }
        sections
    }
}

fn group_by_section(changes: impl IntoIterator<Item = (BlockPos, BlockStateId)>) -> SectionUpdates {
    let mut sections = SectionUpdates::new();
    for (pos, state) in changes {
        sections
            .entry(chunk_section_from_pos(&pos))
            .or_default()
            .push((pos, state));
    }
    sections
}

impl World {
    pub(crate) fn queue_regional_block_updates(
        &self,
        changes: impl IntoIterator<Item = (BlockPos, BlockStateId)>,
    ) {
        self.block_updates.queue_regional(changes);
    }

    pub(crate) fn queue_regional_edit_update(
        &self,
        pos: BlockPos,
        previous: BlockStateId,
        state: BlockStateId,
    ) {
        self.queue_regional_edit_updates((pos, previous, state), None);
    }

    pub(super) fn queue_regional_edit_updates(
        &self,
        primary: (BlockPos, BlockStateId, BlockStateId),
        companion: Option<(BlockPos, BlockStateId, BlockStateId)>,
    ) {
        let prepare = |(pos, previous, state)| {
            (
                pos,
                state,
                self.navigation_change_sequence_for(&pos, previous, state),
            )
        };
        let primary = prepare(primary);
        let companion = companion.map(prepare);
        self.block_updates
            .queue_regional_edits(std::iter::once(primary).chain(companion));
    }

    pub(super) fn flush_regional_navigation_updates(&self) {
        for (position, sequence) in self.block_updates.take_navigation_changes() {
            self.notify_navigation_block_changed(&position, sequence);
        }
    }

    pub(super) fn regional_navigation_changes(
        &self,
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Vec<(BlockPos, u64)> {
        let Some(pending) = try_lock(&self.block_updates.pending) else {
            return Vec::new();
        };
        pending
            .navigation
            .iter()
            .take(REGIONAL_UPDATE_LIMIT)
            .filter_map(|(&position, &sequence)| {
                owns(position.chunk_position()).then_some((position, sequence))
            })
            .collect()
    }

    pub(super) fn flush_regional_block_updates(&self, owns: &impl Fn(Vector2<i32>) -> bool) {
        let Some(mut pending) = try_lock(&self.block_updates.pending) else {
            return;
        };
        if pending.regional.is_empty()
            || self
                .server
                .upgrade()
                .is_none_or(|server| server.plugin_manager.has_handlers::<PacketSentEvent>())
        {
            return;
        }
        let Some(_publishing) = self.block_updates.try_publish() else {
            return;
        };
        let PendingBlockUpdates {
            world, regional, ..
        } = &mut *pending;
        let changes = group_by_section(
            regional
                .extract_if(|pos, update| {
                    update.sent.0.is_none()
                        && owns(pos.chunk_position())
                        && !world.contains_key(pos)
                })
                .take(REGIONAL_UPDATE_LIMIT)
                .map(|(pos, update)| (pos, update.state)),
        );
        drop(pending);

        for (section, updates) in changes {
            let chunk = Vector2::new(section.x, section.z);
            if let Some(remaining) = self.publish_regional_section(chunk, &updates, owns) {
                self.block_updates.defer_regional(updates, &remaining);
            }
        }
    }

    /// Share only the raw frames. Translation, packet events, and cancellation
    /// remain per connection, in the same order as individual block updates.
    pub(super) fn publish_bedrock_layer<'a>(
        &self,
        updates: &[(BlockPos, BlockStateId)],
        clients: impl Iterator<Item = &'a Arc<BedrockClient>>,
        layer: Layer,
    ) {
        let mut clients = clients.peekable();
        let Some(first) = clients.peek() else { return };
        let mut frames = Vec::with_capacity(updates.len());
        for &(pos, state) in updates {
            let packet = match layer {
                Layer::Blocks => CUpdateBlock::new(pos, BlockState::to_be_network_id(state)),
                Layer::Water => CUpdateBlock::with_layer(
                    pos,
                    BlockState::to_be_network_id(bedrock_water_state(state)),
                    1,
                ),
            };
            if let Ok(data) = first.serialize_packet(&packet) {
                frames.push(data);
            }
            if matches!(layer, Layer::Blocks)
                && let Some(data) = self.bedrock_block_entity_data(state, pos)
                && let Ok(data) = first.serialize_packet(&super::CBlockActorData::new(pos, data))
            {
                frames.push(data);
            }
        }
        for client in clients {
            for frame in &frames {
                client.try_enqueue_packet(frame.clone());
            }
        }
    }

    /// Return true only if the caller can skip both individual block layers.
    /// Observers must still see each `UpdateBlock` and any adjacent actor data.
    pub(super) fn try_publish_bedrock_section<'a>(
        &self,
        updates: &[(BlockPos, BlockStateId)],
        clients: impl Iterator<Item = &'a Arc<BedrockClient>>,
    ) -> bool {
        let mut clients = clients.peekable();
        if clients.peek().is_none() {
            return true;
        }
        if updates.len() < MIN_SECTION_CHANGES
            || updates
                .iter()
                .any(|(_, state)| state.to_state().block_entity_type != u16::MAX)
        {
            return false;
        }
        let observers = PacketObserverHint::capture(&self.server);
        let mut viewers = Vec::new();
        let mut layouts = [Vec::new(), Vec::new()];
        // Finish encoding before the first enqueue. Falling back after sending
        // part of a section would duplicate updates for some recipients.
        for client in clients {
            if !client.can_share_broadcast(observers.as_ref()) {
                return false;
            }
            let legacy = !client.uses_26_70_layout();
            let layout = usize::from(legacy);
            if layouts[layout].is_empty() {
                let Some(packets) = encode_section(updates, legacy) else {
                    return false;
                };
                layouts[layout] = packets;
            }
            viewers.push((client, layout));
        }
        for (client, layout) in viewers {
            for bytes in &layouts[layout] {
                if !client.try_enqueue_packet_data_unobserved(bytes.clone()) {
                    break;
                }
            }
        }
        true
    }

    /// Returns the viewers already served if the world still owes this section to anyone.
    fn publish_regional_section(
        &self,
        chunk: Vector2<i32>,
        updates: &[(BlockPos, BlockStateId)],
        owns: &impl Fn(Vector2<i32>) -> bool,
    ) -> Option<SentViewers> {
        // Only the commit's plain block states can use this path. The world
        // publisher reconciles intervening writes and sends block-actor data.
        if updates.iter().any(|&(pos, state)| {
            state.to_state().block_entity_type != u16::MAX
                || self.level.try_read_block_state(pos) != Some(state)
        }) {
            return Some(SentViewers::default());
        }
        let players = self.players.load();
        let mut remaining = false;
        let mut sent = Vec::new();
        let mut java = JavaByVersion::<Option<_>>::default();
        let mut bedrock = [None, None];
        for player in players.iter() {
            if !player
                .watched_section
                .load()
                .is_within_distance(chunk.x, chunk.y)
                || player.client.closed()
            {
                continue;
            }
            let Some(sender) = try_lock(&player.chunk_sender) else {
                remaining = true;
                continue;
            };
            // The sender guard orders these packets before a chunk reset or world change.
            if !player.can_tick_in(self)
                || !player
                    .watched_section
                    .load()
                    .is_within_distance(chunk.x, chunk.y)
            {
                continue;
            }
            if !sender.is_chunk_ready(&chunk) || sender.pending_chunks.contains(&chunk) {
                remaining = true;
                continue;
            }
            if !owns(chunk) {
                remaining = true;
                break;
            }
            let recipient = (player.entity_id(), player.chunk_send_epoch.load(Relaxed));
            match player.client.as_ref() {
                ClientPlatform::Java(client) if client.version.load().is_native() => {
                    let version = client.version.load();
                    let Ok(bytes) = java
                        .get_mut(version)
                        .get_or_insert_with(|| encode_java_updates(updates, version))
                    else {
                        remaining = true;
                        continue;
                    };
                    if client.try_enqueue_packet_data_unobserved(bytes.clone()) {
                        client.flush_channel();
                        sent.push(recipient);
                    }
                }
                ClientPlatform::Bedrock(client) if client.is_current_protocol() => {
                    let legacy = !client.uses_26_70_layout();
                    let Some(packets) = bedrock[usize::from(legacy)]
                        .get_or_insert_with(|| encode_bedrock_updates(updates, legacy))
                    else {
                        remaining = true;
                        continue;
                    };
                    if packets
                        .iter()
                        .all(|bytes| client.try_enqueue_packet_data_unobserved(bytes.clone()))
                    {
                        sent.push(recipient);
                    }
                }
                _ => remaining = true,
            }
        }
        remaining.then(|| SentViewers::new(sent))
    }
}

fn encode_java_updates(
    updates: &[(BlockPos, BlockStateId)],
    version: JavaMinecraftVersion,
) -> Result<Bytes, sculith_protocol::ser::WritingError> {
    if let [(pos, state)] = updates {
        let packet = CBlockUpdate::new(*pos, i32::from(state.as_u16()).into());
        JavaClient::serialize_packet_for_version(&packet, version)
    } else {
        JavaClient::serialize_packet_for_version(&CMultiBlockUpdate::new(updates), version)
    }
}

fn encode_section(updates: &[(BlockPos, BlockStateId)], legacy: bool) -> Option<Vec<Bytes>> {
    let hash = |state| {
        let id = BlockState::to_be_network_id(state);
        if legacy {
            BlockState::legacy_bedrock_network_id(id)
        } else {
            id
        }
    };
    let parts = updates.chunks(CUpdateSubChunkBlocks::MAX_CHANGES);
    let mut packets = Vec::with_capacity(parts.len());
    let mut changes = Vec::with_capacity(updates.len().min(CUpdateSubChunkBlocks::MAX_CHANGES));
    for part in parts {
        changes.clear();
        changes.extend(part.iter().map(|&(position, state)| SubChunkBlockChange {
            position,
            primary: hash(state),
            water: hash(bedrock_water_state(state)),
        }));
        let mut bytes = Vec::with_capacity(24 * changes.len() + 20);
        let packet = CUpdateSubChunkBlocks { changes: &changes };
        BedrockClient::write_raw_packet(&packet, &mut bytes).ok()?;
        packets.push(bytes.into());
    }
    Some(packets)
}

fn encode_bedrock_updates(
    updates: &[(BlockPos, BlockStateId)],
    legacy: bool,
) -> Option<Vec<Bytes>> {
    if updates.len() >= MIN_SECTION_CHANGES {
        return encode_section(updates, legacy);
    }
    let mut packets = Vec::with_capacity(updates.len() * 2);
    for &(pos, state) in updates {
        for (layer, state) in [(0, state), (1, bedrock_water_state(state))] {
            let mut encoded = Vec::new();
            let packet = CUpdateBlock::with_layer(pos, BlockState::to_be_network_id(state), layer);
            BedrockClient::write_raw_packet(&packet, &mut encoded).ok()?;
            packets.push(encoded.into());
        }
    }
    Some(packets)
}

#[cfg(test)]
mod section_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_data::Block;

    #[test]
    fn retry_keeps_newer_regional_updates_and_the_world_can_drain_both_queues() {
        let queue = BlockUpdates::default();
        let first = BlockPos::new(1, 64, 1);
        let second = BlockPos::new(4, 64, 1);
        let stone = Block::STONE.default_state.id;
        let gold = Block::GOLD_BLOCK.default_state.id;
        let air = BlockStateId::AIR;
        queue.queue_regional([(first, gold), (second, stone)]);
        let earlier = SentViewers::new(vec![(6, 0)]);
        queue.defer_regional(vec![(first, stone)], &earlier);
        queue.queue_world([(second, air)]);
        let publisher = queue.try_publish().unwrap();
        assert!(queue.try_publish().is_none());
        drop(publisher);
        let mut pending = queue.take_world_sections(|_| None);
        let key = (chunk_section_from_pos(&first), SentViewers::default());
        assert_eq!(
            pending.remove(&key),
            Some(vec![(first, gold), (second, air)])
        );
        assert!(pending.is_empty());
        assert!(queue.take_world_sections(|_| None).is_empty());
    }

    #[test]
    fn a_world_replacement_reaches_viewers_who_got_the_regional_state() {
        let queue = BlockUpdates::default();
        let first = BlockPos::new(1, 64, 1);
        let second = BlockPos::new(4, 64, 1);
        let replaced = BlockPos::new(6, 64, 1);
        let stone = Block::STONE.default_state.id;
        let gold = Block::GOLD_BLOCK.default_state.id;
        let sent = SentViewers::new(vec![(6, 0), (4, 2)]);
        queue.defer_regional(
            vec![(first, stone), (second, stone), (replaced, stone)],
            &sent,
        );
        queue.queue_world([(replaced, stone)]);
        let sections = queue.take_world_sections(|position| (*position == second).then_some(gold));
        let section = chunk_section_from_pos(&first);
        assert_eq!(sections[&(section, sent)], vec![(first, stone)]);
        assert_eq!(
            sections[&(section, SentViewers::default())],
            vec![(second, gold), (replaced, stone)]
        );
    }

    #[test]
    fn regional_navigation_changes_survive_packet_delivery_and_keep_newer_sequences() {
        let queue = BlockUpdates::default();
        let first = BlockPos::new(1, 64, 1);
        let second = BlockPos::new(4, 64, 1);
        let glass = Block::GLASS.default_state.id;
        let air = BlockStateId::AIR;
        queue.queue_regional_edits([(first, glass, Some(10)), (second, glass, Some(11))]);
        queue.queue_regional_edits([(first, air, Some(12))]);
        queue.queue_regional_edits([(first, air, None)]);
        queue.queue_world([(second, air)]);
        let sections = queue.take_world_sections(|_| None);
        assert_eq!(sections.values().map(Vec::len).sum::<usize>(), 2);
        assert_eq!(queue.take_navigation_changes(), [(second, 11), (first, 12)]);
        assert!(queue.take_navigation_changes().is_empty());
    }
}

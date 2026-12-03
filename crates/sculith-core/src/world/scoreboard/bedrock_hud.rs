//! The score rows and slots published on each Bedrock connection.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
};

use rustc_hash::FxHashMap;
use sculith_data::scoreboard::ScoreboardDisplaySlot;
use sculith_protocol::{
    BClientPacket,
    bedrock::client::{
        remove_objective::CRemoveObjective,
        set_actor_data::{
            CSetActorData, MetadataValue, PropertySyncData, SyncedActorDataList, entity_data_key,
        },
        set_display_objective::CSetDisplayObjective,
        set_score::{CSetScore, ScoreEntry},
    },
    codec::{var_int::VarInt, var_ulong::VarULong},
};
use sculith_util::translation::Locale;
use uuid::Uuid;

use super::{BedrockDisplaySlot, BedrockScoreboard, BedrockSortOrder, Scoreboard};
use crate::{
    entity::player::{CustomScoreboard, Player},
    net::bedrock::{BedrockClient, DeferredPlayPacket},
    world::World,
};

const SLOTS: [(BedrockDisplaySlot, ScoreboardDisplaySlot); 3] = [
    (BedrockDisplaySlot::PlayerList, ScoreboardDisplaySlot::List),
    (BedrockDisplaySlot::Sidebar, ScoreboardDisplaySlot::Sidebar),
    (
        BedrockDisplaySlot::BelowName,
        ScoreboardDisplaySlot::BelowName,
    ),
];
const BELOW_NAME: usize = 2;

#[derive(Clone, Copy)]
pub(super) enum Change<'a> {
    Bindings,
    Score { objective: &'a str, holder: &'a str },
    ResetHolder(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    World(Uuid),
    Personal,
}

#[derive(Clone, Copy)]
enum Board<'a> {
    Shared(&'a Scoreboard),
    Personal(&'a BedrockScoreboard),
}

impl Board<'_> {
    fn binding(self, index: usize) -> Option<Binding> {
        let (bedrock_slot, shared_slot) = SLOTS[index];
        match self {
            Self::Shared(board) => {
                let objective = board.get_objective(board.get_display_objective(shared_slot)?)?;
                Some(Binding {
                    name: objective.name.clone(),
                    title: objective.display_name.0.to_bedrock_legacy(Locale::EnUs),
                    sort: VarInt(1),
                })
            }
            Self::Personal(board) => {
                let objective = board
                    .objectives
                    .get(board.display_slots.get(&bedrock_slot)?)?;
                Some(Binding {
                    name: objective.name.clone(),
                    title: objective.display_name.clone(),
                    sort: VarInt(i32::from(
                        objective.sort_order == BedrockSortOrder::Descending,
                    )),
                })
            }
        }
    }

    fn for_each_score(self, objective: &str, mut visit: impl FnMut(&str, i32)) {
        match self {
            Self::Shared(board) => {
                if let Some(scores) = board.get_scores_for_objective(objective) {
                    for (holder, row) in scores {
                        visit(holder, row.value.0);
                    }
                }
            }
            Self::Personal(board) => {
                for ((holder, name), value) in &board.scores {
                    if name == objective {
                        visit(holder, *value);
                    }
                }
            }
        }
    }

    fn score(self, objective: &str, holder: &str) -> Option<i32> {
        match self {
            Self::Shared(board) => board.get_score_value(holder, objective),
            Self::Personal(board) => board
                .scores
                .get(&(holder.to_owned(), objective.to_owned()))
                .copied(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Binding {
    name: String,
    title: String,
    sort: VarInt,
}

struct Holder {
    id: i64,
    slots: u8,
    actor: Option<i32>,
}

#[derive(Clone, Copy)]
enum Publication {
    ActiveView,
    Cleanup,
}

struct PendingPacket {
    publication: Option<u64>,
    frame: DeferredPlayPacket,
}

#[derive(Default)]
struct HudDelivery {
    generation: u64,
    pending: VecDeque<PendingPacket>,
    running: bool,
}

impl HudDelivery {
    fn advance_view(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        // A cleanup may refer to a row that was sent before this view advanced.
        self.pending.retain(|packet| packet.publication.is_none());
    }

    fn is_current(&self, publication: Option<u64>) -> bool {
        publication.is_none_or(|generation| generation == self.generation)
    }

    fn needs_deferred_send(&self, client: &BedrockClient) -> bool {
        self.running
            || !self.pending.is_empty()
            || !client.is_current_protocol()
            || client.observes_play_packets()
    }

    fn send(
        &mut self,
        client: &BedrockClient,
        packet: &impl BClientPacket,
        publication: Publication,
    ) -> bool {
        let data = match client.serialize_packet(packet) {
            Ok(data) => data,
            Err(err) => {
                tracing::warn!(%err, "Could not encode Bedrock scoreboard packet");
                return false;
            }
        };
        if !self.needs_deferred_send(client) {
            return client.queue_translated_packet(data, Vec::new());
        }
        let Some(frame) = client.reserve_deferred_play_packet(data) else {
            return false;
        };
        let publication = match publication {
            Publication::ActiveView => Some(self.generation),
            Publication::Cleanup => None,
        };
        self.pending.push_back(PendingPacket { publication, frame });
        true
    }

    fn start(&mut self, client: &Arc<BedrockClient>) {
        if self.running || self.pending.is_empty() {
            return;
        }
        self.running = true;
        if !client.start_scoreboard_delivery() {
            self.pending.clear();
            self.running = false;
        }
    }
}

pub fn start_delivery(client: &Arc<BedrockClient>) -> bool {
    client.spawn_task(deliver(client.clone())).is_some()
}

async fn deliver(client: Arc<BedrockClient>) {
    let Some(state) = client.scoreboard_hud().get() else {
        return;
    };
    while !client.is_closed() {
        let packet = {
            let mut view = state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(packet) = view.delivery.pending.pop_front() else {
                view.delivery.running = false;
                return;
            };
            packet
        };
        // Plugins can acquire the scoreboard and await an ordinary wire send.
        let translated = tokio::select! {
            biased;
            () = client.await_close_interrupt() => break,
            translated = client.translate_outgoing_async(packet.frame.data.clone(), true) => translated,
        };
        let view = state.lock().unwrap_or_else(PoisonError::into_inner);
        let publication = packet.publication;
        drop(packet);
        // Retire and commit use the same gate so an old callback cannot publish
        // either its packet or its extras after the view changes.
        if view.delivery.is_current(publication) {
            client.queue_play_translation(translated);
        }
    }
    let mut view = state.lock().unwrap_or_else(PoisonError::into_inner);
    view.delivery.pending.clear();
    view.delivery.running = false;
}

#[derive(Default)]
pub struct Hud {
    source: Option<Source>,
    retired_world: Option<Uuid>,
    slots: [Option<Binding>; SLOTS.len()],
    holders: FxHashMap<String, Holder>,
    nameplates: FxHashMap<i32, String>,
    last_id: i64,
    delivery: HudDelivery,
}

impl Hud {
    fn mount(&mut self, client: &BedrockClient, world: &World, source: Source, board: Board<'_>) {
        self.delivery.advance_view();
        if !self.clear(client) {
            return;
        }
        self.source = Some(source);
        client.set_personal_scoreboard_hud(source == Source::Personal);
        self.retired_world = None;
        self.sync_bindings(client, world, board);
    }

    fn clear(&mut self, client: &BedrockClient) -> bool {
        self.source = None;
        client.set_personal_scoreboard_hud(false);
        if !self.clear_nameplates(client) {
            return false;
        }
        while let Some(binding) = self.slots.iter().flatten().next() {
            let objective = binding.name.clone();
            if !self.delivery.remove_objective(client, &objective) {
                return false;
            }
            let matching = self.objective_slots(&objective);
            for (index, slot) in self.slots.iter_mut().enumerate() {
                if matching & slot_bit(index) != 0 {
                    *slot = None;
                }
            }
            self.forget_rows(matching);
        }
        true
    }

    fn apply(
        &mut self,
        client: &BedrockClient,
        world: &World,
        board: Board<'_>,
        change: Change<'_>,
    ) {
        match change {
            Change::Bindings => self.sync_bindings(client, world, board),
            Change::Score { objective, holder } => {
                let slots = self.objective_slots(objective);
                if slots != 0 {
                    let actor = actor_id(world, holder);
                    if let Some(value) = board.score(objective, holder) {
                        self.write_score(client, objective, holder, value, actor, slots);
                        if slots & slot_bit(BELOW_NAME) != 0
                            && let Some(actor) = actor
                        {
                            self.set_nameplate(client, actor, Some(value));
                        }
                    } else {
                        self.remove_score(client, objective, holder, slots);
                        if slots & slot_bit(BELOW_NAME) != 0
                            && let Some(actor) = actor
                        {
                            self.set_nameplate(client, actor, None);
                        }
                    }
                }
            }
            Change::ResetHolder(holder) => {
                for objective in self.objectives().into_iter().flatten() {
                    let slots = self.objective_slots(&objective);
                    self.remove_score(client, &objective, holder, slots);
                }
                if let Some(actor) = actor_id(world, holder) {
                    self.set_nameplate(client, actor, None);
                }
            }
        }
    }

    fn refresh_holder(
        &mut self,
        client: &BedrockClient,
        board: Board<'_>,
        holder: &str,
        actor: Option<i32>,
    ) {
        let objectives = self.objectives();
        if let Some(row) = self.holders.get(holder)
            && row.actor != actor
        {
            let id = row.id;
            if let Some(old_actor) = row.actor {
                self.set_nameplate(client, old_actor, None);
            }
            // Remove every row before associating the same holder ID with a new actor.
            for objective in objectives.iter().flatten() {
                let slots = self.objective_slots(objective);
                self.remove_score(client, objective, holder, slots);
            }
            if self.holders.contains_key(holder) {
                return;
            }
            self.holders.insert(
                holder.to_owned(),
                Holder {
                    id,
                    slots: 0,
                    actor,
                },
            );
        }
        for objective in objectives.into_iter().flatten() {
            let slots = self.objective_slots(&objective);
            if let Some(value) = board.score(&objective, holder)
                && (actor.is_some() || slots & !slot_bit(BELOW_NAME) != 0)
            {
                self.write_score(client, &objective, holder, value, actor, slots);
                if slots & slot_bit(BELOW_NAME) != 0
                    && let Some(actor) = actor
                {
                    if self.delivery.needs_deferred_send(client) {
                        // A filtered metadata frame must follow this actor's AddPlayer.
                        if let Some(label) = self.nameplate_label(value) {
                            self.nameplates.insert(actor, label);
                        }
                    } else {
                        self.set_nameplate(client, actor, Some(value));
                    }
                }
            }
        }
        if self.holders.get(holder).is_some_and(|row| row.slots == 0) {
            self.holders.remove(holder);
        }
    }

    fn objectives(&self) -> [Option<String>; SLOTS.len()] {
        self.slots
            .each_ref()
            .map(|slot| slot.as_ref().map(|slot| slot.name.clone()))
    }

    fn sync_bindings(&mut self, client: &BedrockClient, world: &World, board: Board<'_>) {
        for (index, (slot, _)) in SLOTS.iter().enumerate() {
            let next = board.binding(index);
            if next == self.slots[index] {
                continue;
            }
            if let Some(old) = self.slots[index].as_ref()
                && next.as_ref().is_none_or(|binding| binding.name != old.name)
            {
                let objective = old.name.clone();
                let bit = slot_bit(index);
                if !self.delivery.send_display(client, *slot, None) {
                    return;
                }
                if index == BELOW_NAME && !self.clear_nameplates(client) {
                    return;
                }
                // A client can retain the score rows of an objective after its last slot goes away.
                // Remove it before allowing that name to be displayed with a fresh snapshot.
                if self.objective_slots(&objective) == bit
                    && !self.delivery.remove_objective(client, &objective)
                {
                    return;
                }
                self.slots[index] = None;
                self.forget_rows(bit);
            }
            let Some(next) = next else {
                continue;
            };
            if !self.delivery.send_display(client, *slot, Some(&next)) {
                return;
            }
            let objective = next.name.clone();
            self.slots[index] = Some(next);
            let slots = self.objective_slots(&objective);
            board.for_each_score(&objective, |holder, value| {
                if !holder.starts_with('#') {
                    let actor = actor_id(world, holder);
                    if *slot != BedrockDisplaySlot::BelowName || actor.is_some() {
                        self.write_score(client, &objective, holder, value, actor, slots);
                        if index == BELOW_NAME
                            && let Some(actor) = actor
                        {
                            self.set_nameplate(client, actor, Some(value));
                        }
                    }
                }
            });
        }
    }

    fn objective_slots(&self, objective: &str) -> u8 {
        self.slots
            .iter()
            .enumerate()
            .fold(0, |slots, (index, binding)| {
                if binding
                    .as_ref()
                    .is_some_and(|binding| binding.name == objective)
                {
                    slots | slot_bit(index)
                } else {
                    slots
                }
            })
    }

    fn forget_rows(&mut self, slots: u8) {
        self.holders.retain(|_, holder| {
            holder.slots &= !slots;
            holder.slots != 0
        });
    }

    fn write_score(
        &mut self,
        client: &BedrockClient,
        objective: &str,
        holder: &str,
        value: i32,
        actor: Option<i32>,
        slots: u8,
    ) {
        let Some(id) = self
            .holders
            .get(holder)
            .map(|row| row.id)
            .or_else(|| self.last_id.checked_add(1))
        else {
            return;
        };
        let packet = CSetScore {
            action: VarInt(0),
            entries: vec![ScoreEntry {
                scoreboard_id: id,
                objective_name: objective.to_owned(),
                score: VarInt(value),
                entry_type: VarInt(if actor.is_some() { 1 } else { 3 }),
                entity_unique_id: i64::from(actor.unwrap_or_default()),
                custom_name: if actor.is_some() {
                    String::new()
                } else {
                    holder.to_owned()
                },
            }],
        };
        if self.delivery.send(client, &packet, Publication::ActiveView) {
            if let Some(row) = self.holders.get_mut(holder) {
                row.slots |= slots;
            } else {
                self.last_id = id;
                self.holders
                    .insert(holder.to_owned(), Holder { id, slots, actor });
            }
        }
    }

    fn remove_score(&mut self, client: &BedrockClient, objective: &str, holder: &str, slots: u8) {
        let Some(row) = self
            .holders
            .get_mut(holder)
            .filter(|row| row.slots & slots != 0)
        else {
            return;
        };
        let packet = CSetScore {
            action: VarInt(1),
            entries: vec![ScoreEntry {
                scoreboard_id: row.id,
                objective_name: objective.to_owned(),
                score: VarInt(0),
                entry_type: VarInt(0),
                entity_unique_id: 0,
                custom_name: String::new(),
            }],
        };
        if self.delivery.send(client, &packet, Publication::Cleanup) {
            row.slots &= !slots;
            if row.slots == 0 {
                self.holders.remove(holder);
            }
        }
    }

    fn nameplate_label(&self, score: i32) -> Option<String> {
        self.slots[BELOW_NAME]
            .as_ref()
            .map(|slot| format!("{score} {}", slot.title))
    }

    fn set_nameplate(&mut self, client: &BedrockClient, actor: i32, score: Option<i32>) {
        let label = score.and_then(|score| self.nameplate_label(score));
        if self.nameplates.get(&actor) == label.as_ref() {
            return;
        }
        if self
            .delivery
            .send_nameplate(client, actor, label.clone().unwrap_or_default())
        {
            if let Some(label) = label {
                self.nameplates.insert(actor, label);
            } else {
                self.nameplates.remove(&actor);
            }
        }
    }

    fn clear_nameplates(&mut self, client: &BedrockClient) -> bool {
        self.nameplates
            .retain(|actor, _| !self.delivery.send_nameplate(client, *actor, String::new()));
        self.nameplates.is_empty()
    }
}

const fn slot_bit(index: usize) -> u8 {
    1 << index
}

fn actor_id(world: &World, holder: &str) -> Option<i32> {
    world
        .get_player_by_name(holder)
        .filter(|player| player.initial_spawn_complete.load(Ordering::Acquire))
        .map(|player| player.entity_id())
}

impl HudDelivery {
    fn send_nameplate(&mut self, client: &BedrockClient, actor: i32, label: String) -> bool {
        let publication = if label.is_empty() {
            Publication::Cleanup
        } else {
            Publication::ActiveView
        };
        let mut actor_data = SyncedActorDataList::new();
        actor_data.set(entity_data_key::SCORE, MetadataValue::String(label));
        self.send(
            client,
            &CSetActorData {
                target_runtime_id: VarULong(actor as u64),
                actor_data,
                synced_properties: PropertySyncData::default(),
                tick: VarULong(0),
            },
            publication,
        )
    }

    fn send_display(
        &mut self,
        client: &BedrockClient,
        slot: BedrockDisplaySlot,
        binding: Option<&Binding>,
    ) -> bool {
        self.send(
            client,
            &CSetDisplayObjective {
                display_slot_name: slot.to_str().to_owned(),
                objective_name: binding.map_or_else(String::new, |binding| binding.name.clone()),
                objective_display_name: binding
                    .map_or_else(String::new, |binding| binding.title.clone()),
                criteria_name: if binding.is_some() {
                    "dummy".to_owned()
                } else {
                    String::new()
                },
                sort_order: binding.map_or(VarInt(0), |binding| binding.sort),
            },
            if binding.is_some() {
                Publication::ActiveView
            } else {
                Publication::Cleanup
            },
        )
    }

    fn remove_objective(&mut self, client: &BedrockClient, objective: &str) -> bool {
        self.send(
            client,
            &CRemoveObjective {
                objective_name: objective.to_owned(),
            },
            Publication::Cleanup,
        )
    }
}

fn with_view(player: &Player, publish: impl FnOnce(&BedrockClient, &mut Hud)) {
    let Some(client) = player.client.bedrock() else {
        return;
    };
    if client.is_closed() || !player.bedrock_spawned.load(Ordering::Acquire) {
        return;
    }
    let mut view = client
        .scoreboard_hud()
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if client.is_closed()
        || !player.bedrock_spawned.load(Ordering::Acquire)
        || view
            .retired_world
            .is_some_and(|world| player.world().uuid == world)
    {
        return;
    }
    publish(client, &mut view);
    view.delivery.start(client);
}

pub fn mount_shared(player: &Player, world: &World, board: &Scoreboard) {
    with_view(player, |client, view| {
        if player.world().uuid == world.uuid {
            view.mount(
                client,
                world,
                Source::World(world.uuid),
                Board::Shared(board),
            );
        }
    });
}

pub(super) fn update_shared(
    player: &Player,
    world: Option<&World>,
    board: &Scoreboard,
    change: Change<'_>,
) {
    with_view(player, |client, view| {
        if let Some(world) = world {
            if view.source == Some(Source::World(world.uuid)) && player.world().uuid == world.uuid {
                view.apply(client, world, Board::Shared(board), change);
            }
        } else {
            let world = player.world();
            if view.source == Some(Source::Personal) {
                view.apply(client, &world, Board::Shared(board), change);
            } else {
                view.mount(client, &world, Source::Personal, Board::Shared(board));
            }
        }
    });
}

pub(super) fn mount_personal(player: &Player, board: &BedrockScoreboard) {
    with_view(player, |client, view| {
        view.mount(
            client,
            &player.world(),
            Source::Personal,
            Board::Personal(board),
        );
    });
}

pub(super) fn update_personal(player: &Player, board: &BedrockScoreboard, change: Change<'_>) {
    with_view(player, |client, view| {
        let world = player.world();
        if view.source == Some(Source::Personal) {
            view.apply(client, &world, Board::Personal(board), change);
        } else {
            view.mount(client, &world, Source::Personal, Board::Personal(board));
        }
    });
}

pub fn retire_world(player: &Player, world: Uuid) {
    let Some(client) = player.client.bedrock() else {
        return;
    };
    if client.is_closed() {
        return;
    }
    let mut view = client
        .scoreboard_hud()
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if client.is_closed() {
        return;
    }
    view.retired_world = Some(world);
    view.delivery.advance_view();
    if view.source == Some(Source::World(world)) {
        view.clear(client);
    }
    view.delivery.start(client);
}

pub fn forget(client: &BedrockClient) {
    if let Some(state) = client.scoreboard_hud().get() {
        *state.lock().unwrap_or_else(PoisonError::into_inner) = Hud::default();
    }
    client.set_personal_scoreboard_hud(false);
}

pub enum SpawnNameplate {
    Inline(String),
    AfterPair,
}

pub fn player_nameplate(client: &BedrockClient, actor_id: i32) -> Option<SpawnNameplate> {
    let state = client.scoreboard_hud().get()?;
    let view = state.lock().unwrap_or_else(PoisonError::into_inner);
    if view.delivery.needs_deferred_send(client) {
        return Some(SpawnNameplate::AfterPair);
    }
    view.nameplates
        .get(&actor_id)
        .cloned()
        .map(SpawnNameplate::Inline)
}

pub fn replay_player_nameplate(client: &BedrockClient, subject: &Player) {
    let player = client.player.load();
    let Some(viewer) = player.as_deref() else {
        return;
    };
    let Some(connection_arc) = viewer
        .client
        .bedrock()
        .filter(|connection| std::ptr::eq(connection.as_ref(), client))
    else {
        return;
    };
    let Some(state) = client.scoreboard_hud().get() else {
        return;
    };
    let mut view = state.lock().unwrap_or_else(PoisonError::into_inner);
    let actor = subject.entity_id();
    let Some(label) = view.nameplates.get(&actor).cloned() else {
        return;
    };
    let world = subject.world();
    if view.retired_world == Some(world.uuid)
        || !viewer.bedrock_spawned.load(Ordering::Acquire)
        || viewer.world().uuid != world.uuid
    {
        return;
    }
    view.delivery.send_nameplate(client, actor, label);
    view.delivery.start(connection_arc);
}

pub fn refresh_world_player(world: &World, subject: &Player, arriving: bool) {
    let holder = &subject.gameprofile.name;
    let actor = arriving.then(|| subject.entity_id());
    let viewers = world.players.load();
    {
        let board = world
            .scoreboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !board.get_display_slots().is_empty()
            && board
                .get_scores()
                .values()
                .any(|scores| scores.contains_key(holder))
        {
            for viewer in viewers.iter() {
                with_view(viewer, |client, view| {
                    if view.source == Some(Source::World(world.uuid))
                        && viewer.world().uuid == world.uuid
                    {
                        view.refresh_holder(client, Board::Shared(&board), holder, actor);
                    }
                });
            }
        }
    }

    for viewer in viewers.iter() {
        if !viewer
            .client
            .bedrock()
            .is_some_and(|client| client.has_personal_scoreboard_hud())
        {
            continue;
        }
        let personal = viewer
            .custom_scoreboard
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(CustomScoreboard::Bedrock(board)) = personal.as_ref() else {
            continue;
        };
        with_view(viewer, |client, view| {
            if view.source == Some(Source::Personal) && viewer.world().uuid == world.uuid {
                view.refresh_holder(client, Board::Personal(board), holder, actor);
            }
        });
    }
}

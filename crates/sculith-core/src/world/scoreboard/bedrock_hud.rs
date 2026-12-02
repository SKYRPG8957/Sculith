//! The score rows and slots published on each Bedrock connection.

use std::sync::{Arc, LazyLock, Mutex, PoisonError, atomic::Ordering};

use dashmap::DashMap;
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
use crate::{entity::player::Player, net::bedrock::BedrockClient, world::World};

const SLOTS: [(BedrockDisplaySlot, ScoreboardDisplaySlot); 3] = [
    (BedrockDisplaySlot::PlayerList, ScoreboardDisplaySlot::List),
    (BedrockDisplaySlot::Sidebar, ScoreboardDisplaySlot::Sidebar),
    (
        BedrockDisplaySlot::BelowName,
        ScoreboardDisplaySlot::BelowName,
    ),
];
const BELOW_NAME: usize = 2;

// Keep rendering state outside the native plugin's shared Player/World layouts.
type Connection = (u64, usize);
static VIEWS: LazyLock<DashMap<Connection, Arc<Mutex<Hud>>>> = LazyLock::new(DashMap::new);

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

#[derive(Default)]
struct Hud {
    source: Option<Source>,
    retired_world: Option<Uuid>,
    slots: [Option<Binding>; SLOTS.len()],
    holders: FxHashMap<String, Holder>,
    nameplates: FxHashMap<i32, String>,
    last_id: i64,
}

impl Hud {
    fn mount(&mut self, client: &BedrockClient, world: &World, source: Source, board: Board<'_>) {
        if source == Source::World(world.uuid) && self.retired_world == Some(world.uuid) {
            return;
        }
        if !self.clear(client) {
            return;
        }
        self.source = Some(source);
        if matches!(source, Source::World(_)) {
            self.retired_world = None;
        }
        self.sync_bindings(client, world, board);
    }

    fn clear(&mut self, client: &BedrockClient) -> bool {
        self.source = None;
        if !self.clear_nameplates(client) {
            return false;
        }
        while let Some(binding) = self.slots.iter().flatten().next() {
            let objective = binding.name.clone();
            if !remove_objective(client, &objective) {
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
                    self.set_nameplate(client, actor, Some(value));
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
                if !send_display(client, *slot, None) {
                    return;
                }
                if index == BELOW_NAME && !self.clear_nameplates(client) {
                    return;
                }
                // A client can retain the score rows of an objective after its last slot goes away.
                // Remove it before allowing that name to be displayed with a fresh snapshot.
                if self.objective_slots(&objective) == bit && !remove_objective(client, &objective)
                {
                    return;
                }
                self.slots[index] = None;
                self.forget_rows(bit);
            }
            let Some(next) = next else {
                continue;
            };
            if !send_display(client, *slot, Some(&next)) {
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
        if send(client, &packet) {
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
        if send(client, &packet) {
            row.slots &= !slots;
            if row.slots == 0 {
                self.holders.remove(holder);
            }
        }
    }

    fn set_nameplate(&mut self, client: &BedrockClient, actor: i32, score: Option<i32>) {
        let label = score.and_then(|score| {
            self.slots[BELOW_NAME]
                .as_ref()
                .map(|slot| format!("{score} {}", slot.title))
        });
        if self.nameplates.get(&actor) == label.as_ref() {
            return;
        }
        if send_nameplate(client, actor, label.clone().unwrap_or_default()) {
            if let Some(label) = label {
                self.nameplates.insert(actor, label);
            } else {
                self.nameplates.remove(&actor);
            }
        }
    }

    fn clear_nameplates(&mut self, client: &BedrockClient) -> bool {
        self.nameplates
            .retain(|actor, _| !send_nameplate(client, *actor, String::new()));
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

fn send_nameplate(client: &BedrockClient, actor: i32, label: String) -> bool {
    let mut actor_data = SyncedActorDataList::new();
    actor_data.set(entity_data_key::SCORE, MetadataValue::String(label));
    send(
        client,
        &CSetActorData {
            target_runtime_id: VarULong(actor as u64),
            actor_data,
            synced_properties: PropertySyncData::default(),
            tick: VarULong(0),
        },
    )
}

fn send_display(
    client: &BedrockClient,
    slot: BedrockDisplaySlot,
    binding: Option<&Binding>,
) -> bool {
    send(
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
    )
}

fn remove_objective(client: &BedrockClient, objective: &str) -> bool {
    send(
        client,
        &CRemoveObjective {
            objective_name: objective.to_owned(),
        },
    )
}

fn send(client: &BedrockClient, packet: &impl BClientPacket) -> bool {
    // The current-protocol queue does not call packet observers. Keep the
    // projection and its enqueue in order without reentrant plugin callbacks.
    match client.serialize_packet(packet) {
        Ok(data) => client.queue_translated_packet(data, Vec::new()),
        Err(err) => {
            tracing::warn!(%err, "Could not encode Bedrock scoreboard packet");
            false
        }
    }
}

fn connection(client: &BedrockClient) -> Connection {
    (client.id, std::ptr::from_ref(client).addr())
}

fn with_view(player: &Player, publish: impl FnOnce(&BedrockClient, &mut Hud)) {
    let Some(client) = player.client.bedrock() else {
        return;
    };
    if !client.is_current_protocol()
        || client.is_closed()
        || !player.bedrock_spawned.load(Ordering::Acquire)
    {
        return;
    }
    let key = connection(client);
    let state = VIEWS.entry(key).or_default().value().clone();
    let mut view = state.lock().unwrap_or_else(PoisonError::into_inner);
    if client.is_closed() {
        drop(view);
        VIEWS.remove(&key);
        return;
    }
    if !player.bedrock_spawned.load(Ordering::Acquire) {
        return;
    }
    publish(client, &mut view);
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
    if !client.is_current_protocol() || client.is_closed() {
        return;
    }
    let key = connection(client);
    let state = VIEWS.entry(key).or_default().value().clone();
    let mut view = state.lock().unwrap_or_else(PoisonError::into_inner);
    if client.is_closed() {
        drop(view);
        VIEWS.remove(&key);
        return;
    }
    view.retired_world = Some(world);
    if view.source == Some(Source::World(world)) {
        view.clear(client);
    }
}

pub fn forget(client: &BedrockClient) {
    VIEWS.remove(&connection(client));
}

pub fn player_nameplate(client: &BedrockClient, actor_id: i32) -> Option<String> {
    let state = VIEWS.get(&connection(client))?.value().clone();
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .nameplates
        .get(&actor_id)
        .cloned()
}

pub fn refresh_world_player(world: &World, subject: &Player, arriving: bool) {
    let holder = &subject.gameprofile.name;
    let board = world
        .scoreboard
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if board.get_display_slots().is_empty()
        || !board
            .get_scores()
            .values()
            .any(|scores| scores.contains_key(holder))
    {
        return;
    }
    let actor = arriving.then(|| subject.entity_id());
    let viewers = world.players.load();
    for viewer in viewers.iter() {
        with_view(viewer, |client, view| {
            if view.source == Some(Source::World(world.uuid)) && viewer.world().uuid == world.uuid {
                view.refresh_holder(client, Board::Shared(&board), holder, actor);
            }
        });
    }
}

use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashMap;

use sculith_data::scoreboard::ScoreboardDisplaySlot;
use sculith_protocol::{
    BClientPacket, ClientPacket, NumberFormat,
    bedrock::client::{CUpdateSoftEnum, SoftEnumAction, SoftEnumData},
    codec::var_int::VarInt,
    java::client::play::{
        CDisplayObjective, CResetScore, CSetPlayerTeam, CUpdateObjectives, CUpdateScore, Mode,
        RenderType, TeamMethod, TeamParameters,
    },
};
use sculith_util::{
    host_static::HostStatic,
    text::{TextComponent, color::NamedColor},
};
use tracing::warn;

use super::World;
use crate::command::argument_types::score_holder::is_literal_score_holder;
use crate::entity::player::Player;
use crate::net::bedrock::BedrockClient;

pub(crate) mod bedrock_hud;
pub(crate) mod holder_completions;
pub(crate) mod persistence;
pub(crate) use holder_completions::refresh_score_holder_completions;

use bedrock_hud::Change;

pub trait ScoreboardTarget: Send + Sync {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    );
    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J);

    /// Publishes changes to the command choices backed by the world's scoreboard.
    fn send_command_completion(&self, _packet: &CUpdateSoftEnum) {}

    /// Visits Bedrock viewers with their scoreboard's world scope, if shared.
    fn visit_bedrock_scoreboard_viewers(&self, _visitor: impl FnMut(&Player, Option<&World>)) {}
}

impl ScoreboardTarget for World {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.broadcast_editioned(je_packet, be_packet);
    }

    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J) {
        self.broadcast_packet_all(je_packet);
    }

    fn send_command_completion(&self, packet: &CUpdateSoftEnum) {
        // The scoreboard is still locked to preserve the order of updates to the enum.
        self.broadcast_bedrock_spawned_with_observation(packet, false);
    }

    fn visit_bedrock_scoreboard_viewers(&self, mut visitor: impl FnMut(&Player, Option<&Self>)) {
        let players = self.players.load();
        for player in players.iter().filter(|player| {
            player.client.bedrock().is_some() && player.bedrock_spawned.load(Ordering::Acquire)
        }) {
            visitor(player, Some(self));
        }
    }
}

impl<T: ScoreboardTarget + ?Sized> ScoreboardTarget for &T {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        (*self).send_editioned(je_packet, be_packet);
    }

    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J) {
        (*self).send_je(je_packet);
    }

    fn send_command_completion(&self, packet: &CUpdateSoftEnum) {
        (*self).send_command_completion(packet);
    }

    fn visit_bedrock_scoreboard_viewers(&self, visitor: impl FnMut(&Player, Option<&World>)) {
        (*self).visit_bedrock_scoreboard_viewers(visitor);
    }
}

impl ScoreboardTarget for std::sync::Arc<World> {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.broadcast_editioned(je_packet, be_packet);
    }

    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J) {
        self.broadcast_packet_all(je_packet);
    }

    fn send_command_completion(&self, packet: &CUpdateSoftEnum) {
        self.as_ref().send_command_completion(packet);
    }

    fn visit_bedrock_scoreboard_viewers(&self, visitor: impl FnMut(&Player, Option<&World>)) {
        self.as_ref().visit_bedrock_scoreboard_viewers(visitor);
    }
}

impl ScoreboardTarget for Player {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.try_enqueue_packet_editioned(je_packet, be_packet);
    }

    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J) {
        self.try_send_client_packet(je_packet);
    }

    fn visit_bedrock_scoreboard_viewers(&self, mut visitor: impl FnMut(&Self, Option<&World>)) {
        if self.client.bedrock().is_some() {
            visitor(self, None);
        }
    }
}

impl ScoreboardTarget for std::sync::Arc<Player> {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        self.try_enqueue_packet_editioned(je_packet, be_packet);
    }

    fn send_je<J: ClientPacket + Sync>(&self, je_packet: &J) {
        self.try_send_client_packet(je_packet);
    }

    fn visit_bedrock_scoreboard_viewers(&self, visitor: impl FnMut(&Player, Option<&World>)) {
        self.as_ref().visit_bedrock_scoreboard_viewers(visitor);
    }
}

pub struct NoTarget;

impl ScoreboardTarget for NoTarget {
    fn send_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        _je_packet: &J,
        _be_packet: &B,
    ) {
    }

    fn send_je<J: ClientPacket + Sync>(&self, _je_packet: &J) {}
}

/// Total teams currently present across all live [`Scoreboard`] instances.
pub(crate) static LIVE_SCOREBOARD_TEAMS: HostStatic<AtomicUsize> =
    HostStatic::new(AtomicUsize::new(0));

#[derive(Debug, Default)]
pub struct Scoreboard {
    objectives: FxHashMap<String, ScoreboardObjective>,
    display_slots: FxHashMap<ScoreboardDisplaySlot, String>,
    scores: FxHashMap<String, FxHashMap<String, ScoreboardScore>>,
    teams: FxHashMap<String, Team>,
}

impl Clone for Scoreboard {
    fn clone(&self) -> Self {
        if !self.teams.is_empty() {
            LIVE_SCOREBOARD_TEAMS.fetch_add(self.teams.len(), Ordering::Release);
        }
        Self {
            objectives: self.objectives.clone(),
            display_slots: self.display_slots.clone(),
            scores: self.scores.clone(),
            teams: self.teams.clone(),
        }
    }
}

impl Drop for Scoreboard {
    fn drop(&mut self) {
        if !self.teams.is_empty() {
            LIVE_SCOREBOARD_TEAMS.fetch_sub(self.teams.len(), Ordering::AcqRel);
        }
    }
}

#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum ScoreboardCompletion {
    Objective = 0,
    Team = 1,
    Holder,
}

impl ScoreboardCompletion {
    pub(crate) const ALL: [Self; 2] = [Self::Objective, Self::Team];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Objective => "ScoreboardObjectives",
            Self::Team => "SculithTeams",
            Self::Holder => "SculithScoreHolders",
        }
    }

    pub(crate) fn choices(self, scoreboard: Option<&Scoreboard>) -> SoftEnumData {
        let mut enum_options: Vec<_> = match (self, scoreboard) {
            (Self::Objective, Some(board)) => board.objectives.keys().cloned().collect(),
            (Self::Team, Some(board)) => board.teams.keys().cloned().collect(),
            (Self::Holder, Some(board)) => board
                .score_holder_names()
                .filter(|name| is_literal_score_holder(name))
                .map(str::to_owned)
                .collect(),
            (_, None) => Vec::new(),
        };
        enum_options.sort_unstable();
        enum_options.dedup();
        SoftEnumData {
            enum_name: self.name().to_owned(),
            enum_options,
        }
    }

    fn publish(self, target: &impl ScoreboardTarget, value: String, action: SoftEnumAction) {
        target.send_command_completion(&CUpdateSoftEnum {
            enum_name: self.name().to_owned(),
            values: vec![value],
            action,
        });
    }
}

impl Scoreboard {
    #[must_use]
    pub fn any_teams_exist() -> bool {
        LIVE_SCOREBOARD_TEAMS.load(Ordering::Acquire) > 0
    }

    pub(super) fn insert_team_entry(&mut self, name: String, team: Team) -> Option<Team> {
        let previous = self.teams.insert(name, team);
        if previous.is_none() {
            LIVE_SCOREBOARD_TEAMS.fetch_add(1, Ordering::Release);
        }
        previous
    }

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn update_bedrock(&self, target: &impl ScoreboardTarget, change: Change<'_>) {
        target.visit_bedrock_scoreboard_viewers(|player, world| {
            bedrock_hud::update_shared(player, world, self, change);
        });
    }

    #[must_use]
    pub const fn get_objectives(&self) -> &FxHashMap<String, ScoreboardObjective> {
        &self.objectives
    }

    #[must_use]
    pub fn get_objective(&self, name: &str) -> Option<&ScoreboardObjective> {
        self.objectives.get(name)
    }

    pub fn get_objective_mut(&mut self, name: &str) -> Option<&mut ScoreboardObjective> {
        self.objectives.get_mut(name)
    }

    #[must_use]
    pub const fn get_display_slots(&self) -> &FxHashMap<ScoreboardDisplaySlot, String> {
        &self.display_slots
    }

    #[must_use]
    pub fn get_display_objective(&self, slot: ScoreboardDisplaySlot) -> Option<&str> {
        self.display_slots.get(&slot).map(String::as_str)
    }

    #[must_use]
    pub const fn get_scores(&self) -> &FxHashMap<String, FxHashMap<String, ScoreboardScore>> {
        &self.scores
    }

    pub(crate) fn score_holder_names(&self) -> impl Iterator<Item = &str> {
        self.scores
            .values()
            .flat_map(|scores| scores.keys().map(String::as_str))
    }

    #[must_use]
    pub fn get_score(&self, entity_name: &str, objective_name: &str) -> Option<&ScoreboardScore> {
        self.scores.get(objective_name)?.get(entity_name)
    }

    #[must_use]
    pub fn get_score_value(&self, entity_name: &str, objective_name: &str) -> Option<i32> {
        self.get_score(entity_name, objective_name)
            .map(|s| s.value.0)
    }

    #[must_use]
    pub fn get_scores_for_objective(
        &self,
        objective_name: &str,
    ) -> Option<&FxHashMap<String, ScoreboardScore>> {
        self.scores.get(objective_name)
    }

    #[must_use]
    pub fn get_scores_for_entity(&self, entity_name: &str) -> FxHashMap<String, &ScoreboardScore> {
        let mut entity_scores = FxHashMap::default();
        for (obj_name, obj_scores) in &self.scores {
            if let Some(score) = obj_scores.get(entity_name) {
                entity_scores.insert(obj_name.clone(), score);
            }
        }
        entity_scores
    }

    #[must_use]
    pub const fn get_teams(&self) -> &FxHashMap<String, Team> {
        &self.teams
    }

    #[must_use]
    pub fn get_team(&self, name: &str) -> Option<&Team> {
        self.teams.get(name)
    }

    pub fn get_team_mut(&mut self, name: &str) -> Option<&mut Team> {
        self.teams.get_mut(name)
    }

    #[must_use]
    pub fn get_entity_team(&self, entity_name: &str) -> Option<&Team> {
        self.teams
            .values()
            .find(|team| team.players.iter().any(|p| p == entity_name))
    }

    pub fn add_objective(
        &mut self,
        target: &impl ScoreboardTarget,
        objective: ScoreboardObjective,
    ) {
        if self.objectives.contains_key(&objective.name) {
            warn!(
                "Tried to create an objective which already exists: {}",
                &objective.name
            );
            return;
        }

        let je_update = CUpdateObjectives::new(
            objective.name.clone(),
            Mode::Add,
            objective.display_name.clone(),
            objective.render_type,
            objective.number_format.clone(),
        );

        target.send_je(&je_update);

        let name = objective.name.clone();
        self.objectives.insert(name.clone(), objective);
        self.update_bedrock(target, Change::Bindings);
        ScoreboardCompletion::Objective.publish(target, name, SoftEnumAction::Add);
    }

    pub fn update_objective(
        &mut self,
        target: &impl ScoreboardTarget,
        objective: ScoreboardObjective,
    ) {
        if !self.objectives.contains_key(&objective.name) {
            warn!(
                "Tried to update an objective which does not exist: {}",
                &objective.name
            );
            return;
        }

        let je_update = CUpdateObjectives::new(
            objective.name.clone(),
            Mode::Update,
            objective.display_name.clone(),
            objective.render_type,
            objective.number_format.clone(),
        );

        target.send_je(&je_update);

        self.objectives.insert(objective.name.clone(), objective);
        self.update_bedrock(target, Change::Bindings);
    }

    pub fn set_display_objective(
        &mut self,
        target: &impl ScoreboardTarget,
        slot: ScoreboardDisplaySlot,
        objective_name: Option<&str>,
    ) {
        if self.get_display_objective(slot) == objective_name {
            return;
        }

        let je_display = CDisplayObjective::new(slot, objective_name.unwrap_or("").to_owned());
        target.send_je(&je_display);

        if let Some(name) = objective_name {
            self.display_slots.insert(slot, name.to_owned());
        } else {
            self.display_slots.remove(&slot);
        }
        self.update_bedrock(target, Change::Bindings);
    }

    pub fn clear_display_objective(
        &mut self,
        target: &impl ScoreboardTarget,
        slot: ScoreboardDisplaySlot,
    ) {
        self.set_display_objective(target, slot, None);
    }

    pub fn remove_objective(&mut self, target: &impl ScoreboardTarget, name: &str) {
        if !self.objectives.contains_key(name) {
            warn!(
                "Tried to remove an objective which does not exist: {}",
                name
            );
            return;
        }

        let je_packet = CUpdateObjectives::new(
            name.to_string(),
            Mode::Remove,
            TextComponent::empty(),
            RenderType::Integer,
            None,
        );

        target.send_je(&je_packet);

        self.objectives.remove(name);
        self.scores.remove(name);
        self.display_slots.retain(|_, obj| obj != name);
        self.update_bedrock(target, Change::Bindings);
        ScoreboardCompletion::Objective.publish(target, name.to_owned(), SoftEnumAction::Remove);
    }

    pub fn update_score(&mut self, target: &impl ScoreboardTarget, score: ScoreboardScore) {
        if !self.objectives.contains_key(&score.objective_name) {
            warn!(
                "Tried to place a score into an objective which does not exist: {}",
                &score.objective_name
            );
            return;
        }

        let je_packet = CUpdateScore::new(
            score.entity_name.clone(),
            score.objective_name.clone(),
            score.value,
            score.display_name.clone(),
            score.number_format.clone(),
        );

        target.send_je(&je_packet);

        self.scores
            .entry(score.objective_name.clone())
            .or_default()
            .insert(score.entity_name.clone(), score);
        self.update_bedrock(
            target,
            Change::Score {
                objective: &je_packet.objective_name,
                holder: &je_packet.entity_name,
            },
        );
    }

    pub fn set_score_value(
        &mut self,
        target: &impl ScoreboardTarget,
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        value: i32,
    ) {
        let entity_s = entity_name.into();
        let obj_s = objective_name.into();
        let existing = self.get_score(&entity_s, &obj_s).cloned();
        let score = ScoreboardScore {
            entity_name: entity_s,
            objective_name: obj_s,
            value: VarInt(value),
            display_name: existing.as_ref().and_then(|s| s.display_name.clone()),
            number_format: existing.as_ref().and_then(|s| s.number_format.clone()),
            locked: existing.as_ref().is_none_or(|s| s.locked),
        };
        self.update_score(target, score);
    }

    pub fn add_score(
        &mut self,
        target: &impl ScoreboardTarget,
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        delta: i32,
    ) -> i32 {
        let entity_s = entity_name.into();
        let obj_s = objective_name.into();
        let current_val = self.get_score_value(&entity_s, &obj_s).unwrap_or(0);
        let new_val = current_val.wrapping_add(delta);
        self.set_score_value(target, entity_s, obj_s, new_val);
        new_val
    }

    pub fn remove_score(
        &mut self,
        target: &impl ScoreboardTarget,
        entity_name: &str,
        objective_name: &str,
    ) {
        let je_packet = CResetScore::new(entity_name.to_string(), Some(objective_name.to_string()));

        target.send_je(&je_packet);

        if let Some(objective_scores) = self.scores.get_mut(objective_name) {
            objective_scores.remove(entity_name);
        }
        self.update_bedrock(
            target,
            Change::Score {
                objective: objective_name,
                holder: entity_name,
            },
        );
    }

    pub fn reset_scores_for_entity(&mut self, target: &impl ScoreboardTarget, entity_name: &str) {
        let je_packet = CResetScore::new(entity_name.to_string(), None);

        target.send_je(&je_packet);

        for obj_scores in self.scores.values_mut() {
            obj_scores.remove(entity_name);
        }
        self.update_bedrock(target, Change::ResetHolder(entity_name));
    }

    pub fn add_team(&mut self, target: &impl ScoreboardTarget, team: Team) {
        if self.teams.contains_key(&team.name) {
            warn!("Tried to create Team which already exists, {}", team.name);
            return;
        }

        let parameters = TeamParameters {
            display_name: &team.display_name,
            options: team.options,
            nametag_visibility: team.nametag_visibility.to_str(),
            collision_rule: team.collision_rule.to_str(),
            color: team.color as i32,
            player_prefix: &team.player_prefix,
            player_suffix: &team.player_suffix,
        };

        target.send_je(&CSetPlayerTeam {
            team_name: team.name.clone(),
            method: TeamMethod::Create,
            parameters: Some(parameters),
            players: team.players.clone().into(),
        });

        let name = team.name.clone();
        self.insert_team_entry(name.clone(), team);
        ScoreboardCompletion::Team.publish(target, name, SoftEnumAction::Add);
    }

    pub fn create_team(&mut self, target: &impl ScoreboardTarget, team: Team) {
        self.add_team(target, team);
    }

    pub fn update_team(&mut self, target: &impl ScoreboardTarget, team: Team) {
        if !self.teams.contains_key(&team.name) {
            warn!("Tried to update Team which does not exist, {}", team.name);
            return;
        }

        let parameters = TeamParameters {
            display_name: &team.display_name,
            options: team.options,
            nametag_visibility: team.nametag_visibility.to_str(),
            collision_rule: team.collision_rule.to_str(),
            color: team.color as i32,
            player_prefix: &team.player_prefix,
            player_suffix: &team.player_suffix,
        };

        target.send_je(&CSetPlayerTeam {
            team_name: team.name.clone(),
            method: TeamMethod::Update,
            parameters: Some(parameters),
            players: Box::new([]),
        });

        self.insert_team_entry(team.name.clone(), team);
    }

    pub fn remove_team(&mut self, target: &impl ScoreboardTarget, name: &str) {
        if !self.teams.contains_key(name) {
            warn!("Tried to remove Team which does not exist, {}", name);
            return;
        }

        target.send_je(&CSetPlayerTeam {
            team_name: name.to_string(),
            method: TeamMethod::Remove,
            parameters: None,
            players: Box::new([]),
        });

        if self.teams.remove(name).is_some() {
            LIVE_SCOREBOARD_TEAMS.fetch_sub(1, Ordering::AcqRel);
        }
        ScoreboardCompletion::Team.publish(target, name.to_owned(), SoftEnumAction::Remove);
    }

    pub fn add_player_to_team(
        &mut self,
        target: &impl ScoreboardTarget,
        team_name: &str,
        player: String,
    ) {
        let Some(team) = self.teams.get_mut(team_name) else {
            warn!(
                "Tried to add player to Team which does not exist, {}",
                team_name
            );
            return;
        };

        if team.players.contains(&player) {
            return;
        }

        target.send_je(&CSetPlayerTeam {
            team_name: team_name.to_string(),
            method: TeamMethod::AddPlayers,
            parameters: None,
            players: vec![player.clone()].into(),
        });

        team.players.push(player);
    }

    pub fn remove_player_from_team(
        &mut self,
        target: &impl ScoreboardTarget,
        team_name: &str,
        player: &str,
    ) {
        let Some(team) = self.teams.get_mut(team_name) else {
            warn!(
                "Tried to remove player from Team which does not exist, {}",
                team_name
            );
            return;
        };

        if !team.players.contains(&player.to_string()) {
            return;
        }

        target.send_je(&CSetPlayerTeam {
            team_name: team_name.to_string(),
            method: TeamMethod::RemovePlayers,
            parameters: None,
            players: vec![player.to_string()].into(),
        });

        team.players.retain(|p| p != player);
    }

    pub fn clear_team_players(&mut self, target: &impl ScoreboardTarget, team_name: &str) {
        let Some(team) = self.teams.get_mut(team_name) else {
            warn!(
                "Tried to clear players from Team which does not exist, {}",
                team_name
            );
            return;
        };

        if team.players.is_empty() {
            return;
        }

        let players_to_remove = team.players.clone();
        target.send_je(&CSetPlayerTeam {
            team_name: team_name.to_string(),
            method: TeamMethod::RemovePlayers,
            parameters: None,
            players: players_to_remove.into(),
        });

        team.players.clear();
    }

    pub(crate) fn send_command_completions(&self, world: &World, client: &BedrockClient) {
        for kind in ScoreboardCompletion::ALL {
            let choices = kind.choices(Some(self));
            let packet = CUpdateSoftEnum {
                enum_name: choices.enum_name,
                values: choices.enum_options,
                action: SoftEnumAction::Set,
            };
            match client.serialize_packet(&packet) {
                Ok(data) => {
                    client.try_enqueue_packet_data_unobserved(data);
                }
                Err(error) => warn!(%error, "Could not serialize Bedrock command completion"),
            }
        }
        holder_completions::send_current(world, self, client);
    }

    pub fn send_to_player(&self, player: &Player) {
        if player.client.bedrock().is_some() {
            bedrock_hud::mount_shared(player, &player.world(), self);
            return;
        }

        for objective in self.objectives.values() {
            let je_update = CUpdateObjectives::new(
                objective.name.clone(),
                Mode::Add,
                objective.display_name.clone(),
                objective.render_type,
                objective.number_format.clone(),
            );
            player.try_send_client_packet(&je_update);
        }

        for (slot, objective_name) in &self.display_slots {
            let je_display = CDisplayObjective::new(*slot, objective_name.clone());
            player.try_send_client_packet(&je_display);
        }

        for objective_scores in self.scores.values() {
            for score in objective_scores.values() {
                let je_packet = CUpdateScore::new(
                    score.entity_name.clone(),
                    score.objective_name.clone(),
                    score.value,
                    score.display_name.clone(),
                    score.number_format.clone(),
                );
                player.try_send_client_packet(&je_packet);
            }
        }

        for team in self.teams.values() {
            let parameters = TeamParameters {
                display_name: &team.display_name,
                options: team.options,
                nametag_visibility: team.nametag_visibility.to_str(),
                collision_rule: team.collision_rule.to_str(),
                color: team.color as i32,
                player_prefix: &team.player_prefix,
                player_suffix: &team.player_suffix,
            };
            let je_packet = CSetPlayerTeam {
                team_name: team.name.clone(),
                method: TeamMethod::Create,
                parameters: Some(parameters),
                players: team.players.clone().into(),
            };
            player.try_send_client_packet(&je_packet);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScoreboardObjective {
    pub name: String,
    pub display_name: TextComponent,
    pub render_type: RenderType,
    pub number_format: Option<NumberFormat>,
    pub criterion: String,
}

impl ScoreboardObjective {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        display_name: TextComponent,
        render_type: RenderType,
        number_format: Option<NumberFormat>,
        criterion: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            display_name,
            render_type,
            number_format,
            criterion: criterion.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScoreboardScore {
    pub entity_name: String,
    pub objective_name: String,
    pub value: VarInt,
    pub display_name: Option<TextComponent>,
    pub number_format: Option<NumberFormat>,
    pub locked: bool,
}

impl ScoreboardScore {
    #[must_use]
    pub fn new(
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        value: VarInt,
        display_name: Option<TextComponent>,
        number_format: Option<NumberFormat>,
    ) -> Self {
        Self {
            entity_name: entity_name.into(),
            objective_name: objective_name.into(),
            value,
            display_name,
            number_format,
            locked: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameTagVisibility {
    Always,
    Never,
    HideForOtherTeams,
    HideForOwnTeam,
}

impl NameTagVisibility {
    #[must_use]
    pub const fn to_str(&self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Never => "never",
            Self::HideForOtherTeams => "hideForOtherTeams",
            Self::HideForOwnTeam => "hideForOwnTeam",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionRule {
    Always,
    Never,
    PushOtherTeams,
    PushOwnTeam,
}

impl CollisionRule {
    #[must_use]
    pub const fn to_str(&self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Never => "never",
            Self::PushOtherTeams => "pushOtherTeams",
            Self::PushOwnTeam => "pushOwnTeam",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Team {
    pub name: String,
    pub display_name: TextComponent,
    pub options: i8,
    pub nametag_visibility: NameTagVisibility,
    pub collision_rule: CollisionRule,
    pub color: NamedColor,
    pub player_prefix: TextComponent,
    pub player_suffix: TextComponent,
    pub players: Vec<String>,
}

impl Team {
    pub(crate) const ALLOW_FRIENDLY_FIRE: i8 = 0x01;
    pub(crate) const SEE_FRIENDLY_INVISIBLES: i8 = 0x02;

    #[must_use]
    pub const fn is_allow_friendly_fire(&self) -> bool {
        self.options & Self::ALLOW_FRIENDLY_FIRE != 0
    }

    #[must_use]
    pub const fn can_see_friendly_invisibles(&self) -> bool {
        self.options & Self::SEE_FRIENDLY_INVISIBLES != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BedrockSortOrder {
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BedrockDisplaySlot {
    PlayerList,
    Sidebar,
    BelowName,
}

impl BedrockDisplaySlot {
    #[must_use]
    pub const fn to_str(&self) -> &'static str {
        match self {
            Self::PlayerList => "list",
            Self::Sidebar => "sidebar",
            Self::BelowName => "belowname",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BedrockObjective {
    pub name: String,
    pub display_name: String,
    pub sort_order: BedrockSortOrder,
}

#[derive(Clone, Debug, Default)]
pub struct BedrockScoreboard {
    pub objectives: FxHashMap<String, BedrockObjective>,
    pub display_slots: FxHashMap<BedrockDisplaySlot, String>,
    pub scores: FxHashMap<(String, String), i32>,
}

impl BedrockScoreboard {
    pub fn add_objective(&mut self, player: &Player, objective: BedrockObjective) {
        self.put_objective(player, objective, Mode::Add);
    }

    pub fn update_objective(&mut self, player: &Player, objective: BedrockObjective) {
        self.put_objective(player, objective, Mode::Update);
    }

    fn put_objective(&mut self, player: &Player, objective: BedrockObjective, mode: Mode) {
        let java_update = player
            .client
            .java()
            .map(|_| Self::java_objective_packet(&objective, mode));
        self.objectives.insert(objective.name.clone(), objective);
        if let Some(packet) = java_update {
            player.try_send_client_packet(&packet);
        } else {
            bedrock_hud::update_personal(player, self, bedrock_hud::Change::Bindings);
        }
    }

    pub fn remove_objective(&mut self, player: &Player, name: &str) {
        self.objectives.remove(name);
        self.display_slots.retain(|_, v| v != name);
        self.scores.retain(|(_, obj), _| obj != name);

        if player.client.bedrock().is_some() {
            bedrock_hud::update_personal(player, self, bedrock_hud::Change::Bindings);
        } else {
            player.try_send_client_packet(&CUpdateObjectives::new(
                name.to_string(),
                Mode::Remove,
                TextComponent::text(""),
                RenderType::Integer,
                None,
            ));
        }
    }

    pub fn set_display_objective(
        &mut self,
        player: &Player,
        slot: BedrockDisplaySlot,
        objective_name: Option<&str>,
    ) {
        if let Some(name) = objective_name {
            self.display_slots.insert(slot, name.to_string());
        } else {
            self.display_slots.remove(&slot);
        }

        if player.client.bedrock().is_some() {
            bedrock_hud::update_personal(player, self, bedrock_hud::Change::Bindings);
        } else {
            player.try_send_client_packet(&CDisplayObjective::new(
                Self::java_display_slot(slot),
                objective_name.unwrap_or_default().to_string(),
            ));
        }
    }

    pub fn clear_display_objective(&mut self, player: &Player, slot: BedrockDisplaySlot) {
        self.set_display_objective(player, slot, None);
    }

    pub fn update_score(
        &mut self,
        player: &Player,
        entity_name: &str,
        objective_name: &str,
        value: i32,
    ) {
        self.scores
            .insert((entity_name.to_string(), objective_name.to_string()), value);
        if player.client.bedrock().is_some() {
            bedrock_hud::update_personal(
                player,
                self,
                bedrock_hud::Change::Score {
                    objective: objective_name,
                    holder: entity_name,
                },
            );
        } else {
            player.try_send_client_packet(&CUpdateScore::new(
                entity_name.to_string(),
                objective_name.to_string(),
                VarInt(value),
                None,
                None,
            ));
        }
    }

    pub fn add_score(
        &mut self,
        player: &Player,
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        delta: i32,
    ) -> i32 {
        let entity_s = entity_name.into();
        let obj_s = objective_name.into();
        let current = self
            .scores
            .get(&(entity_s.clone(), obj_s.clone()))
            .copied()
            .unwrap_or(0);
        let new_val = current + delta;
        self.update_score(player, &entity_s, &obj_s, new_val);
        new_val
    }

    pub fn remove_score(&mut self, player: &Player, entity_name: &str, objective_name: &str) {
        self.scores
            .remove(&(entity_name.to_string(), objective_name.to_string()));

        if player.client.bedrock().is_some() {
            bedrock_hud::update_personal(
                player,
                self,
                bedrock_hud::Change::Score {
                    objective: objective_name,
                    holder: entity_name,
                },
            );
        } else {
            player.try_send_client_packet(&CResetScore::new(
                entity_name.to_string(),
                Some(objective_name.to_string()),
            ));
        }
    }

    pub fn reset_scores_for_entity(&mut self, player: &Player, entity_name: &str) {
        self.scores.retain(|(entity, _), _| entity != entity_name);
        if player.client.bedrock().is_some() {
            bedrock_hud::update_personal(
                player,
                self,
                bedrock_hud::Change::ResetHolder(entity_name),
            );
        } else {
            player.try_send_client_packet(&CResetScore::new(entity_name.to_string(), None));
        }
    }

    pub fn send_to_player(&self, player: &Player) {
        if player.client.bedrock().is_some() {
            bedrock_hud::mount_personal(player, self);
            return;
        }

        for objective in self.objectives.values() {
            player.try_send_client_packet(&Self::java_objective_packet(objective, Mode::Add));
        }

        for (slot, objective_name) in &self.display_slots {
            player.try_send_client_packet(&CDisplayObjective::new(
                Self::java_display_slot(*slot),
                objective_name.clone(),
            ));
        }

        for ((entity_name, objective_name), value) in &self.scores {
            player.try_send_client_packet(&CUpdateScore::new(
                entity_name.clone(),
                objective_name.clone(),
                VarInt(*value),
                None,
                None,
            ));
        }
    }

    fn java_objective_packet(objective: &BedrockObjective, mode: Mode) -> CUpdateObjectives {
        CUpdateObjectives::new(
            objective.name.clone(),
            mode,
            TextComponent::text(objective.display_name.clone()),
            RenderType::Integer,
            None,
        )
    }

    const fn java_display_slot(slot: BedrockDisplaySlot) -> ScoreboardDisplaySlot {
        match slot {
            BedrockDisplaySlot::PlayerList => ScoreboardDisplaySlot::List,
            BedrockDisplaySlot::Sidebar => ScoreboardDisplaySlot::Sidebar,
            BedrockDisplaySlot::BelowName => ScoreboardDisplaySlot::BelowName,
        }
    }
}

#[derive(Default, Debug)]
pub struct ScoreboardBuilder {
    scoreboard: Scoreboard,
}

impl ScoreboardBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn objective(mut self, name: impl Into<String>, display_name: TextComponent) -> Self {
        let obj = ScoreboardObjective::new(
            name.into(),
            display_name,
            RenderType::Integer,
            None,
            "dummy",
        );
        self.scoreboard.objectives.insert(obj.name.clone(), obj);
        self
    }

    #[must_use]
    pub fn objective_with_render(
        mut self,
        name: impl Into<String>,
        display_name: TextComponent,
        render_type: RenderType,
    ) -> Self {
        let obj = ScoreboardObjective::new(name.into(), display_name, render_type, None, "dummy");
        self.scoreboard.objectives.insert(obj.name.clone(), obj);
        self
    }

    #[must_use]
    pub fn display_slot(
        mut self,
        slot: ScoreboardDisplaySlot,
        objective_name: impl Into<String>,
    ) -> Self {
        self.scoreboard
            .display_slots
            .insert(slot, objective_name.into());
        self
    }

    #[must_use]
    pub fn score(
        mut self,
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        value: i32,
    ) -> Self {
        let entity_s = entity_name.into();
        let obj_s = objective_name.into();
        let score =
            ScoreboardScore::new(entity_s.clone(), obj_s.clone(), VarInt(value), None, None);
        self.scoreboard
            .scores
            .entry(obj_s)
            .or_default()
            .insert(entity_s, score);
        self
    }

    #[must_use]
    pub fn team(mut self, team: Team) -> Self {
        self.scoreboard.insert_team_entry(team.name.clone(), team);
        self
    }

    #[must_use]
    pub fn build(self) -> Scoreboard {
        self.scoreboard
    }
}

#[derive(Default, Debug)]
pub struct BedrockScoreboardBuilder {
    scoreboard: BedrockScoreboard,
}

impl BedrockScoreboardBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn objective(
        mut self,
        name: impl Into<String>,
        display_name: impl Into<String>,
        sort_order: BedrockSortOrder,
    ) -> Self {
        let name = name.into();
        let obj = BedrockObjective {
            name: name.clone(),
            display_name: display_name.into(),
            sort_order,
        };
        self.scoreboard.objectives.insert(name, obj);
        self
    }

    #[must_use]
    pub fn display_slot(
        mut self,
        slot: BedrockDisplaySlot,
        objective_name: impl Into<String>,
    ) -> Self {
        self.scoreboard
            .display_slots
            .insert(slot, objective_name.into());
        self
    }

    #[must_use]
    pub fn score(
        mut self,
        entity_name: impl Into<String>,
        objective_name: impl Into<String>,
        value: i32,
    ) -> Self {
        self.scoreboard
            .scores
            .insert((entity_name.into(), objective_name.into()), value);
        self
    }

    #[must_use]
    pub fn build(self) -> BedrockScoreboard {
        self.scoreboard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_team_counter_tracks_team_lifecycle_across_clone_and_drop() {
        let team = |name: &str| Team {
            name: name.to_string(),
            display_name: TextComponent::text(name.to_string()),
            options: 0,
            nametag_visibility: NameTagVisibility::Always,
            collision_rule: CollisionRule::Always,
            color: NamedColor::White,
            player_prefix: TextComponent::text(""),
            player_suffix: TextComponent::text(""),
            players: Vec::new(),
        };

        let mut board = Scoreboard::new();
        board.add_team(&NoTarget, team("alpha"));
        board.update_team(&NoTarget, team("alpha"));
        assert!(Scoreboard::any_teams_exist());

        let cloned = board.clone();
        board.remove_team(&NoTarget, "alpha");
        drop(board);
        assert!(Scoreboard::any_teams_exist());

        drop(cloned);
    }
}

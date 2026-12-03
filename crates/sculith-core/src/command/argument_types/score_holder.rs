use std::collections::HashSet;
use std::sync::PoisonError;

use crate::command::{
    CommandSender, CommandSource,
    argument_types::argument_type::{ArgumentType, JavaClientArgumentType},
    argument_types::entity::{
        ENTITY_SELECTOR_PERMISSION, NO_ENTITIES_ERROR_TYPE, NOT_SINGLE_ENTITY_ERROR_TYPE,
    },
    argument_types::entity_selector::EntitySelector,
    argument_types::entity_selector::parser::{
        EntitySelectorParser, EntitySelectorParserSuggestions,
    },
    context::command_context::CommandContext,
    errors::command_syntax_error::CommandSyntaxError,
    errors::error_types::CommandErrorType,
    string_reader::StringReader,
    suggestion::suggestions::{Suggestions, SuggestionsBuilder},
};
use crate::entity::{EntityBase, player::Player};
use crate::server::Server;
use rustc_hash::FxHashSet;
use sculith_data::translation;
use sculith_protocol::java::client::play::SuggestionProviders;
use sculith_util::text::TextComponent;
use uuid::Uuid;

const NO_WILDCARD_RESULTS: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_SCOREHOLDER_EMPTY,
    translation::java::ARGUMENT_SCOREHOLDER_EMPTY,
);

/// A parsed score-holder name, entity selector, or wildcard.
pub enum ScoreHolder {
    Name(String),
    Selector(Box<EntitySelector>),
    /// Every holder already tracked by the scoreboard, written as `*`.
    Wildcard,
}

/// A resolved holder's storage key and its user-facing name.
pub struct ResolvedScoreHolder {
    pub name: String,
    pub display_name: TextComponent,
}

impl ResolvedScoreHolder {
    fn named(name: String) -> Self {
        Self {
            display_name: TextComponent::text(name.clone()),
            name,
        }
    }

    fn entity(entity: &dyn EntityBase) -> Self {
        Self {
            name: entity.get_scoreboard_name(),
            display_name: entity.get_display_name(),
        }
    }

    /// Named online players and UUIDs retain entity feedback; offline names stay literal.
    fn resolve_name(source: &CommandSource, name: &str) -> Vec<Self> {
        if !name.starts_with('#')
            && let Some(server) = source.server.as_ref()
        {
            if let Ok(uuid) = Uuid::parse_str(name) {
                let entities: Vec<Self> = server
                    .worlds
                    .load()
                    .iter()
                    .filter_map(|world| {
                        world
                            .get_entity_by_uuid(uuid)
                            .map(|entity| Self::entity(entity.as_ref()))
                            .or_else(|| {
                                world
                                    .get_player_by_uuid(uuid)
                                    .map(|player| Self::entity(player.as_ref()))
                            })
                    })
                    .collect();
                if !entities.is_empty() {
                    return entities;
                }
            } else if let Some(player) = server.get_player_by_name(name) {
                return vec![Self::entity(player.as_ref())];
            }
        }
        vec![Self::named(name.to_string())]
    }
}

/// Parses one or multiple scoreboard holders, including fake names and selectors.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ScoreHolderArgumentType {
    Single,
    Multiple,
}

impl ArgumentType<CommandSource> for ScoreHolderArgumentType {
    type Item = ScoreHolder;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        self.parse_holder(reader, None)
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &CommandSource,
    ) -> Result<Self::Item, CommandSyntaxError> {
        self.parse_holder(reader, Some(source))
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::ScoreHolder {
            flags: if *self == Self::Multiple {
                JavaClientArgumentType::SCORE_HOLDER_FLAG_ALLOW_MULTIPLE
            } else {
                0
            },
        }
    }

    fn override_suggestion_providers(&self) -> Option<SuggestionProviders> {
        Some(SuggestionProviders::AskServer)
    }

    fn list_suggestions(
        &self,
        context: &CommandContext,
        mut builder: SuggestionsBuilder,
    ) -> Suggestions {
        let current = EntitySelectorParserSuggestions::list_suggestions(context, &builder);
        let source = context.source.as_ref();
        let Some(world) = source.world.as_deref() else {
            return current;
        };
        if builder.remaining().starts_with('@') {
            return current;
        }

        let hidden = HiddenScoreHolders::for_source(source);
        let existing: FxHashSet<&str> = current
            .suggestions
            .iter()
            .map(|suggestion| suggestion.text.cached_text().as_str())
            .collect();
        let prefix = builder.remaining_lowercase();
        let (names, can_use_wildcard) = {
            let scoreboard = world
                .scoreboard
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut names = FxHashSet::default();
            let mut visible_scores = false;
            for name in scoreboard.score_holder_names() {
                if hidden.contains(name) {
                    continue;
                }
                visible_scores = true;
                if is_literal_score_holder(name)
                    && !existing.contains(name)
                    && (prefix.is_empty()
                        || SuggestionsBuilder::matches_substr(prefix, &name.to_lowercase()))
                {
                    names.insert(name);
                }
            }
            (
                names.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                visible_scores,
            )
        };

        // The selector provider uses this argument's whole range for bare input.
        builder.result = current.suggestions;
        if *self == Self::Multiple && can_use_wildcard && builder.remaining().is_empty() {
            builder = builder.suggest("*");
        }
        for name in names {
            builder = builder.suggest(name);
        }
        builder.build_distinct()
    }

    fn examples(&self) -> Vec<String> {
        examples!("detectGen", "#temp", "$x", "*", "@s")
    }
}

pub(crate) fn is_literal_score_holder(name: &str) -> bool {
    !name.is_empty() && name != "*" && !name.starts_with('@') && !name.contains(' ')
}

#[derive(Default)]
pub(crate) struct HiddenScoreHolders {
    uuids: HashSet<Uuid>,
    names: FxHashSet<String>,
}

impl HiddenScoreHolders {
    fn for_source(source: &CommandSource) -> Self {
        let CommandSender::Player(player) = &source.output else {
            return Self::default();
        };
        Self::for_player(player, source.server.as_deref())
    }

    fn for_player(player: &Player, server: Option<&Server>) -> Self {
        Self::read(player, server, false).unwrap_or_default()
    }

    pub(crate) fn try_for_player(player: &Player, server: &Server) -> Option<Self> {
        Self::read(player, Some(server), true)
    }

    fn read(player: &Player, server: Option<&Server>, nonblocking: bool) -> Option<Self> {
        let uuids = if nonblocking {
            player.hidden_players.try_lock().ok()?.clone()
        } else {
            player
                .hidden_players
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        let mut names = FxHashSet::default();
        if let Some(server) = server
            && !uuids.is_empty()
        {
            server.for_each_player(|online| {
                if uuids.contains(&online.gameprofile.id) {
                    names.insert(online.gameprofile.name.to_ascii_lowercase());
                }
            });
            // Keep names hidden if a previously known player disconnects.
            let cache = if nonblocking {
                server.data.user_cache.try_read().ok()?
            } else {
                server
                    .data
                    .user_cache
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
            };
            names.extend(
                uuids
                    .iter()
                    .filter_map(|uuid| cache.cached_name(uuid).map(str::to_ascii_lowercase)),
            );
        }
        Some(Self { uuids, names })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.uuids.is_empty()
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        !self.uuids.is_empty()
            && (self.names.contains(&name.to_ascii_lowercase())
                || Uuid::try_parse(name).is_ok_and(|uuid| self.uuids.contains(&uuid)))
    }
}

impl ScoreHolderArgumentType {
    fn parse_holder(
        self,
        reader: &mut StringReader,
        source: Option<&CommandSource>,
    ) -> Result<ScoreHolder, CommandSyntaxError> {
        let allow_selectors =
            source.is_none_or(|source| source.has_permission(ENTITY_SELECTOR_PERMISSION));
        let start = reader.cursor();
        if reader.peek() == Some('@') {
            let selector = EntitySelectorParser::for_source(reader, allow_selectors, source)
                .parse_and_consume()?;
            if self == Self::Single && selector.max_selected > 1 {
                return Err(NOT_SINGLE_ENTITY_ERROR_TYPE.create(reader));
            }
            return Ok(ScoreHolder::Selector(Box::new(selector)));
        }

        while reader.peek().is_some_and(|c| c != ' ') {
            reader.skip();
        }
        let name = &reader.string()[start..reader.cursor()];
        match name {
            "" => Err(NO_ENTITIES_ERROR_TYPE.create(reader)),
            "*" => Ok(ScoreHolder::Wildcard),
            _ => Ok(ScoreHolder::Name(name.to_string())),
        }
    }

    /// Resolves holders without losing entity display names used in feedback.
    pub fn get_score_holders(
        context: &CommandContext,
        name: &str,
    ) -> Result<Vec<ResolvedScoreHolder>, CommandSyntaxError> {
        let holders = match context.get_argument::<ScoreHolder>(name)? {
            ScoreHolder::Name(name) => {
                ResolvedScoreHolder::resolve_name(context.source.as_ref(), name)
            }
            ScoreHolder::Selector(selector) => selector
                .find_entities(context.source.as_ref())?
                .into_iter()
                .map(|entity| ResolvedScoreHolder::entity(entity.as_ref()))
                .collect(),
            ScoreHolder::Wildcard => {
                let scoreboard = context
                    .world()
                    .scoreboard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut names: Vec<String> = Vec::new();
                let mut seen = FxHashSet::default();
                for holder in scoreboard.score_holder_names() {
                    if seen.insert(holder) {
                        names.push(holder.to_owned());
                    }
                }
                if names.is_empty() {
                    return Err(NO_WILDCARD_RESULTS.create_without_context());
                }
                names.into_iter().map(ResolvedScoreHolder::named).collect()
            }
        };
        if holders.is_empty() {
            return Err(NO_ENTITIES_ERROR_TYPE.create_without_context());
        }
        Ok(holders)
    }

    /// Resolves a single score holder; wildcards are not accepted.
    pub fn get_score_holder(
        context: &CommandContext,
        name: &str,
    ) -> Result<ResolvedScoreHolder, CommandSyntaxError> {
        if matches!(
            context.get_argument::<ScoreHolder>(name)?,
            ScoreHolder::Wildcard
        ) {
            return Err(NO_WILDCARD_RESULTS.create_without_context());
        }
        let mut holders = Self::get_score_holders(context, name)?;
        Ok(holders.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::scoreboard::ScoreboardBuilder;

    #[test]
    fn stored_names_follow_the_objective_to_holder_index() {
        let board = ScoreboardBuilder::new()
            .objective("quest", TextComponent::text("Quest"))
            .objective("wallet", TextComponent::text("Wallet"))
            .score("#offline", "quest", 0)
            .score("#offline", "wallet", 12)
            .score("가상✨", "quest", 8)
            .build();
        assert_eq!(board.get_score_value("#offline", "quest"), Some(0));
        assert_eq!(board.get_score_value("#offline", "wallet"), Some(12));
        assert_eq!(
            board.score_holder_names().collect::<FxHashSet<_>>(),
            ["#offline", "가상✨"].into_iter().collect::<FxHashSet<_>>(),
        );
    }

    #[test]
    fn stored_names_respect_literal_syntax_and_hidden_profiles() {
        let uuid = Uuid::from_u128(0x4cec_5c3e_a952_41ce_a519_ebae_130c_d9b0);
        let hidden = HiddenScoreHolders {
            uuids: std::iter::once(uuid).collect(),
            names: std::iter::once("privateplayer".to_owned()).collect(),
        };
        assert!(hidden.contains("PrivatePlayer"));
        assert!(hidden.contains(&uuid.to_string()));
        assert!(hidden.contains(&uuid.simple().to_string()));
        assert!(!hidden.contains("#PrivatePlayer"));
        for name in ["", "*", "@literal", "two words"] {
            assert!(!is_literal_score_holder(name));
        }
    }

    #[test]
    fn literal_names_parse_as_names() {
        for name in [
            "detectGen",
            "#temp",
            "$x",
            "map:counter",
            "*suffix",
            "日本語",
        ] {
            assert!(is_literal_score_holder(name));
            let input = format!("{name} objective");
            let mut reader = StringReader::new(&input);
            let Ok(ScoreHolder::Name(actual)) =
                ScoreHolderArgumentType::Multiple.parse(&mut reader)
            else {
                panic!("{name} must parse as a holder name");
            };
            assert_eq!(actual, name);
            assert_eq!(reader.remaining_part(), " objective");
        }
    }

    #[test]
    fn a_star_parses_as_the_wildcard() {
        let mut reader = StringReader::new("*");
        assert!(matches!(
            ScoreHolderArgumentType::Multiple.parse(&mut reader),
            Ok(ScoreHolder::Wildcard)
        ));
        assert_eq!(reader.remaining_length(), 0);
    }

    #[test]
    fn selectors_parse_as_selectors() {
        let mut reader = StringReader::new("@s");
        assert!(matches!(
            ScoreHolderArgumentType::Multiple.parse(&mut reader),
            Ok(ScoreHolder::Selector(_))
        ));
    }

    #[test]
    fn single_holder_rejects_selectors_that_can_select_multiple_entities() {
        for selector in ["@a", "@e", "@p[limit=2]"] {
            let mut reader = StringReader::new(selector);
            let error = ScoreHolderArgumentType::Single
                .parse(&mut reader)
                .err()
                .unwrap();
            assert!(error.is(&NOT_SINGLE_ENTITY_ERROR_TYPE));
            assert_eq!(reader.cursor(), selector.len());
        }
        for selector in ["@s", "@p", "@e[limit=1]", "#temp"] {
            assert!(
                ScoreHolderArgumentType::Single
                    .parse(&mut StringReader::new(selector))
                    .is_ok()
            );
        }
    }

    #[test]
    fn score_holder_suggestions_use_the_server_with_native_target_flags() {
        for (argument, expected_flags) in [
            (ScoreHolderArgumentType::Single, 0),
            (
                ScoreHolderArgumentType::Multiple,
                JavaClientArgumentType::SCORE_HOLDER_FLAG_ALLOW_MULTIPLE,
            ),
        ] {
            assert!(matches!(
                argument.client_side_parser(),
                JavaClientArgumentType::ScoreHolder { flags } if flags == expected_flags
            ));
            assert!(matches!(
                argument.override_suggestion_providers(),
                Some(SuggestionProviders::AskServer)
            ));
        }
    }

    #[test]
    fn empty_input_is_not_a_holder_name() {
        for input in ["", " objective"] {
            assert!(
                ScoreHolderArgumentType::Multiple
                    .parse(&mut StringReader::new(input))
                    .is_err()
            );
        }
    }
}

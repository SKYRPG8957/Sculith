use std::collections::BTreeSet;

use super::live_suggestions::{ValueKind, for_each_value};
use crate::command::argument_types::entity::ENTITY_SELECTOR_PERMISSION;
use crate::command::argument_types::entity_selector::option::{
    EntitySelectorOption, INAPPLICABLE_OPTION_ERROR_TYPE, UNKNOWN_OPTION_ERROR_TYPE,
};
use crate::command::argument_types::entity_selector::{
    EntitySelector, EntitySelectorPredicate, Order, PositionFunction, RotationType,
};
use crate::command::argument_types::tag_name::{
    is_bedrock_tag_word_character, quote_command_string, uses_bedrock_tag_syntax,
};
use crate::command::context::command_context::CommandContext;
use crate::command::context::string_range::StringRange;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::string_reader::StringReader;
use crate::command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use crate::command::suggestion::{Suggestion, SuggestionText};
use crate::command::{CommandSender, CommandSource};
use bitflags::bitflags;
use sculith_data::entity::EntityType;
use sculith_data::translation;
use sculith_util::GameMode;
use sculith_util::math::boundingbox::BoundingBox;
use sculith_util::math::bounds::{DoubleBounds, FloatDegreeBounds, IntBounds};
use sculith_util::math::vector2::Vector2;
use sculith_util::math::vector3::Vector3;
use sculith_util::text::TextComponent;
use uuid::Uuid;

pub const INVALID_NAME_OR_UUID_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_INVALID,
    translation::java::ARGUMENT_ENTITY_INVALID,
);

pub const UNKNOWN_SELECTOR_TYPE_ERROR_TYPE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_SELECTOR_UNKNOWN,
    translation::java::ARGUMENT_ENTITY_SELECTOR_UNKNOWN,
);

pub const SELECTORS_NOT_ALLOWED_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_SELECTOR_NOT_ALLOWED,
    translation::java::ARGUMENT_ENTITY_SELECTOR_NOT_ALLOWED,
);

pub const MISSING_SELECTOR_TYPE_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_SELECTOR_MISSING,
    translation::java::ARGUMENT_ENTITY_SELECTOR_MISSING,
);

pub const EXPECTED_END_OF_OPTIONS_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_OPTIONS_UNTERMINATED,
    translation::java::ARGUMENT_ENTITY_OPTIONS_UNTERMINATED,
);

pub const EXPECTED_OPTION_VALUE_ERROR_TYPE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ENTITY_OPTIONS_VALUELESS,
    translation::java::ARGUMENT_ENTITY_OPTIONS_VALUELESS,
);

bitflags! {
    /// A list of bit flags to set entity selector parser properties.
    /// These are supposed to be set by entity selector options.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Flags: u32 {
        /// Whether the execution of the selector is limited to the current world (dimension).
        const WORLD_LIMITED = 1 << 0;
        /// Whether the `name` option has been set.
        const NAME_EQUALS_SET = 1 << 1;
        /// Whether the `!name` option has been set.
        const NAME_NOT_EQUALS_SET = 1 << 2;
        /// Whether the `gamemode` option has been set.
        const GAMEMODE_EQUALS_SET = 1 << 3;
        /// Whether the `!gamemode` option has been set.
        const GAMEMODE_NOT_EQUALS_SET = 1 << 4;
        /// Whether the `team` option has been set.
        const TEAM_EQUALS_SET = 1 << 5;
        /// Whether the `!team` option has been set.
        const TEAM_NOT_EQUALS_SET = 1 << 6;
        /// Whether the `limit` option has been set.
        const LIMIT_SET = 1 << 7;
        /// Whether the `sort` option has been set.
        const SORT_SET = 1 << 8;
        /// Whether the `type` (entity type) option is inverted.
        const ENTITY_TYPE_INVERTED = 1 << 9;
        /// Whether the `scores` option has been set.
        const SCORES_SET = 1 << 10;
        /// Whether the `advancements` option has been set.
        const ADVANCEMENTS_SET = 1 << 11;
        const BEDROCK_TAG_SYNTAX = 1 << 12;
    }
}

/// A struct to parse an [`EntitySelector`].
///
/// * `'b` is the lifetime of the mutable reference to the [`StringReader`].
/// * `'a` is the lifetime of the [`StringReader`].
#[derive(Debug)]
pub struct EntitySelectorParser<'b, 'a> {
    pub reader: &'b mut StringReader<'a>,
    pub(crate) max_selected: i32,
    pub(crate) distance: Option<DoubleBounds>,
    pub(crate) experience_level: Option<IntBounds>,
    pub(crate) pos: Vector3<Option<f64>>,
    pub(crate) delta: Vector3<Option<f64>>,
    pub(crate) rotation: Vector2<Option<FloatDegreeBounds>>,
    predicates: Vec<EntitySelectorPredicate>,
    pub(crate) order: Order,
    player_name: Option<String>,
    entity_uuid: Option<Uuid>,
    pub(crate) entity_type: Option<&'static EntityType>,
    start_position: usize,

    allows_selector_variable: bool,
    uses_selector_variable: bool,
    includes_entities: bool,
    pub(crate) is_current_entity: bool,
    pub(crate) suggestions: EntitySelectorParserSuggestions,

    flags: Flags,
}

impl<'b, 'a> EntitySelectorParser<'b, 'a> {
    /// Constructs a new [`EntitySelectorParser`].
    ///
    /// # Arguments
    ///
    /// * `reader`: The [`StringReader`] to use while parsing the entity selector.
    /// * `allow_selectors`: Whether to allow selector variables (like `@s` or `@p`).
    pub fn new(reader: &'b mut StringReader<'a>, allow_selectors: bool) -> Self {
        Self {
            reader,
            max_selected: 0,
            distance: None,
            experience_level: None,
            pos: Vector3::default(),
            delta: Vector3::default(),
            rotation: Vector2::default(),
            predicates: vec![],
            order: Order::Arbitrary,
            player_name: None,
            entity_uuid: None,
            entity_type: None,
            start_position: 0,
            allows_selector_variable: allow_selectors,
            uses_selector_variable: false,
            includes_entities: false,
            is_current_entity: false,
            flags: Flags::empty(),
            suggestions: EntitySelectorParserSuggestions::Nothing,
        }
    }

    pub(crate) fn for_source(
        reader: &'b mut StringReader<'a>,
        allow_selectors: bool,
        source: Option<&CommandSource>,
    ) -> Self {
        let mut parser = Self::new(reader, allow_selectors);
        parser.set_flag(
            Flags::BEDROCK_TAG_SYNTAX,
            source.is_some_and(uses_bedrock_tag_syntax),
        );
        parser
    }

    fn selector(mut self) -> EntitySelector {
        // We finalize our predicates.
        if let Some(x) = self.rotation.x {
            self.predicates
                .push(EntitySelectorPredicate::Rotation(x, RotationType::Yaw));
        }
        if let Some(y) = self.rotation.y {
            self.predicates
                .push(EntitySelectorPredicate::Rotation(y, RotationType::Pitch));
        }
        if let Some(level) = self.experience_level {
            self.predicates
                .push(EntitySelectorPredicate::ExperienceLevel(level));
        }

        let bounding_box = self.bounding_box();
        let position_function = self.position_function();
        EntitySelector {
            max_selected: self.max_selected,
            includes_entities: self.includes_entities,
            predicates: self.predicates,
            distance: self.distance,
            position_function,
            bounding_box,
            order: self.order,
            is_current_entity: self.is_current_entity,
            player_name: self.player_name,
            entity_uuid: self.entity_uuid,
            entity_type: self.entity_type,
            uses_selector_variable: self.uses_selector_variable,
            is_world_limited: self.flags.contains(Flags::WORLD_LIMITED),
        }
    }

    fn bounding_box(&self) -> Option<BoundingBox> {
        if self.delta.x.is_some() || self.delta.y.is_some() || self.delta.z.is_some() {
            return Some(Self::create_bounding_box(Vector3::new(
                self.delta.x.unwrap_or(0.0),
                self.delta.y.unwrap_or(0.0),
                self.delta.z.unwrap_or(0.0),
            )));
        }
        let max = self.distance?.max()?;
        Some(BoundingBox::new(
            Vector3::new(-max, -max, -max),
            Vector3::new(max + 1.0, max + 1.0, max + 1.0),
        ))
    }

    const fn position_function(&self) -> PositionFunction {
        if self.pos.x.is_none() && self.pos.y.is_none() && self.pos.z.is_none() {
            PositionFunction::Identity
        } else {
            PositionFunction::OverrideWithParser(self.pos)
        }
    }

    pub(super) fn live_suggestion_bounds(
        &self,
        source_position: Vector3<f64>,
    ) -> (Vector3<f64>, Option<BoundingBox>) {
        let origin = self.position_function().apply(source_position);
        (
            origin,
            self.bounding_box().map(|bounds| bounds.shift(origin)),
        )
    }

    pub(super) fn live_suggestion_predicates(&self) -> &[EntitySelectorPredicate] {
        &self.predicates
    }

    fn create_bounding_box(pos: Vector3<f64>) -> BoundingBox {
        BoundingBox::new(
            Vector3::new(pos.x.min(0.0), pos.y.min(0.0), pos.z.min(0.0)),
            Vector3::new(
                pos.x.max(0.0) + 1.0,
                pos.y.max(0.0) + 1.0,
                pos.z.max(0.0) + 1.0,
            ),
        )
    }

    /// Limits the parsed selector's reach to players.
    pub const fn limit_to_players(&mut self) {
        self.entity_type = Some(&EntityType::PLAYER);
    }

    /// Tries to parse the selector from the provided [`StringReader`].
    pub fn parse(&mut self) -> Result<(), CommandSyntaxError> {
        self.start_position = self.reader.cursor();
        self.suggestions = EntitySelectorParserSuggestions::NameOrSelector;
        if self.reader.peek() == Some('@') {
            if !self.allows_selector_variable {
                return Err(SELECTORS_NOT_ALLOWED_ERROR_TYPE.create(self.reader));
            }
            self.reader.skip();
            self.parse_selector()?;
        } else {
            self.parse_name_or_uuid()?;
        }
        Ok(())
    }

    /// Tries to parse the selector from the provided [`StringReader`], and consumes
    /// itself in the process.
    pub fn parse_and_consume(mut self) -> Result<EntitySelector, CommandSyntaxError> {
        self.parse()?;
        Ok(self.selector())
    }

    fn parse_selector(&mut self) -> Result<(), CommandSyntaxError> {
        self.uses_selector_variable = true;
        self.suggestions = EntitySelectorParserSuggestions::Selector;
        let i = self.reader.cursor();
        let Some(char) = self.reader.read() else {
            return Err(MISSING_SELECTOR_TYPE_ERROR_TYPE.create(self.reader));
        };
        let mut add_alive_predicate = false;
        match char {
            'a' => {
                self.max_selected = i32::MAX;
                self.includes_entities = false;
                self.order = Order::Arbitrary;
                self.limit_to_players();
            }
            'e' => {
                self.max_selected = i32::MAX;
                self.includes_entities = true;
                self.order = Order::Arbitrary;
                add_alive_predicate = true;
            }
            'n' => {
                self.max_selected = 1;
                self.includes_entities = true;
                self.order = Order::Nearest;
                add_alive_predicate = true;
            }
            'p' => {
                self.max_selected = 1;
                self.includes_entities = false;
                self.order = Order::Nearest;
                self.limit_to_players();
            }
            'r' => {
                self.max_selected = 1;
                self.includes_entities = false;
                self.order = Order::Random;
                self.limit_to_players();
            }
            's' => {
                self.max_selected = 1;
                self.includes_entities = true;
                self.is_current_entity = true;
            }
            _ => {
                self.reader.set_cursor(i);
                let mut selector = "@".to_string();
                selector.push(char);
                return Err(UNKNOWN_SELECTOR_TYPE_ERROR_TYPE
                    .create(self.reader, TextComponent::text(selector)));
            }
        }
        if add_alive_predicate {
            self.predicates.push(EntitySelectorPredicate::IsAlive);
        }
        self.suggestions = EntitySelectorParserSuggestions::OpenOptions;
        if self.reader.peek() == Some('[') {
            self.reader.skip();
            self.parse_options()?;
        }
        Ok(())
    }

    fn parse_name_or_uuid(&mut self) -> Result<(), CommandSyntaxError> {
        if self.reader.can_read_char() {
            self.suggestions = EntitySelectorParserSuggestions::Name;
        }

        let i = self.reader.cursor();
        let string = self.reader.read_string()?;
        if let Ok(uuid) = string.parse() {
            // The string is a UUID.
            self.entity_uuid = Some(uuid);
            self.includes_entities = true;
        } else {
            // Check for a player name.
            if string.is_empty() || string.len() > 16 {
                self.reader.set_cursor(i);
                return Err(INVALID_NAME_OR_UUID_ERROR_TYPE.create(self.reader));
            }
            self.includes_entities = false;
            self.player_name = Some(string);
        }
        self.max_selected = 1;

        Ok(())
    }

    fn parse_options(&mut self) -> Result<(), CommandSyntaxError> {
        self.suggestions = EntitySelectorParserSuggestions::OptionsKeyOrClose;
        self.reader.skip_whitespace();
        while self.reader.can_read_char() && self.reader.peek() != Some(']') {
            self.reader.skip_whitespace();
            let i = self.reader.cursor();
            let string = self.reader.read_string()?;
            // Try to get the option.
            let option = string.parse::<EntitySelectorOption>();
            if let Ok(option) = option {
                if !option.can_use(self) {
                    return Err(INAPPLICABLE_OPTION_ERROR_TYPE
                        .create(self.reader, TextComponent::text(string)));
                }
                // Now, we start parsing the option.
                self.reader.skip_whitespace();
                if self.reader.peek() != Some('=') {
                    self.reader.set_cursor(i);
                    return Err(EXPECTED_OPTION_VALUE_ERROR_TYPE
                        .create(self.reader, TextComponent::text(string)));
                }
                self.reader.skip();
                self.reader.skip_whitespace();
                self.suggestions = EntitySelectorParserSuggestions::Nothing;
                option.modify_parser(self)?;
                let end = self.reader.cursor();
                self.reader.skip_whitespace();
                self.suggestions = match self.suggestions {
                    EntitySelectorParserSuggestions::LiveValue { kind, start, .. }
                        if !self.reader.can_read_char() && end == self.reader.cursor() =>
                    {
                        EntitySelectorParserSuggestions::LiveValue {
                            kind,
                            start,
                            end: Some(end),
                        }
                    }
                    _ => EntitySelectorParserSuggestions::OptionsNextOrClose,
                };
                if let Some(peeked) = self.reader.peek() {
                    if peeked != ',' {
                        if peeked != ']' {
                            return Err(EXPECTED_END_OF_OPTIONS_ERROR_TYPE.create(self.reader));
                        }
                        break;
                    }
                    self.reader.skip();
                    self.suggestions = EntitySelectorParserSuggestions::OptionsKey;
                }
            } else {
                self.reader.set_cursor(i);
                return Err(
                    UNKNOWN_OPTION_ERROR_TYPE.create(self.reader, TextComponent::text(string))
                );
            }
        }
        if self.reader.can_read_char() {
            self.reader.skip();
            self.suggestions = EntitySelectorParserSuggestions::Nothing;
            Ok(())
        } else {
            Err(EXPECTED_END_OF_OPTIONS_ERROR_TYPE.create(self.reader))
        }
    }

    /// Adds a single predicate to this parser.
    pub fn add_predicate(&mut self, predicate: EntitySelectorPredicate) {
        self.predicates.push(predicate);
    }

    /// Returns whether this parser's current cursor state tells that the
    /// currently-parsed entity selector option is inverted.
    ///
    /// This method also skips whitespace when required.
    pub fn consume_inverted_start(&mut self) -> bool {
        self.reader.skip_whitespace();
        if self.reader.peek() == Some('!') {
            self.reader.skip();
            self.reader.skip_whitespace();
            true
        } else {
            false
        }
    }

    /// Returns whether this parser's current cursor state tells that the
    /// currently-parsed entity selector option is a tag.
    ///
    /// This method also skips whitespace when required.
    pub fn consume_tag_start(&mut self) -> bool {
        self.reader.skip_whitespace();
        if self.reader.peek() == Some('#') {
            self.reader.skip();
            self.reader.skip_whitespace();
            true
        } else {
            false
        }
    }

    /// Sets a flag of this parser for options.
    pub fn set_flag(&mut self, flag: Flags, value: bool) {
        self.flags.set(flag, value);
    }

    /// Returns whether a flag is set for this parser for options.
    #[must_use]
    pub const fn has_flag(&self, flag: Flags) -> bool {
        self.flags.contains(flag)
    }

    /// Sets this parse to not include non-player entities.
    pub const fn set_includes_entities(&mut self, value: bool) {
        self.includes_entities = value;
    }

    pub(super) const fn includes_entities(&self) -> bool {
        self.includes_entities
    }

    /// Fills the given builder with suggestions.
    pub fn fill_suggestions(
        &self,
        builder: &SuggestionsBuilder,
        names: impl FnOnce(SuggestionsBuilder) -> SuggestionsBuilder,
    ) -> Suggestions {
        self.fill_suggestions_from_source(builder, names, None)
    }

    fn fill_suggestions_from_source(
        &self,
        builder: &SuggestionsBuilder,
        names: impl FnOnce(SuggestionsBuilder) -> SuggestionsBuilder,
        source: Option<&CommandSource>,
    ) -> Suggestions {
        self.suggestions.fill_suggestions(
            builder.create_offset(self.reader.cursor()),
            names,
            self,
            source,
        )
    }
}

#[derive(Copy, Clone, Default, Debug)]
pub(crate) enum EntitySelectorParserSuggestions {
    #[default]
    Nothing,

    Selector,
    OpenOptions,
    OptionsKeyOrClose,
    Name,
    OptionsKey,
    OptionsNextOrClose,
    NameOrSelector,
    Sort,
    Gamemode,
    Type,
    LiveValue {
        kind: ValueKind,
        start: usize,
        end: Option<usize>,
    },
    ScoresOpen,
    ScoresNextOrClose,
}

impl EntitySelectorParserSuggestions {
    pub fn fill_suggestions(
        self,
        mut builder: SuggestionsBuilder,
        names: impl FnOnce(SuggestionsBuilder) -> SuggestionsBuilder,
        parser: &EntitySelectorParser,
        source: Option<&CommandSource>,
    ) -> Suggestions {
        match self {
            Self::Nothing => {}
            Self::Selector => {
                let mut sub = builder.create_offset(builder.start.saturating_sub(1));
                sub = Self::fill_selector_suggestions(sub);
                builder = builder.append(sub);
            }
            Self::OpenOptions => {
                builder = builder.suggest("[");
            }
            Self::OptionsKeyOrClose => {
                builder = builder.filter_and_suggest(&["]"]);
                builder = EntitySelectorOption::suggest_names(parser, builder);
            }
            Self::Name => {
                let mut sub = builder.create_offset(parser.start_position);
                sub = names(sub);
                builder = builder.append(sub);
            }
            Self::OptionsKey => builder = EntitySelectorOption::suggest_names(parser, builder),
            Self::OptionsNextOrClose => {
                builder = builder.suggest(",");
                builder = builder.suggest("]");
            }
            Self::NameOrSelector => {
                builder = names(builder);
                if parser.allows_selector_variable {
                    builder = Self::fill_selector_suggestions(builder);
                }
            }
            Self::Sort => {
                builder =
                    builder.filter_and_suggest(&["nearest", "furthest", "random", "arbitrary"]);
            }
            Self::Type => builder = EntitySelectorOption::suggest_types(parser, builder),
            Self::LiveValue { kind, start, end } => {
                return live_value_suggestions(&builder, parser, source, kind, start, end);
            }
            Self::ScoresOpen => builder = builder.filter_and_suggest(&["{"]),
            Self::ScoresNextOrClose => builder = builder.filter_and_suggest(&[",", "}"]),
            Self::Gamemode => {
                let mut prefix = builder.remaining_lowercase();
                let mut add_normal = !parser.has_flag(Flags::GAMEMODE_NOT_EQUALS_SET);
                let mut add_inverted = true;

                if !prefix.is_empty() {
                    // ! is an ASCII character, so this is fine.
                    if prefix.as_bytes()[0] == b'!' {
                        add_normal = false;
                        prefix = &prefix[1..];
                    } else {
                        add_inverted = false;
                    }
                }

                let mut suggestions: Vec<SuggestionText> =
                    Vec::with_capacity(GameMode::VALUES.len() * 2);
                for gamemode in GameMode::VALUES {
                    if gamemode.name().starts_with(prefix) {
                        if add_inverted {
                            suggestions.push(format!("!{}", gamemode.name()).into());
                        }
                        if add_normal {
                            suggestions.push(gamemode.name().into());
                        }
                    }
                }
                for suggestion in suggestions {
                    builder = builder.suggest(suggestion);
                }
            }
        }

        builder.build()
    }

    fn fill_selector_suggestions(mut builder: SuggestionsBuilder) -> SuggestionsBuilder {
        builder = builder.suggest_with_tooltip(
            "@p",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_NEARESTPLAYER,
                translation::java::ARGUMENT_ENTITY_SELECTOR_NEARESTPLAYER,
                [],
            ),
        );
        builder = builder.suggest_with_tooltip(
            "@a",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_ALLPLAYERS,
                translation::java::ARGUMENT_ENTITY_SELECTOR_ALLPLAYERS,
                [],
            ),
        );
        builder = builder.suggest_with_tooltip(
            "@r",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_RANDOMPLAYER,
                translation::java::ARGUMENT_ENTITY_SELECTOR_RANDOMPLAYER,
                [],
            ),
        );
        builder = builder.suggest_with_tooltip(
            "@s",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_SELF,
                translation::java::ARGUMENT_ENTITY_SELECTOR_SELF,
                [],
            ),
        );
        builder = builder.suggest_with_tooltip(
            "@e",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_ALLENTITIES,
                translation::java::ARGUMENT_ENTITY_SELECTOR_ALLENTITIES,
                [],
            ),
        );
        builder = builder.suggest_with_tooltip(
            "@n",
            TextComponent::translate_cross(
                translation::java::ARGUMENT_ENTITY_SELECTOR_NEARESTENTITY,
                translation::java::ARGUMENT_ENTITY_SELECTOR_NEARESTENTITY,
                [],
            ),
        );
        builder
    }

    pub fn list_suggestions(
        context: &CommandContext<'_>,
        suggestions_builder: &SuggestionsBuilder,
    ) -> Suggestions {
        let mut reader = StringReader::new(suggestions_builder.input.as_str());
        reader.set_cursor(suggestions_builder.start);
        let source = context.source.as_ref();
        let mut parser = EntitySelectorParser::for_source(
            &mut reader,
            source.has_permission(ENTITY_SELECTOR_PERMISSION),
            Some(source),
        );

        let _ = parser.parse();

        parser.fill_suggestions_from_source(
            suggestions_builder,
            |mut suggestions| {
                if let Some(server) = &source.server {
                    for world in server.worlds.load().iter() {
                        for player in world.players.load().iter() {
                            let visible = match &source.output {
                                CommandSender::Player(requester) => {
                                    requester.can_see_player(&player.gameprofile.id)
                                }
                                _ => true,
                            };
                            if visible {
                                suggestions = suggestions
                                    .filter_and_suggest_one(player.gameprofile.name.clone());
                            }
                        }
                    }
                }
                suggestions
            },
            Some(source),
        )
    }
}

fn live_value_suggestions(
    builder: &SuggestionsBuilder,
    parser: &EntitySelectorParser,
    source: Option<&CommandSource>,
    kind: ValueKind,
    start: usize,
    end: Option<usize>,
) -> Suggestions {
    let raw = &builder.input[start..];
    let (negated, prefix) = raw
        .strip_prefix('!')
        .map_or((false, raw), |prefix| (true, prefix.trim_start()));
    let objective = matches!(kind, ValueKind::Objective);
    if objective && negated {
        return Suggestions::empty();
    }
    let is_name = matches!(kind, ValueKind::Name);
    let bedrock_tag_syntax =
        matches!(kind, ValueKind::Tag) && parser.has_flag(Flags::BEDROCK_TAG_SYNTAX);
    let can_quote = is_name || bedrock_tag_syntax;
    let quote = prefix.chars().next().filter(|&character| {
        (is_name && StringReader::is_allowed_as_quoted_string_start_end(character))
            || (bedrock_tag_syntax && character == '"')
    });
    let lowercase_prefix = prefix.to_lowercase();
    let mut values = BTreeSet::new();
    if let Some(source) = source {
        for_each_value(source, parser, kind, |name| {
            if name.is_empty() && !is_name {
                return;
            }
            let unquoted = !name.is_empty()
                && name.chars().all(if bedrock_tag_syntax {
                    is_bedrock_tag_word_character
                } else {
                    StringReader::is_allowed_in_unquoted_string
                });
            if !can_quote && !unquoted {
                return;
            }
            let value = if let Some(quote) = quote {
                let escaped = quote_command_string(name, quote);
                if !starts_with_lowercase(&escaped, &lowercase_prefix) {
                    return;
                }
                escaped
            } else {
                if !starts_with_lowercase(name, &lowercase_prefix) {
                    return;
                }
                if unquoted {
                    name.to_owned()
                } else {
                    quote_command_string(name, '"')
                }
            };
            if objective {
                values.insert(format!("{value}="));
            } else if negated {
                values.insert(format!("!{value}"));
            } else {
                if raw.is_empty() {
                    values.insert(format!("!{value}"));
                }
                values.insert(value);
            }
        });
    }
    values.remove(raw);

    if end == Some(builder.input.len()) {
        if values.is_empty() {
            return builder
                .create_offset(builder.input.len())
                .suggest(",")
                .suggest("]")
                .build();
        }
        values.insert(format!("{raw},"));
        values.insert(format!("{raw}]"));
    } else if objective && raw.is_empty() {
        values.insert("}".to_owned());
    }
    if values.is_empty() {
        return Suggestions::empty();
    }
    let range = StringRange::between(start, builder.input.len());
    Suggestions::new(
        range,
        values
            .into_iter()
            .map(|value| Suggestion::without_tooltip(range, value))
            .collect(),
    )
}

fn starts_with_lowercase(value: &str, prefix: &str) -> bool {
    if value.is_ascii() {
        value
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    } else {
        value.to_lowercase().starts_with(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::{CommandSource, EntitySelectorParser, EntitySelectorPredicate};
    use crate::command::string_reader::StringReader;
    use crate::command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
    use sculith_data::entity::EntityType;

    fn parse(selector: &str) -> bool {
        let mut reader = StringReader::new(selector);
        EntitySelectorParser::new(&mut reader, true)
            .parse_and_consume()
            .is_ok()
    }

    #[test]
    fn parse_entity_type_with_namespace() {
        assert!(parse("@e[type=iron_golem]"));
        assert!(parse("@e[type=minecraft:iron_golem]"));
        assert!(parse("@e[type=!minecraft:iron_golem]"));
        assert!(!parse("@e[type=example:iron_golem]"));
        assert!(!parse("@e[type=minecraft:not_an_entity]"));
    }

    #[test]
    fn parse_predicate_option() {
        assert!(parse("@e[predicate=minecraft:tool/can_shear]"));
        assert!(parse("@e[predicate=!minecraft:tool/can_shear]"));
    }

    #[test]
    fn shared_tag_selectors_parse_the_stored_name_and_negation() {
        let source = CommandSource::dummy();
        for (input, name, inverted) in [
            ("@e[tag=sky:광맥✨]", "sky:광맥✨", false),
            (r#"@e[tag="two words"]"#, "two words", false),
            (r#"@e[tag=! "two words",x=0]"#, "two words", true),
            (r#"@e[tag="!literal"]"#, "!literal", false),
            (r#"@e[tag="a\"b\\c"]"#, "a\"b\\c", false),
            ("@e[tag=]", "", false),
            (r#"@e[tag=!""]"#, "", true),
        ] {
            let mut reader = StringReader::new(input);
            let mut parser = EntitySelectorParser::for_source(&mut reader, true, Some(&source));
            assert!(parser.parse().is_ok(), "{input}");
            assert!(!parser.reader.can_read_char(), "{input}");
            assert!(
                parser.predicates.iter().any(|predicate| matches!(
                    predicate,
                    EntitySelectorPredicate::Tag(tag, negate) if tag == name && *negate == inverted
                )),
                "{input}"
            );
        }

        for input in [
            "@e[tag=two words]",
            "@e[tag='single']",
            "@e[tag=raw%percent]",
        ] {
            let mut reader = StringReader::new(input);
            assert!(
                EntitySelectorParser::for_source(&mut reader, true, Some(&source))
                    .parse_and_consume()
                    .is_err(),
                "{input}"
            );
        }
        assert!(parse("@e[tag=ordinary]"));
        assert!(!parse("@e[tag=sky:광맥]"));
        assert!(!parse(r#"@e[tag="two words"]"#));
    }

    fn suggestions(input: &str) -> Suggestions {
        let mut reader = StringReader::new(input);
        let mut parser = EntitySelectorParser::new(&mut reader, true);
        let _ = parser.parse();
        parser.fill_suggestions(&SuggestionsBuilder::new(input, 0), std::convert::identity)
    }

    #[test]
    fn completes_selector_keys_and_score_map_syntax_at_the_cursor() {
        for (input, offset, values) in [
            ("@e[na", 3, &["name="][..]),
            ("@e[scores=", 10, &["{"][..]),
            ("@e[scores={", 11, &["}"][..]),
            ("@e[scores={kills=-1..", 21, &[",", "}"][..]),
            ("@e[scores={kills=-1..}", 22, &[",", "]"][..]),
        ] {
            let listed = suggestions(input);
            assert_eq!(listed.range.start, offset, "{input}");
            assert_eq!(listed.range.end, input.len(), "{input}");
            assert_eq!(
                listed
                    .suggestions
                    .iter()
                    .map(|suggestion| suggestion.text.cached_text().as_str())
                    .collect::<Vec<_>>(),
                values,
                "{input}",
            );
        }
    }

    #[test]
    fn suggests_all_selectable_types_including_players() {
        let listed = suggestions("@e[type=");
        assert_eq!(listed.suggestions.len(), EntityType::ALL.len() * 2);
        assert!(
            listed
                .suggestions
                .iter()
                .any(|suggestion| { suggestion.text.cached_text() == "minecraft:player" })
        );
    }

    #[test]
    fn suggests_type_prefixes_and_respects_existing_negation() {
        for input in ["@e[type=zo", "@e[type=minecraft:zo"] {
            let listed = suggestions(input);
            assert_eq!(listed.range.start, "@e[type=".len());
            assert_eq!(listed.range.end, input.len());
            assert!(
                listed
                    .suggestions
                    .iter()
                    .any(|suggestion| { suggestion.text.cached_text() == "minecraft:zombie" })
            );
        }
        let inverted = suggestions("@e[type=!zombie,type=");
        assert_eq!(inverted.suggestions.len(), EntityType::ALL.len());
        assert!(
            inverted
                .suggestions
                .iter()
                .all(|suggestion| { suggestion.text.cached_text().starts_with("!minecraft:") })
        );
        let prefix = suggestions("@e[type=!minecraft:zo");
        assert!(
            prefix
                .suggestions
                .iter()
                .any(|suggestion| { suggestion.text.cached_text() == "!minecraft:zombie" })
        );
        assert!(suggestions("@e[type=other:zo").is_empty());
        assert!(suggestions("@e[type=#minecraft:").is_empty());
    }
}

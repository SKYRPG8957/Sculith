use std::sync::LazyLock;

use sculith_data::sound::event_paths;
use sculith_protocol::java::client::play::SuggestionProviders;
use sculith_util::identifier::Identifier;

use crate::{
    argument_types::{
        FromStringReader,
        argument_type::{ArgumentType, JavaClientArgumentType},
        identifier::IdentifierArgumentType,
        registry_choices::{identifiers, suggest_registry},
    },
    context::command_context::CommandContext,
    errors::command_syntax_error::CommandSyntaxError,
    source::CommandSource,
    string_reader::StringReader,
    suggestion::suggestions::{Suggestions, SuggestionsBuilder},
};

static SOUND_EVENT_CHOICES: LazyLock<Vec<String>> = LazyLock::new(|| identifiers(event_paths()));

/// Returns the built-in sound identifiers and their unqualified aliases.
#[must_use]
pub fn sound_event_choices() -> &'static [String] {
    &SOUND_EVENT_CHOICES
}

/// Parses a sound identifier, including events defined by client resource packs.
pub struct SoundEventArgumentType;

impl<S: CommandSource> ArgumentType<S> for SoundEventArgumentType {
    type Item = Identifier;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        Identifier::from_reader(reader)
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::ResourceLocation
    }

    fn override_suggestion_providers(&self) -> Option<SuggestionProviders> {
        Some(SuggestionProviders::AvailableSounds)
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        suggest_registry(builder, sound_event_choices())
    }
}

impl SoundEventArgumentType {
    pub fn get<S: CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<Identifier, CommandSyntaxError> {
        IdentifierArgumentType::get(context, name)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        argument_builder::{ArgumentBuilder, CommandArgumentBuilder, RequiredArgumentBuilder},
        node::dispatcher::CommandDispatcher,
        source::DummySource,
    };

    #[test]
    fn offers_the_entire_sound_registry_and_uses_java_client_sound_suggestions() {
        let expected = (sculith_data::sound::Sound::NAMES.len() + 59) * 2;
        let names = sound_event_choices();
        assert_eq!(names.len(), expected);
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        for name in event_paths() {
            assert!(
                names
                    .binary_search_by(|value| value.as_str().cmp(name))
                    .is_ok()
            );
            assert!(names.binary_search(&format!("minecraft:{name}")).is_ok());
        }

        let argument = SoundEventArgumentType;
        assert!(matches!(
            ArgumentType::<DummySource>::client_side_parser(&argument),
            JavaClientArgumentType::ResourceLocation
        ));
        assert!(matches!(
            ArgumentType::<DummySource>::override_suggestion_providers(&argument),
            Some(SuggestionProviders::AvailableSounds)
        ));
    }

    #[test]
    fn dispatcher_suggests_names_and_parser_accepts_custom_sound_ids() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("playsound", "Sound event test").then(
                RequiredArgumentBuilder::new("sound", SoundEventArgumentType),
            ),
        );

        let source = DummySource::dummy();
        for (prefix, expected) in [
            ("block.red_shrub.br", "block.red_shrub.break"),
            ("entity.frostbite.a", "entity.frostbite.ambient"),
            ("minecraft:block.ice.a", "minecraft:block.ice.ambient"),
            (
                "minecraft:block.red_shrub.br",
                "minecraft:block.red_shrub.break",
            ),
        ] {
            let suggestions = dispatcher.suggest(&format!("playsound {prefix}"), &source);
            assert!(suggestions.iter().any(|entry| entry.suggestion == expected));
        }

        let mut reader = StringReader::new("custom:block.red_shrub.break");
        assert_parse_ok_reset!(reader, SoundEventArgumentType);
    }
}

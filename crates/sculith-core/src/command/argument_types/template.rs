use sculith_command::argument_types::FromStringReader;
use sculith_command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use sculith_command::context::command_context::CommandContext;
use sculith_command::errors::command_syntax_error::CommandSyntaxError;
use sculith_command::source::CommandSource;
use sculith_command::string_reader::StringReader;
use sculith_command::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use sculith_protocol::java::client::play::SuggestionProviders;
use sculith_util::identifier::Identifier;

pub struct TemplateNameArgumentType;

/// Template names that the placement command can resolve in the default namespace.
pub(crate) fn placeable_template_names() -> impl Iterator<Item = &'static str> {
    sculith_world::generation::structure::template::all_template_names()
        .iter()
        .copied()
        .filter(|name| name.starts_with("minecraft:"))
}

impl<S: CommandSource> ArgumentType<S> for TemplateNameArgumentType {
    type Item = String;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let identifier = Identifier::from_reader(reader)?;
        Ok(identifier.path().to_string())
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        builder
            .filter_and_suggest_lowercase(placeable_template_names())
            .build()
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::ResourceLocation
    }

    fn override_suggestion_providers(&self) -> Option<SuggestionProviders> {
        Some(SuggestionProviders::AskServer)
    }

    fn examples(&self) -> Vec<String> {
        vec!["igloo/top".to_string()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_command::{
        CommandDispatcher,
        argument_builder::{ArgumentBuilder, CommandArgumentBuilder, RequiredArgumentBuilder},
        source::DummySource,
    };

    #[test]
    fn completion_uses_the_placement_registry_names() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("place_template", "Place a structure template").then(
                RequiredArgumentBuilder::new("template", TemplateNameArgumentType),
            ),
        );
        let source = DummySource::dummy();
        let all = dispatcher.suggest_with_range("place_template minecraft:", &source);
        assert_eq!(all.suggestions.len(), placeable_template_names().count());
        for suggestion in all.suggestions {
            let name = suggestion.text.cached_text();
            assert!(sculith_data::structure_template::get_structure_template(name).is_some());
        }
        let prefix = dispatcher.suggest_with_range("place_template minecraft:igloo/", &source);
        assert!(
            prefix
                .suggestions
                .iter()
                .any(|suggestion| { suggestion.text.cached_text() == "minecraft:igloo/top" })
        );
    }
}

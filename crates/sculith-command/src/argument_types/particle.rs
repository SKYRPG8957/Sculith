use std::sync::LazyLock;

use crate::argument_types::FromStringReader;
use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};
use sculith_data::particle::Particle;
use sculith_data::translation;
use sculith_util::identifier::Identifier;
use sculith_util::text::TextComponent;

pub const ERROR_UNKNOWN_PARTICLE: CommandErrorType<1> = CommandErrorType::new(
    translation::java::PARTICLE_NOTFOUND,
    translation::bedrock::COMMANDS_PARTICLE_NOTFOUND,
);

static PARTICLE_NAMES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    (0..=u16::MAX)
        .filter_map(Particle::from_id)
        .map(|particle| particle.to_name())
        .collect()
});

pub struct ParticleArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ParticleArgumentType {
    type Item = Particle;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let identifier = Identifier::from_reader(reader)?;
        Particle::from_name(identifier.path())
            .or_else(|| Particle::from_name(&identifier.to_string()))
            .ok_or_else(|| {
                ERROR_UNKNOWN_PARTICLE.create(reader, TextComponent::text(identifier.to_string()))
            })
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::Particle
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "foo".to_string(),
            "foo:bar".to_string(),
            "particle".to_string(),
        ]
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        if builder.remaining().contains(':') {
            builder
                .filter_and_suggest_iter(
                    PARTICLE_NAMES
                        .iter()
                        .map(|name| format!("minecraft:{name}")),
                )
                .build()
        } else {
            builder.filter_and_suggest(&PARTICLE_NAMES).build()
        }
    }
}

impl ParticleArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<Particle, CommandSyntaxError> {
        Ok(*context.get_argument::<Particle>(name)?)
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
    fn suggestions_include_new_entries_and_use_parseable_names() {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("particle", "Particle test")
                .then(RequiredArgumentBuilder::new("name", ParticleArgumentType)),
        );

        let source = DummySource::dummy();
        for (prefix, expected) in [
            ("angry_v", "angry_villager"),
            ("block_cr", "block_crumble"),
            ("firef", "firefly"),
            ("sulfur_c", "sulfur_cube_goo"),
            ("minecraft:sulfur_c", "minecraft:sulfur_cube_goo"),
        ] {
            let suggestions = dispatcher.suggest(&format!("particle {prefix}"), &source);
            assert!(suggestions.iter().any(|entry| entry.suggestion == expected));
            let mut reader = StringReader::new(expected);
            assert_parse_ok_reset!(reader, ParticleArgumentType);
        }
    }
}

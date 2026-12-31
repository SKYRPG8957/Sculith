mod bedrock;
mod options;
pub use options::{ParticleInput, ParticleOptions};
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

/// Shared command suggestions. Eleven native names also occur in Java.
#[must_use]
pub fn particle_names() -> &'static [&'static str] {
    static NAMES: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
        let mut names: Vec<_> = (0..=u16::MAX)
            .map_while(Particle::from_id)
            .map(|particle| particle.to_name())
            .chain(bedrock::NAMES.iter().map(|&(name, _)| name))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    &NAMES
}

pub struct ParticleArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ParticleArgumentType {
    type Item = ParticleInput;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let identifier = Identifier::from_reader(reader)?;
        let error = |reader: &StringReader| {
            ERROR_UNKNOWN_PARTICLE.create(reader, TextComponent::text(identifier.to_string()))
        };
        if identifier.namespace() != "minecraft" {
            return Err(error(reader));
        }
        let (kind, options, bedrock_name) =
            if let Some(tag) = super::block::parse_nbt_compound(reader)? {
                // SNBT always selects Java semantics, including for shared
                // names such as falling_dust that require a typed block.
                let kind = Particle::from_name(identifier.path()).ok_or_else(|| error(reader))?;
                let values = ParticleOptions::parse(kind, &tag).ok_or_else(|| error(reader))?;
                (kind, values, None)
            } else if let Some((name, fallback)) = bedrock::lookup(identifier.path()) {
                (fallback, ParticleOptions::Plain, Some(name))
            } else {
                let kind = Particle::from_name(identifier.path()).ok_or_else(|| error(reader))?;
                (kind, ParticleOptions::Plain, None)
            };
        Ok(ParticleInput {
            kind,
            bedrock_name,
            options,
        })
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::Particle
    }

    fn examples(&self) -> Vec<String> {
        vec![
            "flame".to_string(),
            "minecraft:freezing".to_string(),
            "dust{color:[1.0,0.0,0.0],scale:1.0}".to_string(),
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
                    particle_names()
                        .iter()
                        .map(|name| format!("minecraft:{name}")),
                )
                .build()
        } else {
            builder.filter_and_suggest(particle_names()).build()
        }
    }
}

impl ParticleArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<Particle, CommandSyntaxError> {
        Ok(Self::get_input(context, name)?.kind)
    }

    pub fn get_input<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<ParticleInput, CommandSyntaxError> {
        context.get_argument::<ParticleInput>(name).cloned()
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

    fn parsed(input: &str) -> Option<ParticleInput> {
        let mut reader = StringReader::new(input);
        let parsed = ArgumentType::<DummySource>::parse(&ParticleArgumentType, &mut reader).ok()?;
        (!reader.can_read_char()).then_some(parsed)
    }

    #[test]
    fn suggestions_are_unique_and_every_native_name_keeps_its_identity() -> Result<(), &'static str>
    {
        let names = particle_names();
        assert_eq!(bedrock::NAMES.len(), 194);
        assert_eq!(names.len(), 129 + 194 - 11);
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        for &(name, fallback) in bedrock::NAMES {
            assert!(names.binary_search(&name).is_ok());
            let input = parsed(&format!("minecraft:{name}")).ok_or("unknown particle")?;
            assert_eq!(input.kind, fallback);
            assert_eq!(input.bedrock_name, Some(name));
            if let Some(kind) = Particle::from_name(name) {
                assert_eq!(kind, fallback);
            }
        }
        let block =
            parsed(r#"falling_dust{block_state:"minecraft:stone"}"#).ok_or("missing block")?;
        assert!(block.bedrock_name.is_none());
        assert!(matches!(block.options, ParticleOptions::Block(_)));
        Ok(())
    }

    #[test]
    fn accepts_structured_options_and_bedrock_names_without_losing_the_type() {
        use sculith_data::{Block, item::Item};
        assert!(matches!(
            parsed("minecraft:heart_particle"),
            Some(ParticleInput {
                kind: Particle::Heart,
                options: ParticleOptions::Plain,
                bedrock_name: Some("heart_particle")
            })
        ));
        assert!(matches!(
            parsed("minecraft:freezing"),
            Some(ParticleInput {
                kind: Particle::Freezing,
                options: ParticleOptions::Plain,
                bedrock_name: None
            })
        ));
        assert!(matches!(
            parsed(r#"block{block_state:"minecraft:diamond_block"}"#).map(|p|p.options),
            Some(ParticleOptions::Block(id)) if id==Block::DIAMOND_BLOCK.default_state.id
        ));
        for input in [
            r#"item{item:"minecraft:diamond"}"#,
            r#"item{item:{id:"minecraft:diamond"}}"#,
        ] {
            assert!(matches!(
                parsed(input).map(|p|p.options),
                Some(ParticleOptions::Item(stack)) if stack.item.id==Item::DIAMOND.id && stack.item_count==1
            ));
        }
        assert!(matches!(
            parsed("dust{color:[1.0,0.0,0.0],scale:1.0}").map(|p| p.options),
            Some(ParticleOptions::Dust {
                from: -65536,
                to: None,
                scale: 1.0
            })
        ));
        assert!(matches!(
            parsed("dragon_breath{power:0.5}").map(|p| p.options),
            Some(ParticleOptions::Scalar(0.5))
        ));
        assert!(matches!(
            parsed("current_down{radius:0.75}").map(|p| p.options),
            Some(ParticleOptions::Scalar(0.75))
        ));
    }

    #[test]
    fn preserves_item_templates_and_state_properties() -> Result<(), &'static str> {
        use sculith_data::{Block, item::Item};
        let parsed_item=parsed(r#"item{item:{id:"minecraft:diamond",count:3,components:{"minecraft:custom_name":"Stone"}}}"#)
            .ok_or("missing item")?;
        let ParticleOptions::Item(stack) = parsed_item.options else {
            return Err("wrong particle");
        };
        assert_eq!(stack.item.id, Item::DIAMOND.id);
        assert_eq!(stack.item_count, 3);
        assert_eq!(stack.patch.len(), 1);
        let parsed_block =
            parsed(r#"block{block_state:{id:"minecraft:oak_log",properties:{axis:"x"}}}"#)
                .ok_or("missing block")?;
        let ParticleOptions::Block(state) = parsed_block.options else {
            return Err("wrong block");
        };
        assert_ne!(state, Block::OAK_LOG.default_state.id);
        assert!(matches!(
            parsed(r#"block{block_state:{id:"minecraft:oak_log",properties:{axis:"invalid"}}}"#)
                .map(|p| p.options),
            Some(ParticleOptions::Block(id)) if id==Block::OAK_LOG.default_state.id
        ));
        Ok(())
    }

    #[test]
    fn color_and_delay_use_the_codec_for_the_selected_particle() {
        assert!(matches!(
            parsed("entity_effect{color:[1.0,0.5,0.0,0.5]}").map(|p| p.options),
            Some(ParticleOptions::Color(0x7fff_7f00))
        ));
        assert!(matches!(
            parsed("shriek{delay:-1}").map(|p| p.options),
            Some(ParticleOptions::Delay(-1))
        ));
    }

    #[test]
    fn invalid_options_cannot_turn_into_optionless_particle_packets() {
        for input in [
            "example:flame",
            r#"block{block_state:"minecraft:no_such_block"}"#,
            r#"block{block_state:{Name:"minecraft:oak_log",Properties:{axis:"no"}}}"#,
            r#"item{item:"minecraft:air"}"#,
            "dust{color:[1.0,0.5],scale:1.0}",
            "dust{color:[1.0,0.5,2.0],scale:1.0}",
            "entity_effect{color:[0.0,1.0,0.0]}",
            "current_down{radius:-1.0}",
            "bubble_column_up{pop_chance:1.1}",
            "geyser{water_blocks:0}",
            r#"item{item:{id:"minecraft:diamond",count:0}}"#,
            r#"item{item:{id:"minecraft:diamond",components:42}}"#,
            "trail{target:[2.0,4.0,8.0],color:31,duration:0}",
            "trail{target:[2.0,4.0],color:31,duration:2}",
            "current_down{}",
        ] {
            assert!(parsed(input).is_none(), "{input}");
        }
    }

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
            ("freez", "freezing"),
            ("minecraft:heart_p", "minecraft:heart_particle"),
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

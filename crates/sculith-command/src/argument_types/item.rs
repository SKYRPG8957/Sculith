use sculith_data::data_component::DataComponent;
use sculith_data::data_component_impl::{DataComponentImpl, read_data};
use sculith_data::item::Item;
use sculith_data::item_stack::ItemStack;
use sculith_data::translation;
use sculith_util::identifier::Identifier;
use sculith_util::text::TextComponent;

use crate::argument_types::FromStringReader;
use crate::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::argument_types::registry_choices::{item_identifiers, suggest_registry};
use crate::context::command_context::CommandContext;
use crate::errors::command_syntax_error::CommandSyntaxError;
use crate::errors::error_types::CommandErrorType;
use crate::snbt::SnbtParser;
use crate::string_reader::StringReader;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

pub const ERROR_UNKNOWN_ITEM: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENT_ITEM_ID_INVALID,
    translation::java::ARGUMENT_ITEM_ID_INVALID,
);
pub const ERROR_UNKNOWN_COMPONENT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_UNKNOWN,
    translation::java::ARGUMENTS_ITEM_COMPONENT_UNKNOWN,
);
pub const ERROR_MALFORMED_COMPONENT: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_MALFORMED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_MALFORMED,
);
pub const ERROR_EXPECTED_COMPONENT: CommandErrorType<0> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_EXPECTED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_EXPECTED,
);
pub const ERROR_REPEATED_COMPONENT: CommandErrorType<1> = CommandErrorType::new(
    translation::java::ARGUMENTS_ITEM_COMPONENT_REPEATED,
    translation::java::ARGUMENTS_ITEM_COMPONENT_REPEATED,
);

type ComponentPatch = Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>;

fn read_components(reader: &mut StringReader) -> Result<ComponentPatch, CommandSyntaxError> {
    reader.expect('[')?;
    let mut patch: ComponentPatch = Vec::new();
    while reader.can_read_char() && reader.peek() != Some(']') {
        reader.skip_whitespace();
        let removal = reader.peek() == Some('!');
        if removal {
            reader.skip();
        }
        let component = read_component_type(reader)?;
        if patch.iter().any(|(visited, _)| *visited == component) {
            return Err(ERROR_REPEATED_COMPONENT
                .create_without_context(TextComponent::text(component.to_name())));
        }
        if removal {
            patch.push((component, None));
        } else {
            reader.skip_whitespace();
            reader.expect('=')?;
            reader.skip_whitespace();
            let start = reader.cursor();
            let tag = SnbtParser::parse_for_commands(reader)?;
            let end = reader.cursor();
            let value = read_data(component, &tag).ok_or_else(|| {
                reader.set_cursor(start);
                ERROR_MALFORMED_COMPONENT.create(
                    reader,
                    TextComponent::text(component.to_name()),
                    TextComponent::text(reader.string()[start..end].to_string()),
                )
            })?;
            patch.push((component, Some(value)));
        }
        reader.skip_whitespace();
        if reader.peek() != Some(',') {
            break;
        }
        reader.skip();
        reader.skip_whitespace();
        if !reader.can_read_char() {
            return Err(ERROR_EXPECTED_COMPONENT.create(reader));
        }
    }
    reader.expect(']')?;
    Ok(patch)
}

fn read_component_type(reader: &mut StringReader) -> Result<DataComponent, CommandSyntaxError> {
    if !reader.can_read_char() {
        return Err(ERROR_EXPECTED_COMPONENT.create(reader));
    }
    let start = reader.cursor();
    let id = Identifier::from_reader(reader)?;
    DataComponent::try_from_name(&id.to_string()).ok_or_else(|| {
        reader.set_cursor(start);
        ERROR_UNKNOWN_COMPONENT.create(reader, TextComponent::text(id.to_string()))
    })
}

#[derive(Clone, Copy)]
pub struct ItemStackArgumentType;

impl<S: crate::source::CommandSource> ArgumentType<S> for ItemStackArgumentType {
    type Item = ItemStack;

    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        ArgumentType::parse_with_source(self, reader, &crate::source::DummySource::default())
    }

    fn parse_with_source(
        &self,
        reader: &mut StringReader,
        source: &S,
    ) -> Result<Self::Item, CommandSyntaxError> {
        let start = reader.cursor();
        while let Some(c) = reader.peek() {
            if c.is_alphanumeric() || c == '_' || c == ':' || c == '/' || c == '.' || c == '-' {
                reader.skip();
            } else {
                break;
            }
        }
        let raw_id = &reader.string()[start..reader.cursor()];
        let item = Item::from_registry_key(raw_id)
            .or_else(|| {
                source
                    .registry_alias(sculith_data::tag::RegistryKey::Item, raw_id)
                    .and_then(Item::from_registry_key)
            })
            .ok_or_else(|| {
                let full_name = if raw_id.contains(':') {
                    raw_id.to_string()
                } else {
                    format!("minecraft:{raw_id}")
                };
                ERROR_UNKNOWN_ITEM.create(reader, TextComponent::text(full_name))
            })?;

        let mut stack = ItemStack::new(1, item);

        if reader.peek() == Some('[') {
            stack.patch = read_components(reader)?;
            // A named preset identical to the item's built-in default has no
            // wire override. Keep explicit removals, including on plain items.
            stack.patch.retain(|(id, value)| {
                *id != DataComponent::DispenseBehavior
                    || !value.as_ref().is_some_and(|given| {
                        item.components
                            .iter()
                            .any(|(key, default)| key == id && default.equal(given.as_ref()))
                    })
            });
        }

        Ok(stack)
    }

    fn client_side_parser(&'_ self) -> JavaClientArgumentType {
        JavaClientArgumentType::ItemStack
    }

    fn list_suggestions(
        &self,
        _context: &CommandContext<S>,
        builder: SuggestionsBuilder,
    ) -> Suggestions {
        suggest_registry(builder, item_identifiers())
    }
}

impl ItemStackArgumentType {
    pub fn get<S: crate::source::CommandSource>(
        context: &CommandContext<S>,
        name: &str,
    ) -> Result<ItemStack, CommandSyntaxError> {
        context.get_argument::<ItemStack>(name).cloned()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::source::DummySource;

    fn parse(input: &str) -> Result<ItemStack, CommandSyntaxError> {
        ArgumentType::<DummySource>::parse(&ItemStackArgumentType, &mut StringReader::new(input))
    }

    #[test]
    fn dispenser_patches_preserve_explicit_removals_and_elide_default_values()
    -> Result<(), &'static str> {
        use sculith_data::data_component_impl::{DispenseBehaviorImpl, DispensePreset};
        let empty = parse(r#"stone[dispense_behavior="minecraft:default"]"#)
            .map_err(|_| "default stone")?;
        assert!(empty.patch.is_empty());
        let tnt = parse(r#"tnt[dispense_behavior="tnt"]"#).map_err(|_| "default tnt")?;
        assert!(tnt.patch.is_empty());
        let changed = parse(r#"arrow[dispense_behavior="dropper"]"#).map_err(|_| "dropper")?;
        assert_eq!(
            changed.get_data_component::<DispenseBehaviorImpl>(),
            Some(&DispenseBehaviorImpl::Named(DispensePreset::Dropper))
        );
        let removed = parse("arrow[!dispense_behavior]").map_err(|_| "removed")?;
        assert!(
            removed
                .get_data_component::<DispenseBehaviorImpl>()
                .is_none()
        );
        assert_eq!(removed.patch.len(), 1);
        assert!(parse(r#"arrow[dispense_behavior="minecraft:other"]"#).is_err());
        assert!(parse(r#"arrow[dispense_behavior=[{type:"minecraft:drop"}]]"#).is_err());
        Ok(())
    }

    #[test]
    fn dispenser_patches_survive_world_saves_and_recipe_templates() -> Result<(), &'static str> {
        use sculith_nbt::compound::NbtCompound;

        for text in [
            "arrow",
            "arrow[!dispense_behavior]",
            r#"stone[dispense_behavior="minecraft:tnt"]"#,
            "stone[dispense_behavior=[]]",
            r#"stone[dispense_behavior=[{type:"insert_into_container"},{type:"drop_item"}]]"#,
        ] {
            let stack = parse(text).map_err(|_| text)?;
            let mut saved = NbtCompound::new();
            stack.write_item_stack(&mut saved);
            let restored = ItemStack::read_item_stack(&saved).ok_or(text)?;
            assert!(stack.are_equal(&restored), "{text}");
            let template = stack.write_item_stack_template();
            let result = ItemStack::read_item_stack_template(&template).ok_or(text)?;
            assert!(stack.are_equal(&result), "{text}");
        }
        Ok(())
    }

    #[test]
    fn components_with_slashes_parse() {
        let stack = parse("salmon_spawn_egg[salmon/size=\"large\",!max_stack_size]").unwrap();
        assert_eq!(stack.patch.len(), 2);
        assert_eq!(stack.patch[0].0, DataComponent::SalmonSize);
        assert!(stack.patch[1].1.is_none());
    }

    #[test]
    fn bad_component_input_errors_instead_of_looping() {
        assert!(parse("salmon_spawn_egg[salmon/size]").is_err());
        assert!(parse("salmon_spawn_egg[not/a_component=1]").is_err());
        assert!(parse("salmon_spawn_egg[salmon/size=\"large\",").is_err());
        assert!(parse("salmon_spawn_egg[%]").is_err());
    }

    #[test]
    fn rejects_enchantment_levels_outside_vanilla_range() {
        assert!(parse("trident[minecraft:enchantments={riptide:0}]").is_err());
        assert!(parse("trident[minecraft:enchantments={riptide:2000}]").is_err());
        assert!(parse("enchanted_book[minecraft:stored_enchantments={mending:2000}]").is_err());
    }

    #[test]
    fn accepts_enchantment_levels_at_vanilla_limit() {
        assert!(parse("trident[minecraft:enchantments={riptide:255}]").is_ok());
        assert!(parse("enchanted_book[minecraft:stored_enchantments={mending:255}]").is_ok());
    }
}

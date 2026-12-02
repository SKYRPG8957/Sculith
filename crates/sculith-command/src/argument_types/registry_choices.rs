//! Shared command choices for the block and item registries.

use std::sync::LazyLock;

use sculith_data::{
    BlockId,
    item::Item,
    tag::{RegistryKey, get_latest_map},
};

use crate::context::string_range::StringRange;
use crate::suggestion::suggestions::{Suggestions, SuggestionsBuilder};

static ITEMS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..=u16::MAX)
            .filter_map(Item::from_id)
            .map(|item| item.registry_key),
    )
});
static ITEM_PREDICATES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut identifiers = ITEMS.to_vec();
    identifiers.push("*".to_owned());
    with_tags(identifiers, RegistryKey::Item)
});
static BLOCKS: LazyLock<Vec<String>> = LazyLock::new(|| {
    identifiers(
        (0..BlockId::COUNT)
            .filter_map(BlockId::new)
            .map(|id| id.to_block().name),
    )
});
static BLOCK_PREDICATES: LazyLock<Vec<String>> =
    LazyLock::new(|| with_tags(BLOCKS.to_vec(), RegistryKey::Block));

/// Item identifiers, including both spellings of the default namespace.
#[must_use]
pub fn item_identifiers() -> &'static [String] {
    ITEMS.as_slice()
}

/// Item identifiers, item tags and the item predicate wildcard.
#[must_use]
pub fn item_predicate_identifiers() -> &'static [String] {
    ITEM_PREDICATES.as_slice()
}

/// Block identifiers, including both spellings of the default namespace.
#[must_use]
pub fn block_identifiers() -> &'static [String] {
    BLOCKS.as_slice()
}

/// Block identifiers and block tags.
#[must_use]
pub fn block_predicate_identifiers() -> &'static [String] {
    BLOCK_PREDICATES.as_slice()
}

pub(super) fn suggest_registry(builder: SuggestionsBuilder, choices: &[String]) -> Suggestions {
    let empty = builder.result.is_empty();
    let builder = builder.filter_and_suggest_lowercase(choices);
    if !empty || builder.result.is_empty() {
        return builder.build();
    }

    // Registry choices are already sorted and unique, and use one replacement span.
    let range = StringRange::between(builder.start, builder.input.len());
    Suggestions::new(range, builder.result)
}

pub(super) fn identifiers(names: impl Iterator<Item = &'static str>) -> Vec<String> {
    let mut choices = Vec::new();
    for name in names {
        push_identifier(&mut choices, name, "");
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn with_tags(mut choices: Vec<String>, registry: RegistryKey) -> Vec<String> {
    for name in get_latest_map(registry).keys() {
        push_identifier(&mut choices, name, "#");
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn push_identifier(choices: &mut Vec<String>, name: &str, marker: &str) {
    if let Some(path) = name.strip_prefix("minecraft:") {
        choices.push(format!("{marker}{path}"));
    } else if !name.contains(':') {
        choices.push(format!("{marker}minecraft:{name}"));
    }
    choices.push(format!("{marker}{name}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CommandDispatcher,
        argument_builder::{ArgumentBuilder, CommandArgumentBuilder, RequiredArgumentBuilder},
        argument_types::{
            argument_type::ArgumentType, block::BlockArgumentType,
            block_predicate::BlockPredicateArgumentType, item::ItemStackArgumentType,
            item_predicate::ItemPredicateArgumentType,
        },
        source::DummySource,
        string_reader::StringReader,
    };

    const PREFIX: &str = "pick ";

    fn complete<T: ArgumentType<DummySource> + 'static>(argument: T, prefix: &str) -> Suggestions
    where
        T::Item: 'static,
    {
        let mut dispatcher = CommandDispatcher::new();
        dispatcher.register(
            CommandArgumentBuilder::new("pick", "Select a registry entry")
                .then(RequiredArgumentBuilder::new("choice", argument)),
        );
        dispatcher.suggest_with_range(&format!("{PREFIX}{prefix}"), &DummySource::dummy())
    }

    fn assert_full_list<T: ArgumentType<DummySource> + 'static>(
        argument: impl Fn() -> T,
        choices: &[String],
    ) where
        T::Item: 'static,
    {
        let suggestions = complete(argument(), "");
        assert_eq!(suggestions.range, StringRange::at(PREFIX.len()));
        assert_eq!(suggestions.suggestions.len(), choices.len());
        let argument = argument();
        for (suggestion, choice) in suggestions.suggestions.iter().zip(choices) {
            assert_eq!(suggestion.text.cached_text(), choice);
            let mut reader = StringReader::new(choice);
            assert!(
                argument.parse(&mut reader).is_ok() && !reader.can_read_char(),
                "unparseable suggestion {choice}"
            );
        }
    }

    #[test]
    fn item_and_block_arguments_offer_all_registered_identifiers() {
        assert!(item_identifiers().len() > 1000);
        assert!(block_identifiers().len() > 1000);
        assert_full_list(|| ItemStackArgumentType, item_identifiers());
        assert_full_list(|| BlockArgumentType, block_identifiers());

        let prefix = "minecraft:diamond_sw";
        let items = complete(ItemStackArgumentType, prefix);
        assert_eq!(
            items.range,
            StringRange::between(PREFIX.len(), PREFIX.len() + prefix.len())
        );
        assert_eq!(items.suggestions.len(), 1);
        assert_eq!(
            items.suggestions[0].text.cached_text(),
            "minecraft:diamond_sword"
        );
    }

    #[test]
    fn predicates_also_offer_their_tags_and_item_wildcard() {
        assert_full_list(|| ItemPredicateArgumentType, item_predicate_identifiers());
        assert_full_list(|| BlockPredicateArgumentType, block_predicate_identifiers());
        assert!(
            item_predicate_identifiers()
                .iter()
                .any(|value| value == "*")
        );
        assert!(
            !block_predicate_identifiers()
                .iter()
                .any(|value| value == "*")
        );

        let item_tags = complete(ItemPredicateArgumentType, "#minecraft:sword");
        assert!(
            item_tags
                .suggestions
                .iter()
                .any(|suggestion| { suggestion.text.cached_text() == "#minecraft:swords" })
        );
        let block_tags = complete(BlockPredicateArgumentType, "#plank");
        assert!(
            block_tags
                .suggestions
                .iter()
                .any(|suggestion| { suggestion.text.cached_text() == "#planks" })
        );
    }
}

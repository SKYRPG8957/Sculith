use std::collections::BTreeSet;
use std::sync::Arc;

use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::core::string::StringArgumentType;
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::tag_name::{TagNameArgumentType, quote_command_string};
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::string_reader::StringReader;
use crate::command::suggestion::provider::{SuggestionProvider, SuggestionProviderResult};
use crate::command::suggestion::suggestions::SuggestionsBuilder;
use crate::entity::EntityBase;

const DESCRIPTION: &str = "Manages the scoreboard tags of entities.";

const PERMISSION: &str = "minecraft:command.tag";

const ARG_TARGETS: &str = "targets";
const ARG_NAME: &str = "name";

const ADD_FAILED_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_TAG_ADD_FAILED,
    translation::bedrock::COMMANDS_TAG_ADD_FAILED,
);

const REMOVE_FAILED_ERROR_TYPE: CommandErrorType<0> = CommandErrorType::new(
    translation::java::COMMANDS_TAG_REMOVE_FAILED,
    translation::bedrock::COMMANDS_TAG_REMOVE_FAILED,
);

#[derive(Clone, Copy)]
enum Action {
    Add,
    Remove,
}

struct ChangeExecutor(Action);

impl CommandExecutor for ChangeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_entities(context, ARG_TARGETS)?;
        let tag = StringArgumentType::get(context, ARG_NAME)?.to_owned();

        let mut changed = 0;
        for target in &targets {
            let entity = target.get_entity();
            let success = match self.0 {
                Action::Add => entity.add_scoreboard_tag(&tag),
                Action::Remove => entity.remove_scoreboard_tag(&tag),
            };
            if success {
                changed += 1;
            }
        }

        if changed == 0 {
            return Err(match self.0 {
                Action::Add => ADD_FAILED_ERROR_TYPE.create_without_context(),
                Action::Remove => REMOVE_FAILED_ERROR_TYPE.create_without_context(),
            });
        }

        let (single_key, multiple_key) = match self.0 {
            Action::Add => (
                (
                    translation::java::COMMANDS_TAG_ADD_SUCCESS_SINGLE,
                    translation::bedrock::COMMANDS_TAG_ADD_SUCCESS_SINGLE,
                ),
                (
                    translation::java::COMMANDS_TAG_ADD_SUCCESS_MULTIPLE,
                    translation::bedrock::COMMANDS_TAG_ADD_SUCCESS_MULTIPLE,
                ),
            ),
            Action::Remove => (
                (
                    translation::java::COMMANDS_TAG_REMOVE_SUCCESS_SINGLE,
                    translation::bedrock::COMMANDS_TAG_REMOVE_SUCCESS_SINGLE,
                ),
                (
                    translation::java::COMMANDS_TAG_REMOVE_SUCCESS_MULTIPLE,
                    translation::bedrock::COMMANDS_TAG_REMOVE_SUCCESS_MULTIPLE,
                ),
            ),
        };

        let msg = if targets.len() == 1 {
            TextComponent::translate_cross(
                single_key.0,
                single_key.1,
                [TextComponent::text(tag), targets[0].get_display_name()],
            )
        } else {
            TextComponent::translate_cross(
                multiple_key.0,
                multiple_key.1,
                [
                    TextComponent::text(tag),
                    TextComponent::text(targets.len().to_string()),
                ],
            )
        };

        context.source.send_feedback(msg, true);

        Ok(changed)
    }
}

struct ListExecutor;

impl CommandExecutor for ListExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_entities(context, ARG_TARGETS)?;

        let all_tags = collect_tags(&targets);
        let tag_list = TextComponent::text(
            all_tags
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        );

        let msg = if targets.len() == 1 {
            let name = targets[0].get_display_name();
            if all_tags.is_empty() {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_TAG_LIST_SINGLE_EMPTY,
                    translation::bedrock::COMMANDS_TAG_LIST_SINGLE_EMPTY,
                    [name],
                )
            } else {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_TAG_LIST_SINGLE_SUCCESS,
                    translation::bedrock::COMMANDS_TAG_LIST_SINGLE_SUCCESS,
                    [
                        name,
                        TextComponent::text(all_tags.len().to_string()),
                        tag_list,
                    ],
                )
            }
        } else {
            let count = TextComponent::text(targets.len().to_string());
            if all_tags.is_empty() {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_TAG_LIST_MULTIPLE_EMPTY,
                    translation::bedrock::COMMANDS_TAG_LIST_MULTIPLE_EMPTY,
                    [count],
                )
            } else {
                TextComponent::translate_cross(
                    translation::java::COMMANDS_TAG_LIST_MULTIPLE_SUCCESS,
                    translation::bedrock::COMMANDS_TAG_LIST_MULTIPLE_SUCCESS,
                    [
                        count,
                        TextComponent::text(all_tags.len().to_string()),
                        tag_list,
                    ],
                )
            }
        };

        context.source.send_feedback(msg, false);

        Ok(all_tags.len() as i32)
    }
}

fn collect_tags(targets: &[Arc<dyn EntityBase>]) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    for target in targets {
        target.get_entity().visit_scoreboard_tags(|tag| {
            if !tags.contains(tag) {
                tags.insert(tag.to_owned());
            }
        });
    }
    tags
}

struct AddSuggestionProvider;

impl SuggestionProvider for AddSuggestionProvider {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let Some(server) = &context.source.server else {
            return builder.build();
        };
        suggest_tag_names(builder, server.tag_completions.snapshot())
    }
}

struct RemoveSuggestionProvider;

impl SuggestionProvider for RemoveSuggestionProvider {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let Ok(targets) = EntityArgumentType::get_entities(context, ARG_TARGETS) else {
            return builder.build();
        };
        suggest_tag_names(builder, collect_tags(&targets))
    }
}

pub(super) fn suggest_tag_names(
    mut builder: SuggestionsBuilder,
    tags: impl IntoIterator<Item = String>,
) -> SuggestionProviderResult {
    let quote = builder
        .remaining()
        .chars()
        .next()
        .filter(|&character| StringReader::is_allowed_as_quoted_string_start_end(character));
    let prefix = builder.remaining_lowercase().to_owned();
    for tag in tags {
        if let Some(quote) = quote {
            let encoded = quote_command_string(&tag, quote);
            if encoded.to_lowercase().starts_with(&prefix) {
                builder = builder.suggest(encoded);
            }
        } else if !tag.is_empty() && tag.chars().all(StringReader::is_allowed_in_unquoted_string) {
            builder = builder.filter_and_suggest_one(tag);
        } else if tag.to_lowercase().starts_with(&prefix) {
            builder = builder.suggest(quote_command_string(&tag, '"'));
        }
    }
    builder.build_distinct()
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(
        command("tag", DESCRIPTION).requires(PERMISSION).then(
            argument(ARG_TARGETS, EntityArgumentType::Entities)
                .then(
                    literal("add").then(
                        argument(ARG_NAME, TagNameArgumentType)
                            .suggests(AddSuggestionProvider)
                            .executes(ChangeExecutor(Action::Add)),
                    ),
                )
                .then(literal("list").executes(ListExecutor))
                .then(
                    literal("remove").then(
                        argument(ARG_NAME, TagNameArgumentType)
                            .suggests(RemoveSuggestionProvider)
                            .executes(ChangeExecutor(Action::Remove)),
                    ),
                ),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{command::CommandSender, net::bedrock::play_input_session};
    use sculith_command::{
        argument_types::argument_type::ArgumentType, context::string_range::StringRange,
    };

    #[test]
    fn tag_suggestions_encode_the_full_value_and_keep_the_argument_range() {
        let prefix = "tag @e[name=\"가😀\"] remove ";
        let tags = [
            "",
            "Probe_Word",
            "Probe:raw",
            "Probe spaces",
            "한글😀",
            "a'b",
            r#"a"b\c"#,
        ];
        let cases: &[(&str, &[&str])] = &[
            (
                "",
                &[
                    r#""""#,
                    "Probe_Word",
                    r#""Probe:raw""#,
                    r#""Probe spaces""#,
                    r#""한글😀""#,
                    r#""a'b""#,
                    r#""a\"b\\c""#,
                ],
            ),
            ("wOrD", &["Probe_Word"]),
            ("probe:", &[r#""Probe:raw""#]),
            ("한", &[r#""한글😀""#]),
            (r#""probe s"#, &[r#""Probe spaces""#]),
            (r"'a\", &[r"'a\'b'"]),
            (r#""a\""#, &[r#""a\"b\\c""#]),
        ];
        for &(partial, expected) in cases {
            let input = format!("{prefix}{partial}");
            let result = suggest_tag_names(
                SuggestionsBuilder::new(&input, prefix.len()),
                tags.into_iter().map(str::to_owned),
            );
            let range = StringRange::between(prefix.len(), input.len());
            assert_eq!(result.range, range, "{partial:?}");
            let actual: BTreeSet<_> = result
                .suggestions
                .iter()
                .map(|suggestion| suggestion.text.cached_text().as_str())
                .collect();
            assert_eq!(actual, expected.iter().copied().collect(), "{partial:?}");
            for encoded in actual {
                let mut reader = StringReader::new(encoded);
                assert!(
                    TagNameArgumentType
                        .parse(&mut reader)
                        .is_ok_and(|decoded| tags.contains(&decoded.as_str())),
                    "{encoded:?}"
                );
                assert!(reader.remaining_part().is_empty(), "{encoded:?}");
            }
        }
    }

    #[tokio::test]
    async fn tag_add_suggests_global_names_and_remove_suggests_selected_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (server, world, player, client) = play_input_session(&directory).await;
        player.permission_lvl.store(PermissionLvl::Four);
        player.get_entity().attach_scoreboard_tags();
        for tag in ["LiveOne", "LiveTwo", "Live:Raw", "Elsewhere"] {
            assert!(player.get_entity().add_scoreboard_tag(tag));
        }
        server.tag_completions.change([], ["LiveGlobalOnly"]);
        let source = CommandSender::Player(player).into_source(&server);
        let dispatcher = server.command_dispatcher.load_full();
        let removed = dispatcher.suggest_with_range("tag @s remove live", &source);
        let names: BTreeSet<_> = removed
            .suggestions
            .iter()
            .map(|value| value.text.cached_text().as_str())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([r#""Live:Raw""#, "LiveOne", "LiveTwo"])
        );
        let added = dispatcher.suggest_with_range("tag @s add live", &source);
        let names: BTreeSet<_> = added
            .suggestions
            .iter()
            .map(|value| value.text.cached_text().as_str())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([r#""Live:Raw""#, "LiveGlobalOnly", "LiveOne", "LiveTwo"])
        );
        assert!(
            dispatcher
                .execute_input(r#"tag @s add "Brand new""#, &source)
                .is_ok_and(|changed| changed == 1)
        );

        world.players.store(Arc::default());
        client.close().await;
        world.level.shutdown().await;
        Ok(())
    }
}

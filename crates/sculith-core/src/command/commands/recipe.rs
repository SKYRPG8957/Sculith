use crate::command::argument_builder::{ArgumentBuilder, argument, command, literal};
use crate::command::argument_types::entity::EntityArgumentType;
use crate::command::argument_types::registry_id::RegistryIdArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::suggestion::provider::{SuggestionProvider, SuggestionProviderResult};
use crate::command::suggestion::suggestions::SuggestionsBuilder;
use crate::entity::EntityBase;
use crate::server::recipe::BookUpdate;
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::identifier::Identifier;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

const DESCRIPTION: &str = "Gives or takes player recipes.";
const PERMISSION: &str = "minecraft:command.recipe";

static ERROR_RECIPE_NOT_FOUND: CommandErrorType<1> =
    CommandErrorType::new(translation::java::RECIPE_NOTFOUND, "Unknown recipe: %s");

struct RecipeSuggestionProvider;

impl SuggestionProvider for RecipeSuggestionProvider {
    fn suggest(
        &self,
        context: &CommandContext,
        builder: SuggestionsBuilder,
    ) -> SuggestionProviderResult {
        let recipes = context
            .source
            .server
            .as_ref()
            .map_or_else(Vec::new, |server| {
                let source = context.source.as_player();
                let version = source
                    .as_ref()
                    .and_then(|player| player.client.java())
                    .map_or(sculith_data::packet::CURRENT_MC_VERSION, |client| {
                        client.version.load()
                    });
                server.recipe_manager.java_choices(version)
            });
        builder.filter_and_suggest_iter(recipes).build()
    }
}

struct RecipeExecutor {
    give: bool,
    all: bool,
}

impl CommandExecutor for RecipeExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let targets = EntityArgumentType::get_players(context, "targets")?;
        let recipe_str = if self.all {
            "*".to_string()
        } else {
            context.get_argument::<Identifier>("recipe")?.to_string()
        };

        let server = context.source.server.as_ref().ok_or_else(|| {
            ERROR_RECIPE_NOT_FOUND.create_without_context(TextComponent::text(recipe_str.clone()))
        })?;

        let mut update = if self.all {
            BookUpdate::all(self.give)
        } else {
            BookUpdate::keys(self.give, [recipe_str.as_str()])
        };
        let mut count = 0usize;
        let mut affected = 0usize;
        let mut single = None;
        for player in &targets {
            if let Some(n) = update.send(server, player)
                && n != 0
            {
                count += n;
                affected += 1;
                single = Some(player);
            }
        }
        let Some(player) = single else {
            return Err(
                ERROR_RECIPE_NOT_FOUND.create_without_context(TextComponent::text(recipe_str))
            );
        };
        let key = match (self.give, affected == 1) {
            (true, true) => translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_SINGLE,
            (true, false) => translation::java::COMMANDS_RECIPE_GIVE_SUCCESS_MULTIPLE,
            (false, true) => translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_SINGLE,
            (false, false) => translation::java::COMMANDS_RECIPE_TAKE_SUCCESS_MULTIPLE,
        };
        let subject = if affected == 1 {
            player.get_display_name()
        } else {
            TextComponent::text(affected.to_string())
        };
        let msg = TextComponent::translate_cross(
            key,
            key,
            [TextComponent::text(count.to_string()), subject],
        );
        context.source.send_feedback(msg, true);
        Ok(i32::try_from(count).unwrap_or(i32::MAX))
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    let builder = command("recipe", DESCRIPTION)
        .requires(PERMISSION)
        .then(
            literal("give").then(
                argument("targets", EntityArgumentType::Players)
                    .then(literal("*").executes(RecipeExecutor {
                        give: true,
                        all: true,
                    }))
                    .then(
                        argument(
                            "recipe",
                            RegistryIdArgumentType::resource_key(Identifier::vanilla_static(
                                "recipe",
                            )),
                        )
                        .suggests(RecipeSuggestionProvider)
                        .executes(RecipeExecutor {
                            give: true,
                            all: false,
                        }),
                    ),
            ),
        )
        .then(
            literal("take").then(
                argument("targets", EntityArgumentType::Players)
                    .then(literal("*").executes(RecipeExecutor {
                        give: false,
                        all: true,
                    }))
                    .then(
                        argument(
                            "recipe",
                            RegistryIdArgumentType::resource_key(Identifier::vanilla_static(
                                "recipe",
                            )),
                        )
                        .suggests(RecipeSuggestionProvider)
                        .executes(RecipeExecutor {
                            give: false,
                            all: false,
                        }),
                    ),
            ),
        );

    dispatcher.register(builder);
}

use std::sync::LazyLock;

use sculith_data::Advancement;
use sculith_protocol::bedrock::client::SoftEnumData;
use sculith_protocol::java::client::play::ArgumentType;

use crate::command::CommandSource;
use crate::data::datapack::DatapackManager;
use crate::server::tag_completions::TAG_VALUES_ENUM_NAME;
use crate::world::{scoreboard::ScoreboardCompletion, ticking_area_completions};

static ADVANCEMENT_CRITERIA: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut choices: Vec<_> = Advancement::get_advancements_list()
        .iter()
        .flat_map(|advancement| advancement.criteria.iter().copied())
        .collect();
    choices.sort_unstable();
    choices.dedup();
    choices.into_iter().map(str::to_owned).collect()
});

pub(super) const fn completion(argument: &ArgumentType) -> Option<ScoreboardCompletion> {
    match argument {
        ArgumentType::Objective => Some(ScoreboardCompletion::Objective),
        ArgumentType::Team => Some(ScoreboardCompletion::Team),
        _ => None,
    }
}

pub(super) fn scoreboard_choices(source: &CommandSource) -> Vec<SoftEnumData> {
    let scoreboard = source.world.as_ref().map(|world| {
        world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    ScoreboardCompletion::ALL
        .iter()
        .map(|kind| kind.choices(scoreboard.as_deref()))
        .collect()
}

#[derive(Clone, Copy)]
pub(super) enum Catalog {
    Function,
    Advancement,
    AdvancementCriteria,
    Recipe,
    LootTable,
    DamageType,
    TagValues,
    ScoreHolders,
    TickingAreaNames,
}

pub(super) fn catalog(argument: &ArgumentType) -> Option<Catalog> {
    match argument {
        ArgumentType::Function => Some(Catalog::Function),
        ArgumentType::LootTable => Some(Catalog::LootTable),
        ArgumentType::ResourceKey { identifier } if identifier.namespace() == "minecraft" => {
            match identifier.path() {
                "advancement" => Some(Catalog::Advancement),
                "recipe" => Some(Catalog::Recipe),
                _ => None,
            }
        }
        ArgumentType::Resource { identifier }
            if identifier.namespace() == "minecraft" && identifier.path() == "damage_type" =>
        {
            Some(Catalog::DamageType)
        }
        _ => None,
    }
}

impl Catalog {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Function => "FunctionName",
            Self::Advancement => "SculithAdvancements",
            Self::AdvancementCriteria => "SculithAdvancementCriteria",
            Self::Recipe => "UnlockableRecipeValues",
            Self::LootTable => "SculithLootTables",
            Self::DamageType => "DamageType",
            Self::TagValues => TAG_VALUES_ENUM_NAME,
            Self::ScoreHolders => ScoreboardCompletion::Holder.name(),
            Self::TickingAreaNames => ticking_area_completions::ENUM_NAME,
        }
    }

    pub(super) fn choices(self, source: &CommandSource) -> SoftEnumData {
        let server = source.server.as_ref();
        let enum_name = self.name().to_owned();
        let identifiers: Vec<_> = match self {
            Self::Function => server.map_or_else(Vec::new, |server| {
                server.datapack_manager.get_function_names()
            }),
            // The command resolves the built-in advancement registry. Datapack
            // advancement progress is not currently addressable through this argument.
            Self::Advancement => Advancement::get_identifier_list()
                .iter()
                .map(ToString::to_string)
                .collect(),
            Self::AdvancementCriteria => {
                // A Bedrock soft enum is shared by both grant and revoke. The command
                // checks the selected advancement's criteria when it runs.
                return SoftEnumData {
                    enum_name,
                    enum_options: ADVANCEMENT_CRITERIA.clone(),
                };
            }
            Self::TickingAreaNames => {
                // The current world is resolved when the catalog has reached the wire queue.
                return SoftEnumData {
                    enum_name,
                    enum_options: Vec::new(),
                };
            }
            Self::Recipe => server.map_or_else(Vec::new, |server| {
                let player = source.as_player();
                let legacy = player
                    .as_ref()
                    .and_then(|p| p.client.bedrock())
                    .is_some_and(|client| !client.uses_26_70_layout());
                server.recipe_manager.bedrock_choices(legacy)
            }),
            Self::LootTable => {
                return SoftEnumData {
                    enum_name,
                    enum_options: DatapackManager::loot_table_choices(
                        server.map(|server| server.datapack_manager.as_ref()),
                    ),
                };
            }
            Self::DamageType => sculith_command::argument_types::resource::damage_type_choices(),
            Self::TagValues => {
                return SoftEnumData {
                    enum_name,
                    enum_options: server
                        .map_or_else(Vec::new, |server| server.tag_completions.snapshot()),
                };
            }
            Self::ScoreHolders => {
                // Set names after queueing the catalog, using the viewer's current world.
                return ScoreboardCompletion::Holder.choices(None);
            }
        };
        let mut enum_options: Vec<_> = identifiers
            .into_iter()
            .flat_map(|name| {
                let alias = name
                    .strip_prefix("minecraft:")
                    .map(str::to_owned)
                    .or_else(|| {
                        name.strip_prefix("#minecraft:")
                            .map(|tag| format!("#{tag}"))
                    });
                std::iter::once(name).chain(alias)
            })
            .collect();
        enum_options.sort_unstable();
        enum_options.dedup();
        SoftEnumData {
            enum_name,
            enum_options,
        }
    }
}

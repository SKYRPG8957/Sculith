use std::sync::{Arc, LazyLock};

use sculith_data::environment_attribute::{DayTimeline, MoonTimeline, VillagerScheduleTimeline};
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::TextComponent;

use crate::command::CommandSource;
use crate::command::argument_builder::{
    ArgumentBuilder, LiteralArgumentBuilder, argument, command, literal,
};
use crate::command::argument_types::FromStringReader;
use crate::command::argument_types::argument_type::{ArgumentType, JavaClientArgumentType};
use crate::command::argument_types::core::float::FloatArgumentType;
use crate::command::argument_types::time::TimeArgumentType;
use crate::command::context::command_context::CommandContext;
use crate::command::errors::command_syntax_error::CommandSyntaxError;
use crate::command::errors::error_types::CommandErrorType;
use crate::command::node::detached::CommandDetachedNode;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use crate::command::string_reader::StringReader;
use crate::world::World;
use sculith_data::dimension::Dimension;
use sculith_util::identifier::Identifier;

const DESCRIPTION: &str = "Query or modify the world time and clocks.";
const PERMISSION: &str = "minecraft:command.time";

const DEFAULT_CLOCK: &str = "minecraft:overworld";
const END_CLOCK: &str = "minecraft:the_end";
const UNKNOWN_CLOCK: CommandErrorType<2> = CommandErrorType::new(
    translation::java::ARGUMENT_RESOURCE_NOT_FOUND,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const NO_CLOCK: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_NO_DEFAULT_CLOCK,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const WRONG_TIMELINE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_WRONG_TIMELINE_FOR_CLOCK,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const NO_MARKER: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_NO_TIME_MARKER_FOUND,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);

fn unknown_clock(name: &str) -> CommandSyntaxError {
    UNKNOWN_CLOCK.create_without_context(
        TextComponent::text(name.to_owned()),
        TextComponent::text("minecraft:world_clock"),
    )
}

struct ClockArgument;

impl ArgumentType<CommandSource> for ClockArgument {
    type Item = &'static str;

    // Resolve the registry name while parsing, before an execute store can fire.
    fn parse(&self, reader: &mut StringReader) -> Result<Self::Item, CommandSyntaxError> {
        let name = Identifier::from_reader(reader)?.to_string();
        match name.as_str() {
            DEFAULT_CLOCK => Ok(DEFAULT_CLOCK),
            END_CLOCK => Ok(END_CLOCK),
            _ => Err(unknown_clock(&name)),
        }
    }

    fn client_side_parser(&self) -> JavaClientArgumentType {
        JavaClientArgumentType::Resource {
            identifier: Identifier::vanilla_static("world_clock"),
        }
    }
}

fn resolve_clock(
    context: &CommandContext,
    has_clock: bool,
    local_query: bool,
) -> Result<(Arc<World>, &'static str), CommandSyntaxError> {
    let source = context.source.world();
    let name = if has_clock {
        *context.get_argument::<&'static str>("clock")?
    } else if !source.full_vanilla || local_query {
        return Ok((source.clone(), DEFAULT_CLOCK));
    } else if source.dimension == Dimension::THE_NETHER {
        return Err(
            NO_CLOCK.create_without_context(TextComponent::text(source.dimension.minecraft_name))
        );
    } else if source.dimension == Dimension::THE_END {
        END_CLOCK
    } else {
        DEFAULT_CLOCK
    };
    if !source.full_vanilla || !has_clock || source.dimension.minecraft_name == name {
        return Ok((source.clone(), name));
    }
    // Custom worlds can share a dimension ID but must never share a clock.
    let target = context
        .source
        .server()
        .find_sibling_dimension_by_name(source, name)
        .ok_or_else(|| unknown_clock(name))?;
    Ok((target, name))
}

#[derive(Clone, Copy)]
struct PresetTime {
    name: &'static str,
    ticks: i32,
}

impl PresetTime {
    const ALL: [Self; 4] = [
        Self {
            name: "day",
            ticks: DayTimeline::DAY_TIME_MARKER,
        },
        Self {
            name: "noon",
            ticks: DayTimeline::NOON_TIME_MARKER,
        },
        Self {
            name: "night",
            ticks: DayTimeline::NIGHT_TIME_MARKER,
        },
        Self {
            name: "midnight",
            ticks: DayTimeline::MIDNIGHT_TIME_MARKER,
        },
    ];

    fn next(self, current: i64) -> i64 {
        let day = i64::from(DayTimeline::PERIOD_TICKS);
        let delta = (i64::from(self.ticks) - current.rem_euclid(day)).rem_euclid(day);
        current.saturating_add(delta)
    }
}

#[derive(Clone, Copy)]
struct Timeline {
    name: &'static str,
    period: Option<i32>,
}

impl Timeline {
    const ALL: [Self; 4] = [
        Self {
            name: "day",
            period: Some(DayTimeline::PERIOD_TICKS),
        },
        Self {
            name: "moon",
            period: Some(MoonTimeline::PERIOD_TICKS),
        },
        Self {
            name: "early_game",
            period: None,
        },
        Self {
            name: "villager_schedule",
            period: Some(VillagerScheduleTimeline::PERIOD_TICKS),
        },
    ];

    fn at(self, current: i64) -> i64 {
        self.period
            .map_or(current, |period| current.rem_euclid(i64::from(period)))
    }
}

#[derive(Clone, Copy)]
enum Action {
    Set(Option<PresetTime>),
    Add,
    Pause,
    Resume,
    Rate,
}

#[derive(Clone, Copy)]
enum QueryMode {
    Time,
    GameTime,
    DayTime,
    Timeline(Timeline),
}

const fn wrap_time(ticks: i64) -> i32 {
    (ticks % 2_147_483_647) as i32
}

// Bedrock consumes one number. The Java message also names the clock or timeline.
fn bedrock_value(key: &'static str, value: TextComponent) -> TextComponent {
    sculith_macros::translate_cross!(key, key, value)
}

struct QueryExecutor {
    mode: QueryMode,
    has_clock: bool,
}

impl CommandExecutor for QueryExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let (world, clock_name) = resolve_clock(
            context,
            self.has_clock,
            matches!(self.mode, QueryMode::GameTime | QueryMode::DayTime),
        )?;
        let level_time = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        match self.mode {
            QueryMode::GameTime => {
                let game_time = level_time.query_gametime();
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_QUERY_GAMETIME,
                        translation::bedrock::COMMANDS_TIME_QUERY_GAMETIME,
                        TextComponent::text(game_time.to_string())
                    ),
                    false,
                );
                Ok(wrap_time(game_time))
            }
            QueryMode::Time => {
                let total_ticks = level_time.time_of_day;
                let value = TextComponent::text(total_ticks.to_string());
                context.source.send_feedback_editioned(
                    sculith_macros::translate_java!(
                        translation::java::COMMANDS_TIME_QUERY_ABSOLUTE,
                        TextComponent::text(clock_name),
                        value.clone()
                    ),
                    bedrock_value(translation::bedrock::COMMANDS_TIME_QUERY_DAYTIME, value),
                    false,
                );
                Ok(wrap_time(total_ticks))
            }
            QueryMode::DayTime => {
                let curr_time = level_time.query_daytime();
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_QUERY,
                        translation::bedrock::COMMANDS_TIME_QUERY_DAYTIME,
                        TextComponent::text(curr_time.to_string())
                    ),
                    false,
                );
                Ok(wrap_time(curr_time))
            }
            QueryMode::Timeline(timeline) if world.full_vanilla => {
                if clock_name == END_CLOCK {
                    return Err(WRONG_TIMELINE.create_without_context(
                        TextComponent::text(format!("minecraft:{}", timeline.name)),
                        TextComponent::text(clock_name),
                    ));
                }
                let ticks = timeline.at(level_time.time_of_day);
                let value = TextComponent::text(ticks.to_string());
                context.source.send_feedback_editioned(
                    sculith_macros::translate_java!(
                        translation::java::COMMANDS_TIME_QUERY_TIMELINE,
                        TextComponent::text(format!("minecraft:{}", timeline.name)),
                        value.clone()
                    ),
                    bedrock_value(translation::bedrock::COMMANDS_TIME_QUERY_DAYTIME, value),
                    false,
                );
                Ok(wrap_time(ticks))
            }
            QueryMode::Timeline(_) => {
                // Only the legacy "day" query is available without the full pack.
                let curr_time = level_time.query_day();
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_QUERY,
                        translation::bedrock::COMMANDS_TIME_QUERY_DAY,
                        TextComponent::text(curr_time.to_string())
                    ),
                    false,
                );
                Ok(curr_time as i32)
            }
        }
    }
}

const SAME_TIME: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_SET_ALREADY_AT_TIME,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const SAME_MARKER: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_SET_ALREADY_AT_TIME_MARKER,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);

fn set_time(
    context: &CommandContext,
    world: &World,
    clock: &'static str,
    preset: Option<PresetTime>,
) -> CommandExecutorResult {
    if world.full_vanilla
        && clock == END_CLOCK
        && let Some(marker) = preset
    {
        return Err(NO_MARKER.create_without_context(
            TextComponent::text(format!("minecraft:{}", marker.name)),
            TextComponent::text(clock),
        ));
    }
    let requested = match preset {
        Some(marker) => marker.ticks,
        None => TimeArgumentType::get(context, "time")?,
    };
    // Only named markers move forward. Numeric times always set the absolute clock.
    let marker = preset.filter(|_| world.full_vanilla);
    let clock = TextComponent::text(clock);
    let level_time = {
        let mut guard = world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = marker.map_or(i64::from(requested), |m| m.next(guard.time_of_day));
        if world.full_vanilla && target == guard.time_of_day {
            return Err(match marker {
                Some(m) => SAME_MARKER.create_without_context(
                    clock,
                    TextComponent::text(format!("minecraft:{}", m.name)),
                ),
                None => {
                    SAME_TIME.create_without_context(clock, TextComponent::text(target.to_string()))
                }
            });
        }
        guard.set_time(target);
        guard.clone()
    };
    level_time.send_time(world);
    let ticks = level_time.time_of_day;
    let message = if let Some(m) = marker {
        sculith_macros::translate_java!(
            translation::java::COMMANDS_TIME_SET_TIME_MARKER,
            clock,
            TextComponent::text(format!("minecraft:{}", m.name))
        )
    } else {
        sculith_macros::translate_java!(
            translation::java::COMMANDS_TIME_SET_ABSOLUTE,
            clock,
            TextComponent::text(ticks.to_string())
        )
    };
    context.source.send_feedback_editioned(
        message,
        bedrock_value(
            translation::bedrock::COMMANDS_TIME_SET,
            TextComponent::text(ticks.to_string()),
        ),
        true,
    );
    // Absolute arguments already fit in i32. Only marker results wrap.
    Ok(if marker.is_some() {
        wrap_time(ticks)
    } else {
        requested
    })
}

const ALREADY_PAUSED: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_PAUSE_ALREADY_PAUSED,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const ALREADY_RUNNING: CommandErrorType<1> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_PAUSE_ALREADY_RUNNING,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);
const SAME_RATE: CommandErrorType<2> = CommandErrorType::new(
    translation::java::COMMANDS_TIME_RATE_ALREADY_SAME,
    translation::bedrock::COMMANDS_GENERIC_CANCELED,
);

struct ActionExecutor {
    action: Action,
    has_clock: bool,
}

impl CommandExecutor for ActionExecutor {
    #[allow(clippy::too_many_lines)]
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let (world, clock_name) = resolve_clock(context, self.has_clock, false)?;

        match self.action {
            Action::Set(preset) => set_time(context, &world, clock_name, preset),
            Action::Add => {
                let time_count = TimeArgumentType::get(context, "time")?;
                let (level_time, total_ticks) = {
                    let mut guard = world
                        .level_time
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.add_time(time_count.into());
                    let total_ticks = guard.time_of_day;
                    (guard.clone(), total_ticks)
                };
                level_time.send_time(&world);
                context.source.send_feedback_editioned(
                    sculith_macros::translate_java!(
                        translation::java::COMMANDS_TIME_SET_ABSOLUTE,
                        TextComponent::text(clock_name),
                        TextComponent::text(total_ticks.to_string())
                    ),
                    bedrock_value(
                        translation::bedrock::COMMANDS_TIME_ADDED,
                        TextComponent::text(time_count.to_string()),
                    ),
                    true,
                );
                Ok(wrap_time(total_ticks))
            }
            Action::Pause => {
                if !world.set_clock_paused(true) && world.full_vanilla {
                    return Err(
                        ALREADY_PAUSED.create_without_context(TextComponent::text(clock_name))
                    );
                }
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_PAUSE,
                        translation::bedrock::COMMANDS_TIME_STOP,
                        TextComponent::text(clock_name)
                    ),
                    true,
                );
                Ok(1)
            }
            Action::Resume => {
                if !world.set_clock_paused(false) && world.full_vanilla {
                    return Err(
                        ALREADY_RUNNING.create_without_context(TextComponent::text(clock_name))
                    );
                }
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_RESUME,
                        translation::bedrock::COMMANDS_TIME_SET,
                        TextComponent::text(clock_name)
                    ),
                    true,
                );
                Ok(1)
            }
            Action::Rate => {
                let rate = FloatArgumentType::get(context, "rate")?;
                let rate_text = TextComponent::text(format!("{rate:?}"));
                let level_time = {
                    let mut guard = world
                        .level_time
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if world.full_vanilla && guard.rate.to_bits() == rate.to_bits() {
                        return Err(SAME_RATE
                            .create_without_context(TextComponent::text(clock_name), rate_text));
                    }
                    guard.set_rate(rate);
                    guard.clone()
                };
                level_time.send_time(&world);
                context.source.send_feedback(
                    sculith_macros::translate_cross!(
                        translation::java::COMMANDS_TIME_RATE,
                        translation::bedrock::COMMANDS_TIME_SET,
                        TextComponent::text(clock_name),
                        rate_text
                    ),
                    true,
                );
                Ok(1)
            }
        }
    }
}

fn full_pack(source: &CommandSource) -> bool {
    source
        .world
        .as_ref()
        .is_some_and(|world| world.full_vanilla)
}

fn set_branch(has_clock: bool) -> LiteralArgumentBuilder {
    let mut node = literal("set");
    for marker in PresetTime::ALL {
        let executor = || ActionExecutor {
            action: Action::Set(Some(marker)),
            has_clock,
        };
        node = node.then(literal(marker.name).executes(executor())).then(
            literal(format!("minecraft:{}", marker.name))
                .requires(full_pack)
                .executes(executor()),
        );
    }
    node.then(
        argument("time", TimeArgumentType::any()).executes(ActionExecutor {
            action: Action::Set(None),
            has_clock,
        }),
    )
}

fn query_branch(has_clock: bool) -> LiteralArgumentBuilder {
    let mut node = literal("query");
    for (name, mode) in [
        ("time", QueryMode::Time),
        ("gametime", QueryMode::GameTime),
        ("daytime", QueryMode::DayTime),
    ] {
        node = node.then(literal(name).executes(QueryExecutor { mode, has_clock }));
    }
    for timeline in Timeline::ALL {
        let executor = || QueryExecutor {
            mode: QueryMode::Timeline(timeline),
            has_clock,
        };
        let mut bare = literal(timeline.name);
        if timeline.name != "day" {
            bare = bare.requires(full_pack);
        }
        node = node.then(bare.executes(executor())).then(
            literal(format!("minecraft:{}", timeline.name))
                .requires(full_pack)
                .executes(executor()),
        );
    }
    node
}

macro_rules! build_branches {
    ($builder:expr, $has_clock:expr) => {{
        let add_node = literal("add").then(
            argument("time", TimeArgumentType::new(i32::MIN)).executes(ActionExecutor {
                action: Action::Add,
                has_clock: $has_clock,
            }),
        );

        let pause_node = literal("pause").executes(ActionExecutor {
            action: Action::Pause,
            has_clock: $has_clock,
        });
        let resume_node = literal("resume").executes(ActionExecutor {
            action: Action::Resume,
            has_clock: $has_clock,
        });

        let rate_node = literal("rate").then(
            argument("rate", FloatArgumentType::new(1.0e-5, 1000.0)).executes(ActionExecutor {
                action: Action::Rate,
                has_clock: $has_clock,
            }),
        );

        $builder
            .then(set_branch($has_clock))
            .then(add_node)
            .then(pause_node)
            .then(resume_node)
            .then(rate_node)
            .then(query_branch($has_clock))
    }};
}

pub(super) static TIME_COMMAND: LazyLock<CommandDetachedNode> = LazyLock::new(|| {
    let of_clock_node = literal("of").then(build_branches!(argument("clock", ClockArgument), true));

    build_branches!(command("time", DESCRIPTION).requires(PERMISSION), false)
        .then(of_clock_node)
        .build()
});

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(TIME_COMMAND.clone());
}

#[cfg(test)]
mod tests {
    use super::{PresetTime, Timeline};

    #[test]
    fn named_time_advances_to_next_marker_without_resetting_moon_phase() {
        let [day, noon, night, midnight] = PresetTime::ALL;
        assert_eq!(midnight.next(114_000), 114_000);
        assert_eq!(night.next(114_000), 133_000);
        assert_eq!(noon.next(133_000), 150_000);
        assert_eq!(day.next(150_000), 169_000);
        assert_eq!(noon.next(198_001), 222_000);
    }

    #[test]
    fn timeline_queries_use_their_own_periods() {
        let [day, moon, early, village] = Timeline::ALL;
        assert_eq!(day.at(114_000), 18_000);
        assert_eq!(moon.at(114_000), 114_000);
        assert_eq!(moon.at(198_001), 6_001);
        assert_eq!(early.at(198_001), 198_001);
        assert_eq!(village.at(198_001), 6_001);
    }
}

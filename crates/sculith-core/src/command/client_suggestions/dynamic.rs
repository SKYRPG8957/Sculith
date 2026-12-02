use sculith_protocol::bedrock::client::SoftEnumData;
use sculith_protocol::java::client::play::ArgumentType;

use crate::command::CommandSource;
use crate::world::scoreboard::ScoreboardCompletion;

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

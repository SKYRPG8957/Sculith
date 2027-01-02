//! Score destinations for /execute store. Resolve the world and holders where
//! the subcommand occurs. A later "as" or "in" must not retarget the write.
use crate::command::argument_builder::{
    ArgumentBuilder, LiteralArgumentBuilder, argument, literal,
};
use crate::command::argument_types::objective::ObjectiveArgumentType;
use crate::command::argument_types::score_holder::ScoreHolderArgumentType;
use crate::command::context::CommandContext;
use crate::command::context::command_source::{ReturnValue, ReturnValueCallable};
use crate::command::node::{RedirectModifier, RedirectModifierResult, Redirection};
use crate::world::World;
use std::sync::{Arc, Weak};

#[derive(Clone, Copy)]
enum StoreMode {
    Result,
    Success,
}

struct ScoreDestination {
    mode: StoreMode,
    world: Weak<World>,
    holders: Vec<String>,
    objective: String,
}

impl ReturnValueCallable for ScoreDestination {
    fn call(&self, result: ReturnValue) {
        let Some(world) = self.world.upgrade() else {
            return;
        };
        let value = match self.mode {
            StoreMode::Result => result.result_value(),
            StoreMode::Success => i32::from(result.success_value()),
        };
        let mut board = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The command may have removed the objective while executing.
        if ObjectiveArgumentType::writable_objective_or_error(&board, &self.objective).is_err() {
            return;
        }
        for holder in &self.holders {
            board.set_score_value(&world, holder, &self.objective, value);
        }
    }
}

fn attach(context: &CommandContext, mode: StoreMode) -> RedirectModifierResult {
    let holders = ScoreHolderArgumentType::get_score_holders(context, "targets")?;
    let objective = ObjectiveArgumentType::get(context, "objective")?;
    let world = context.source.world();
    let board = world
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ObjectiveArgumentType::writable_objective_or_error(&board, objective)?;
    drop(board);

    // Keep the other destinations and command block's own completion callback.
    let mut source = context.source.as_ref().clone();
    source
        .command_result_taker
        .0
        .push(Arc::new(ScoreDestination {
            mode,
            world: Arc::downgrade(world),
            holders: holders.into_iter().map(|holder| holder.name).collect(),
            objective: objective.to_owned(),
        }));
    Ok(vec![Arc::new(source)])
}

pub(super) fn branch() -> LiteralArgumentBuilder {
    let mut store = literal("store");
    for (name, mode) in [
        ("result", StoreMode::Result),
        ("success", StoreMode::Success),
    ] {
        let objective = argument("objective", ObjectiveArgumentType).redirect_with_modifier(
            Redirection::Root,
            RedirectModifier::Custom(Arc::new(move |context| attach(context, mode))),
        );
        let holders = argument("targets", ScoreHolderArgumentType::Multiple).then(objective);
        store = store.then(literal(name).then(literal("score").then(holders)));
    }
    store
}

use crate::command::context::command_context::CommandContext;
use crate::command::context::command_source::CommandSource;

pub use sculith_command::node::*;

pub mod attached {
    pub use sculith_command::node::attached::*;
    pub type AttachedNode =
        sculith_command::node::attached::AttachedNode<crate::command::CommandSource>;
    pub type RootAttachedNode =
        sculith_command::node::attached::RootAttachedNode<crate::command::CommandSource>;
    pub type LiteralAttachedNode =
        sculith_command::node::attached::LiteralAttachedNode<crate::command::CommandSource>;
    pub type CommandAttachedNode =
        sculith_command::node::attached::CommandAttachedNode<crate::command::CommandSource>;
    pub type ArgumentAttachedNode =
        sculith_command::node::attached::ArgumentAttachedNode<crate::command::CommandSource>;
}

pub mod detached {
    pub use sculith_command::node::detached::*;
    pub type DetachedNode =
        sculith_command::node::detached::DetachedNode<crate::command::CommandSource>;
    pub type LiteralDetachedNode =
        sculith_command::node::detached::LiteralDetachedNode<crate::command::CommandSource>;
    pub type CommandDetachedNode =
        sculith_command::node::detached::CommandDetachedNode<crate::command::CommandSource>;
    pub type ArgumentDetachedNode =
        sculith_command::node::detached::ArgumentDetachedNode<crate::command::CommandSource>;
}

pub mod tree {
    pub use sculith_command::node::tree::*;
    pub type Tree = sculith_command::node::tree::Tree<crate::command::CommandSource>;
}

pub mod dispatcher {
    pub use sculith_command::dispatcher::*;
    pub type CommandDispatcher =
        sculith_command::dispatcher::CommandDispatcher<crate::command::CommandSource>;
}

pub type Command = sculith_command::node::Command<CommandSource>;
pub type Requirement = sculith_command::node::Requirement<CommandSource>;
pub type Requirements = sculith_command::node::Requirements<CommandSource>;
pub type RedirectModifier = sculith_command::node::RedirectModifier<CommandSource>;
pub type RedirectModifierResult = sculith_command::node::RedirectModifierResult<CommandSource>;
pub type RedirectModifierExecutor = sculith_command::node::RedirectModifierExecutor<CommandSource>;

/// A struct implementing this trait is able to run with a given context.
pub trait CommandExecutor: Sync + Send {
    /// Executes this executor for a command.
    fn execute(&self, context: &CommandContext) -> sculith_command::node::CommandExecutorResult;

    /// The command must rule out any observable intermediate result callbacks.
    fn try_execute_group(
        &self,
        _context: &CommandContext,
        _sources: &[std::sync::Arc<CommandSource>],
    ) -> Option<i32> {
        None
    }
}

pub struct CommandExecutorAdapter<T>(pub T);

impl<T: CommandExecutor> sculith_command::node::CommandExecutor<CommandSource>
    for CommandExecutorAdapter<T>
{
    fn execute(
        &self,
        context: &sculith_command::context::command_context::CommandContext<'_, CommandSource>,
    ) -> sculith_command::node::CommandExecutorResult {
        self.0.execute(context)
    }

    fn try_execute_group(
        &self,
        context: &CommandContext,
        sources: &[std::sync::Arc<CommandSource>],
    ) -> Option<i32> {
        self.0.try_execute_group(context, sources)
    }
}

pub struct ArcCommandExecutorAdapter(pub std::sync::Arc<dyn CommandExecutor>);

impl sculith_command::node::CommandExecutor<CommandSource> for ArcCommandExecutorAdapter {
    fn execute(
        &self,
        context: &sculith_command::context::command_context::CommandContext<'_, CommandSource>,
    ) -> sculith_command::node::CommandExecutorResult {
        self.0.execute(context)
    }

    fn try_execute_group(
        &self,
        context: &CommandContext,
        sources: &[std::sync::Arc<CommandSource>],
    ) -> Option<i32> {
        self.0.try_execute_group(context, sources)
    }
}

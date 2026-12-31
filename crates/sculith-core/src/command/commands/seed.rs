use crate::command::argument_builder::{ArgumentBuilder, command};
use crate::command::context::command_context::CommandContext;
use crate::command::node::detached::CommandDetachedNode;
use crate::command::node::dispatcher::CommandDispatcher;
use crate::command::node::{CommandExecutor, CommandExecutorResult};
use sculith_data::translation;
use sculith_util::PermissionLvl;
use sculith_util::permission::{Permission, PermissionDefault, PermissionRegistry};
use sculith_util::text::click::ClickEvent;
use sculith_util::text::hover::HoverEvent;
use sculith_util::text::{TextComponent, color::NamedColor};
use sculith_util::world_seed::Seed;
use std::borrow::Cow;
use std::sync::LazyLock;

const DESCRIPTION: &str = "Displays the world seed.";
const PERMISSION: &str = "minecraft:command.seed";

struct SeedCommandExecutor;

pub(super) static SEED_COMMAND: LazyLock<CommandDetachedNode> = LazyLock::new(|| {
    command("seed", DESCRIPTION)
        .requires(PERMISSION)
        .executes(SeedCommandExecutor)
        .build()
});

fn create_copy_on_click_text(seed: Seed) -> TextComponent {
    let content = seed.to_string();
    // A Bedrock text packet flattens translation parameters to strings.
    TextComponent::translate_cross(
        translation::java::COMMANDS_SEED_SUCCESS,
        translation::bedrock::COMMANDS_SEED_SUCCESS,
        [TextComponent::text("[")
            .add_child(
                TextComponent::text(content.clone())
                    .hover_event(HoverEvent::show_text(TextComponent::translate_cross(
                        translation::java::CHAT_COPY_CLICK,
                        translation::java::CHAT_COPY_CLICK,
                        [],
                    )))
                    .click_event(ClickEvent::CopyToClipboard {
                        value: Cow::from(content),
                    })
                    .color_named(NamedColor::Green),
            )
            .add_text("]")],
    )
}

impl CommandExecutor for SeedCommandExecutor {
    fn execute(&self, context: &CommandContext) -> CommandExecutorResult {
        let seed = context.world().level.seed;

        context
            .source
            .send_feedback(create_copy_on_click_text(seed), false);

        Ok(seed.0 as i32)
    }
}

pub fn register(dispatcher: &mut CommandDispatcher, registry: &PermissionRegistry) {
    registry.register_permission_or_panic(Permission::new(
        PERMISSION,
        DESCRIPTION,
        // Dedicated servers require permission level 2 for /seed.
        PermissionDefault::Op(PermissionLvl::Two),
    ));

    dispatcher.register(SEED_COMMAND.clone());
}

#[cfg(test)]
mod tests {
    use super::*;
    use sculith_util::text::TextContent;

    #[test]
    fn copied_seed_round_trips_through_level_seed() -> Result<(), &'static str> {
        for signed in [i64::MIN, -1, 0, 1, i64::MAX] {
            let seed = Seed(signed as u64);
            let text = create_copy_on_click_text(seed);
            let TextContent::Translate { with, .. } = text.0.content.as_ref() else {
                return Err("missing seed translation");
            };
            let digits = with
                .first()
                .and_then(|arg| arg.extra.first())
                .ok_or("missing seed")?;
            let Some(ClickEvent::CopyToClipboard { value }) = digits.style.click_event.as_ref()
            else {
                return Err("missing seed clipboard action");
            };
            assert_eq!(value.as_ref(), signed.to_string());
            assert_eq!(digits.to_bedrock_string(), value.as_ref());
            assert_eq!(Seed::from(value.as_ref()).0, seed.0);
        }
        Ok(())
    }
}

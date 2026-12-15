# SPDX-License-Identifier: MIT OR Apache-2.0
"""A minimal Sculith plugin written in Python against the real v0.1 WIT."""

from componentize_py_types import Err
from wit import WorldExports, guest
from wit.exports.sculith.plugin_v0_1.metadata import PluginMetadata, guest as metadata_guest
from wit.imports.sculith.plugin_v0_1.command import (
    CommandError_InvalidRequirement,
    CommandSender,
    CommandSuggestions,
    ConsumedArgs,
    SuggestionRequest,
)
from wit.imports.sculith.plugin_v0_1.context import Context
from wit.imports.sculith.plugin_v0_1.event import (
    Event,
    Event_PlayerJoinEvent,
    EventPriority,
    EventType,
)
from wit.imports.sculith.plugin_v0_1.logging import Level, log
from wit.imports.sculith.plugin_v0_1.server import Server
from wit.imports.sculith.plugin_v0_1.text import TextComponent
from wit.imports.sculith.plugin_v0_1.world import ChunkBuffer, Entity, GenerationPhase

WELCOME_HANDLER = 1


@metadata_guest
class Metadata:
    def get_metadata(self) -> PluginMetadata:
        return PluginMetadata(
            name="python-welcome",
            version="0.1.0",
            authors=["Sculith contributors"],
            description="Show a private action-bar greeting when a player joins.",
            dependencies=[],
            permissions=[],
        )


@guest
class Plugin(WorldExports):
    def init_plugin(self) -> None:
        pass

    def on_load(self, context: Context) -> None:
        context.register_event(
            WELCOME_HANDLER, EventType.PLAYER_JOIN_EVENT, EventPriority.NORMAL, False,
        )
        log(Level.INFO, "python-welcome loaded")

    def on_unload(self, context: Context) -> None:
        log(Level.INFO, "python-welcome unloaded")

    def handle_event(self, event_id: int, server: Server, event: Event) -> Event:
        if (
            event_id == WELCOME_HANDLER
            and isinstance(event, Event_PlayerJoinEvent)
            and not event.value.cancelled
        ):
            event.value.player.show_actionbar(TextComponent.text("Welcome to Sculith!"))
        return event

    # The WIT world requires these exports even though this plugin does not
    # register commands, tasks, AI goals, IPC handlers, or generators.
    def handle_command(
        self, command_id: int, sender: CommandSender, server: Server, args: ConsumedArgs,
    ) -> int:
        raise Err(CommandError_InvalidRequirement())

    def handle_command_suggestion(
        self, handler_id: int, sender: CommandSender, server: Server, request: SuggestionRequest,
    ) -> CommandSuggestions:
        return CommandSuggestions(start=0, length=0, values=[])

    def handle_task(self, handler_id: int, server: Server) -> None:
        pass

    def handle_ipc_message(self, sender: str, message: bytes) -> bytes:
        raise Err("This plugin does not accept IPC messages.")

    def handle_ai_goal_can_start(self, goal_id: int, server: Server, entity: Entity) -> bool:
        return False

    def handle_ai_goal_should_continue(self, goal_id: int, server: Server, entity: Entity) -> bool:
        return False

    def handle_ai_goal_start(self, goal_id: int, server: Server, entity: Entity) -> None:
        pass

    def handle_ai_goal_tick(self, goal_id: int, server: Server, entity: Entity) -> None:
        pass

    def handle_ai_goal_stop(self, goal_id: int, server: Server, entity: Entity) -> None:
        pass

    def handle_generate_phase(
        self, generator_id: int, phase: GenerationPhase, chunk: ChunkBuffer,
    ) -> None:
        pass

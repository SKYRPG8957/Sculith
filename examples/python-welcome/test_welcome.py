# SPDX-License-Identifier: MIT OR Apache-2.0
import unittest
from unittest.mock import Mock, patch

from wit.imports.sculith.plugin_v0_1.event import (
    Event_PlayerJoinEvent,
    EventPriority,
    EventType,
    PlayerJoinEventData,
)

from welcome import Plugin, WELCOME_HANDLER


class WelcomeTests(unittest.TestCase):
    def test_load_subscribes_only_to_join_events(self):
        context = Mock()
        with patch("welcome.log"):
            Plugin().on_load(context)
        context.register_event.assert_called_once_with(
            WELCOME_HANDLER, EventType.PLAYER_JOIN_EVENT, EventPriority.NORMAL, False,
        )

    def test_matching_join_sends_one_private_message_and_preserves_event(self):
        player = Mock()
        event = Event_PlayerJoinEvent(PlayerJoinEventData(player, Mock(), False))
        message = object()
        with patch("welcome.TextComponent.text", return_value=message):
            self.assertIs(Plugin().handle_event(WELCOME_HANDLER, Mock(), event), event)
        player.show_actionbar.assert_called_once_with(message)

    def test_cancelled_or_unknown_handler_sends_nothing(self):
        player = Mock()
        active = Event_PlayerJoinEvent(PlayerJoinEventData(player, Mock(), False))
        cancelled = Event_PlayerJoinEvent(PlayerJoinEventData(player, Mock(), True))
        self.assertIs(Plugin().handle_event(WELCOME_HANDLER + 1, Mock(), active), active)
        self.assertIs(Plugin().handle_event(WELCOME_HANDLER, Mock(), cancelled), cancelled)
        player.show_actionbar.assert_not_called()

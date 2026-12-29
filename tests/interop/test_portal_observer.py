"""A respawn and the first position in the new dimension can arrive separately."""

import struct
import unittest
from unittest.mock import Mock, patch

import full_pack_encounters as encounters
from java_profiles import PROFILES
from shared_resources import Fields, varint


class PortalPositionTests(unittest.TestCase):
    origin = (2264.5, 100.0, 8.5)
    destination = (279.5, 97.0, 1.5)

    def travel(self, arrival):
        profile = PROFILES[encounters.PROTOCOL]
        viewer = encounters.Observer.__new__(encounters.Observer)
        viewer.cb = profile["clientbound"]["play"]
        viewer.sb = profile["serverbound"]["play"]
        viewer.respawns = viewer.corrections = 0
        viewer.position = self.origin
        viewer.send = Mock()
        viewer.query = Mock()
        clock = 0.0

        def receive(name, data=b""):
            packet = viewer.cb[name], Fields(data)
            with patch.object(encounters.JavaViewer, "receive", return_value=packet):
                viewer.event()

        def position(coords):
            receive("player_position", varint(1) + struct.pack(">ddd", *coords) + bytes(32))

        def pump(seconds):
            nonlocal clock
            clock += seconds
            if not viewer.respawns:
                receive("respawn")
            if arrival is not None and clock >= arrival and viewer.position == self.origin:
                position(self.destination)

        viewer.teleport = lambda _, *coords: position(coords)
        viewer.pump = pump
        with patch.object(encounters, "time") as timer:
            timer.monotonic.side_effect = lambda: clock
            result = encounters.cross(viewer, "overworld", "the_nether", self.origin)
        for sent in viewer.send.call_args_list:
            self.assertNotEqual(sent.args[0], viewer.sb["move_player_pos"])
        return result

    def test_delayed_destination_supersedes_source_teleport(self):
        self.assertEqual(self.travel(1.25), self.destination)

    def test_immediate_destination_is_not_missed(self):
        self.assertEqual(self.travel(0), self.destination)

    def test_missing_destination_never_returns_the_source(self):
        with self.assertRaises(TimeoutError):
            self.travel(None)

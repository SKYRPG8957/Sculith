"""The archive client must overlap the Bedrock probe, then leave before inventory tests."""

from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
from zipfile import ZipFile

import shared_resources


class JavaFrameTests(unittest.TestCase):
    @staticmethod
    def client(compression):
        client = shared_resources.Java.__new__(shared_resources.Java)
        client.compression = compression
        client.socket = Mock()
        return client

    def test_section_entries_keep_state_and_local_position_separate_from_lengths(self):
        # Two adjacent jukeboxes from 26.3 and 26.4/26.4.1 section packets.
        for payload, state in (("0280d1ee1081d1ee10", 8634), ("0280f1d51181f1d511", 9047)):
            with self.subTest(state=state):
                data = bytes.fromhex(payload)
                fields = shared_resources.Fields(data)
                entries = [fields.section_change() for _ in range(fields.vi())]
                self.assertEqual(entries, [(0x880, state), (0x881, state)])
                self.assertEqual(fields.rest(), b"")
                with self.assertRaises(AssertionError):
                    shared_resources.Fields(data[1:]).vi()

    def test_section_entry_bounds(self):
        fields = shared_resources.Fields(bytes.fromhex("00ffffff7f"))
        self.assertEqual(fields.section_change(), (0, 0))
        self.assertEqual(fields.section_change(), (4095, 65535))
        with self.assertRaises(AssertionError):
            shared_resources.Fields(b"\x80").section_change()
        with self.assertRaises(ValueError):
            shared_resources.Fields(b"\x80" * 4 + b"\x01").section_change()

    def test_fragmented_frames_preserve_packet_boundaries_and_rewind(self):
        for threshold in (None, 64, 0):
            with self.subTest(compression=threshold):
                client = self.client(threshold)
                packets = ((1, b""), (127, b"pos"), (128, bytes(range(256))), (256, b"end"))
                wire = b"".join(client.frame(pid, body) for pid, body in packets)
                client.socket.recv.side_effect = (bytes([byte]) for byte in wire)
                for pid, body in packets:
                    actual, fields = client.receive()
                    self.assertEqual((actual, fields.rest()), (pid, body))
                    # The cross-edition chest probe replays the packet from its ID.
                    fields.offset = 0
                    self.assertEqual((fields.vi(), fields.rest()), (pid, body))
                self.assertEqual(client.socket.recv.call_count, len(wire))

    def test_varint_bounds_and_truncated_frames(self):
        encoded = shared_resources.varint
        limit = shared_resources.LIMIT
        for raw in (b"", b"\x80", b"\x80" * 5 + b"\x00", encoded(limit + 1)):
            with self.assertRaises(AssertionError):
                shared_resources.Fields(raw).vi()
        self.assertEqual(shared_resources.Fields(encoded(limit)).vi(), limit)
        for compression, wire, error in (
            (None, b"\x00", AssertionError),
            (None, b"\x80" * 5, AssertionError),
            (None, encoded(limit + 1), AssertionError),
            (None, b"\x80", EOFError),
            (None, b"\x03\x00\x01", EOFError),
            (64, b"\x01\x00", AssertionError),
            (64, b"\x02\x80\x00", AssertionError),
            (64, b"\x04" + encoded(limit + 1), AssertionError),
        ):
            client = self.client(compression)
            client.socket.recv.side_effect = [bytes([byte]) for byte in wire] + [b""]
            with self.subTest(wire=wire), self.assertRaises(error):
                client.receive()


class ResourceClientTests(unittest.TestCase):
    def test_resource_client_exits_once_before_inventory(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "fixture").mkdir()
            client = Mock()
            client.join_with_resources.return_value = {}

            def start(*args, stdout, **kwargs):
                stdout.write("Server is now running\nmob_drops set false\n")
                stdout.flush()
                return Mock(returncode=0)

            def bedrock(command, **kwargs):
                client.socket.close.assert_not_called()
                self.assertIn("--pack-output", command)
                source = root / "source"
                with ZipFile(root / "bedrock.mcpack", "w") as archive:
                    for entry in source.rglob("*"):
                        if entry.is_file():
                            archive.write(entry, entry.relative_to(source))
                with ZipFile(root / "java.zip", "w") as archive:
                    archive.writestr("pack.mcmeta", "{}")
                    archive.writestr("assets/sculith/models/sculith/demo_statue.json", "{}")
                    archive.write(source / "sounds/sculith_demo.ogg", "assets/sculith/sounds/demo_tone.ogg")
                return subprocess.CompletedProcess(command, 0, "", "")

            def inventory(*args):
                client.socket.close.assert_called_once_with()
                return "checked"

            argv = ["shared_resources.py", "server", "probe", "--world", str(root / "fixture"),
                    "--inventory-requests", "--storage-inventory"]
            with (
                patch("sys.argv", argv),
                patch("shared_resources.tempfile.mkdtemp", return_value=directory),
                patch("shared_resources.free_port", side_effect=[25565, 19132]),
                patch("shared_resources.subprocess.Popen", side_effect=start),
                patch("shared_resources.subprocess.run", side_effect=bedrock) as run,
                patch("shared_resources.Java", return_value=client),
                patch("shared_resources.time.sleep"),
                patch("inventory_requests.check", side_effect=inventory) as requests,
                patch("storage_inventory.check", side_effect=inventory) as storage,
            ):
                shared_resources.main()

            run.assert_called_once()
            requests.assert_called_once()
            storage.assert_called_once()
            client.socket.close.assert_called_once_with()

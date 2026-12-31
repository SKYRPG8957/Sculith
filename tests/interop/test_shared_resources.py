"""The archive client must overlap the Bedrock probe, then leave before inventory tests."""

import errno
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock, Mock, patch
from zipfile import ZipFile

import shared_resources


class EditionPortTests(unittest.TestCase):
    def test_listeners_can_bind_together(self):
        java, bedrock = shared_resources.edition_ports()
        self.assertNotEqual(java, bedrock)
        with socket.socket() as server, socket.socket() as tcp, socket.socket(type=socket.SOCK_DGRAM) as udp:
            server.bind(("127.0.0.1", java))
            tcp.bind(("127.0.0.1", bedrock))
            udp.bind(("127.0.0.1", bedrock))

    def test_busy_udp_port_retries_both_bedrock_listeners(self):
        listeners = [MagicMock() for _ in range(5)]
        java, tcp1, udp1, tcp2, udp2 = listeners
        java.getsockname.return_value = ("127.0.0.1", 25565)
        tcp1.getsockname.return_value = ("127.0.0.1", 19132)
        tcp2.getsockname.return_value = ("127.0.0.1", 19133)
        udp1.bind.side_effect = OSError(errno.EADDRINUSE, "busy")
        for stream in listeners:
            stream.__enter__.return_value = stream
        with patch("shared_resources.socket.socket", side_effect=listeners):
            self.assertEqual(shared_resources.edition_ports(), (25565, 19133))
        udp1.bind.assert_called_once_with(tcp1.getsockname.return_value)
        udp2.bind.assert_called_once_with(tcp2.getsockname.return_value)
        for stream in listeners:
            stream.__exit__.assert_called_once()


class JavaFrameTests(unittest.TestCase):
    @staticmethod
    def client(compression):
        client = shared_resources.Java.__new__(shared_resources.Java)
        client.compression = compression
        client.socket = Mock()
        return client

    def test_sound_and_named_stop_follow_the_negotiated_version(self):
        # Frozen packet IDs, independent of the profiles used by the client.
        name = shared_resources.string("sculith:demo_tone")
        sound = b"\0" + name + b"\0\0" + struct.pack(">iiiffq", -10, -484, 31, 2.5, .75, 1)
        for protocol, sound_id, stop_id in ((777, 119, 121), (778, 120, 122), (779, 120, 122)):
            with self.subTest(protocol=protocol):
                other_sound, other_stop = (120, 122) if protocol == 777 else (119, 121)
                frames = [(3, b"\x40")]
                if protocol != 777:
                    frames.append((6, b"\x02"))
                # Invalid decoys from the other version must never be decoded.
                frames.extend([(2, b""), (other_sound, b""), (sound_id, sound),
                               (other_stop, b""), (stop_id, b"\x02" + name)])
                with (
                    patch("shared_resources.socket.create_connection"),
                    patch.object(shared_resources.Java, "receive", side_effect=[
                        (pid, shared_resources.Fields(body)) for pid, body in frames
                    ]),
                ):
                    client = shared_resources.Java(25565, protocol=protocol)
                    client.check_plugin_sounds()
                    client.socket.sendall.assert_called_with(client.frame(44, b""))

    def test_join_event_must_name_the_correct_protocol_for_each_edition(self):
        check = shared_resources.joined_protocol
        log = ("PROBE_JOIN player=ResourceJava protocol=779\n"
               "PROBE_JOIN player=ForkProbe protocol=2259\n")
        self.assertEqual(check(log, "ResourceJava", {779}), 779)
        self.assertEqual(check(log, "ForkProbe", {2225, 2259}), 2259)
        for line in ("", log, log.replace("protocol=779", ""),
                     log + "PROBE_JOIN player=ResourceJava protocol=777"):
            with self.assertRaises(AssertionError):
                check(line, "ResourceJava", {777})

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
                patch("shared_resources.edition_ports", return_value=(25565, 19132)),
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

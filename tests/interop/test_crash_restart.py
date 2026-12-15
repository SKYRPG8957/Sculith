import json
import os
from pathlib import Path
import stat
import tempfile
import textwrap
import unittest

from crash_restart import run_trial


@unittest.skipUnless(os.name == "posix", "test fixture uses a POSIX executable")
class CrashTrialTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.fixture = self.root / "fixture"
        self.fixture.mkdir()
        (self.fixture / "level.dat").write_bytes(b"original")
        self.output = self.root / "report"

    def binary(self, persists=True):
        binary = self.root / "server"
        binary.write_text("#!/usr/bin/env python3\n" + textwrap.dedent(f"""
            from pathlib import Path
            import sys

            level = Path("world/level.dat")
            block = level.read_bytes() == b"durable"
            print("Server is now running", flush=True)
            for line in sys.stdin:
                command = line.split()
                if command[0] == "setblock":
                    block = True
                elif command[0] == "save-all":
                    if block and {persists!r}:
                        level.write_bytes(b"durable")
                    print("Saved the game", flush=True)
                elif command[0] == "execute":
                    if (command[1] == "if") == block:
                        print("Set " + command[-2] + " for " + command[-3] + " to 1", flush=True)
                elif command[0] == "stop":
                    print("The server has stopped.", flush=True)
                    break
            """))
        binary.chmod(stat.S_IRWXU)
        return binary

    def report(self):
        return json.loads((self.output / "report.json").read_text())

    def test_verified_restart_does_not_modify_source_world(self):
        run_trial(self.binary(), self.fixture, self.output, (0, -60, 0), 3)
        evidence = self.report()
        self.assertEqual(evidence["status"], "passed")
        self.assertTrue(evidence["confirmed_flush"])
        self.assertTrue(evidence["confirmed_restart_marker"])
        self.assertLess(evidence["forced_exit_code"], 0)
        self.assertEqual(evidence["restart_exit_code"], 0)
        self.assertEqual((self.fixture / "level.dat").read_bytes(), b"original")

    def test_failed_restart_preserves_failure_evidence(self):
        with self.assertRaisesRegex(RuntimeError, "restart.*marker"):
            run_trial(self.binary(False), self.fixture, self.output, (0, -60, 0), 2)
        self.assertEqual(self.report()["status"], "failed")
        self.assertFalse(self.report()["confirmed_restart_marker"])
        self.assertTrue((self.output / "restart.log").is_file())

    def test_linked_source_content_is_refused(self):
        (self.fixture / "external").symlink_to(self.root)
        with self.assertRaisesRegex(ValueError, "symbolic link"):
            run_trial(self.binary(), self.fixture, self.output, (0, -60, 0), 3)
        self.assertFalse(self.output.exists())

    def test_never_writes_output_into_source_or_existing_paths(self):
        with self.assertRaises(ValueError):
            run_trial(self.binary(), self.fixture, self.fixture / "inside", (0, -60, 0), 3)
        self.output.mkdir()
        (self.output / "keep").write_bytes(b"unchanged")
        with self.assertRaises(FileExistsError):
            run_trial(self.binary(), self.fixture, self.output, (0, -60, 0), 3)
        self.assertEqual((self.output / "keep").read_bytes(), b"unchanged")

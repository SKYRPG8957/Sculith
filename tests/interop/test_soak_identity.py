"""A long run must refer to the promised executable and unchanged captured bytes."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

from soak_identity import pin_process, write_proof, verified_capture


class SoakIdentityTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.csv = self.root / "soak.csv"
        self.csv.write_text("elapsed_s,identity,rss_kib,tps,mspt\n0,1,50,20,1\n")
        self.proof = self.root / "soak.proof.json"
        self.expected = "a" * 64

    @unittest.skipUnless(Path("/proc/self/exe").exists(), "Linux /proc required")
    def test_checks_actual_running_executable(self):
        with Path(sys.executable).open("rb") as binary:
            expected = hashlib.file_digest(binary, "sha256").hexdigest()
        pin = pin_process(os.getpid(), expected)
        self.assertTrue(pin.matches())
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            pin_process(os.getpid(), "f" * 64)

    @unittest.skipUnless(Path("/proc/self/exe").exists() and shutil.which("sleep"), "Linux /proc and sleep required")
    def test_detects_exec_replacement_without_a_new_pid(self):
        with Path(sys.executable).open("rb") as binary:
            expected = hashlib.file_digest(binary, "sha256").hexdigest()
        program = (
            "import os,sys; print('ready', flush=True); sys.stdin.readline();"
            "os.execv(sys.argv[1], [sys.argv[1], '4'])"
        )
        with subprocess.Popen([sys.executable, "-c", program, shutil.which("sleep")],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as actor:
            try:
                self.assertEqual(actor.stdout.readline().strip(), "ready")
                pin = pin_process(actor.pid, expected)
                self.assertTrue(pin.matches())
                actor.stdin.write("replace\n")
                actor.stdin.flush()
                deadline = time.monotonic() + 2
                while pin.matches() and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertIsNone(actor.poll(), "the exec target should still have the same live PID")
                self.assertFalse(pin.matches())
            finally:
                if actor.poll() is None:
                    actor.terminate()

    def test_report_rejects_different_binary_profile_and_changed_capture(self):
        write_proof(self.proof, self.csv, self.expected, "24h", 60, 0)
        status, observed = verified_capture(self.proof, self.csv, self.expected, "24h", 60)
        self.assertEqual(status, 0)
        self.assertEqual(observed, self.csv.read_bytes())
        with self.assertRaisesRegex(ValueError, "candidate"):
            verified_capture(self.proof, self.csv, "b" * 64, "24h", 60)
        with self.assertRaisesRegex(ValueError, "profile"):
            verified_capture(self.proof, self.csv, self.expected, "72h", 60)
        self.csv.write_bytes(self.csv.read_bytes() + b"later\n")
        with self.assertRaisesRegex(ValueError, "capture"):
            verified_capture(self.proof, self.csv, self.expected, "24h", 60)

    def test_failed_capture_does_not_get_a_passing_proof_and_never_overwrites(self):
        write_proof(self.proof, self.csv, self.expected, "24h", 60, 1)
        self.assertEqual(verified_capture(self.proof, self.csv, self.expected, "24h", 60)[0], 1)
        with self.assertRaises(FileExistsError):
            write_proof(self.proof, self.csv, self.expected, "24h", 60, 0)
        self.assertEqual(verified_capture(self.proof, self.csv, self.expected, "24h", 60)[0], 1)

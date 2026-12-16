"""Safety contract for the optional packaged Linux unit; does not start it."""
import configparser
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


UNIT = Path(__file__).with_name("sculith.service")


class SystemdUnitTests(unittest.TestCase):
    def test_runtime_has_unprivileged_working_directory_and_bounded_restart(self):
        unit = configparser.ConfigParser()
        self.assertEqual(unit.read(UNIT), [str(UNIT)])
        self.assertEqual(unit["Service"]["User"], "sculith")
        self.assertEqual(unit["Service"]["KillSignal"], "SIGINT")
        self.assertEqual(unit["Service"]["Restart"], "on-failure")
        self.assertEqual(unit["Unit"]["StartLimitBurst"], "3")
        self.assertEqual(unit["Service"]["WorkingDirectory"], "/var/lib/sculith")
        self.assertEqual(unit["Service"]["ProtectSystem"], "strict")

    @unittest.skipUnless(shutil.which("systemd-analyze"), "systemd not installed")
    def test_systemd_parser_accepts_unit_without_starting_service(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / UNIT.name
            shutil.copyfile(UNIT, path)
            check = lambda flags, env: subprocess.run(
                ["systemd-analyze", *flags, "verify", str(path)], env=env,
                timeout=20, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            result = check([], os.environ)
            if result.returncode and "Failed to create directory '/run/systemd/': Read-only file system" in result.stdout:
                result = check(["--user"], {**os.environ, "XDG_RUNTIME_DIR": folder})
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertNotIn("Unknown key", result.stdout)
            self.assertNotIn("ignoring", result.stdout)


if __name__ == "__main__":
    unittest.main()

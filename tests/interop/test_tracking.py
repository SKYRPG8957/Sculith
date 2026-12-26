from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from shared_resources import run_tracking_probe


class TrackingDiagnosticsTests(unittest.TestCase):
    def test_dial_deadline_is_one_failure_without_prior_session_or_ice_address(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            journal = root / "logs/nethernet.log"
            journal.parent.mkdir()
            journal.write_text("ms=0 session=1 offer\nms=1 session=1 login_received\n")

            def dial(command, *, stdout, stderr, timeout):
                stdout.write("TRACK Bedrock=2225 --tracking-data-events DialContext\n"
                             "TRACK send RequestNetworkSettings\n"
                             "FAIL: dial: dial minecraft 192.0.2.8:19132: context deadline exceeded\n")
                with journal.open("a") as events:
                    events.write("ms=2 session=2 offer transport=http\nms=3 session=1 disconnected\n"
                                 "ms=4 session=2 network_settings protocol=2225\n")
                return subprocess.CompletedProcess(command, 1)

            with patch("shared_resources.subprocess.run", side_effect=dial) as run:
                with self.assertRaises(AssertionError) as failure:
                    run_tracking_probe(root, "probe", 19132, "--tracking-data-events", "TrackerDataNative")
            run.assert_called_once()
            message = str(failure.exception)
            self.assertIn("--tracking-data-events exit 1 dial: context deadline exceeded", message)
            self.assertIn("TRACK send RequestNetworkSettings", message)
            self.assertTrue(message.endswith("NetherNet offer network_settings"), message)
            self.assertNotIn("192.0.2.8", message)

    def test_spawn_process_timeout_keeps_partial_log(self):
        def blocked(command, *, stdout, stderr, timeout):
            stdout.write("TRACK DoSpawn\n")
            raise subprocess.TimeoutExpired(command, timeout)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with patch("shared_resources.subprocess.run", side_effect=blocked) as run:
                with self.assertRaisesRegex(AssertionError, "--tracking-events process timeout after 35s") as failure:
                    run_tracking_probe(root, "probe", 19132, "--tracking-events", "TrackerNative")
            run.assert_called_once()
            self.assertIn("TRACK DoSpawn", str(failure.exception))
            self.assertEqual((root / "TrackerNative.log").read_text(), "TRACK DoSpawn\n")

"""The archive client must overlap the Bedrock probe, then leave before inventory tests."""

from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
from zipfile import ZipFile

import shared_resources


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

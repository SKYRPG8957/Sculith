"""Run the local wrapper with a deterministic child, not an actual game server."""

from pathlib import Path
import tempfile
import unittest

from staging_restart_smoke import smoke

FIXTURE = """#!/usr/bin/env python3
import pathlib
import sys
assert sys.argv[1:] == ['--offline']
config = pathlib.Path('server.properties').read_text()
assert 'engine.networking.java.enabled=false' in config
assert 'engine.networking.bedrock.enabled=false' in config
p = pathlib.Path('world/level.dat')
boots = int(p.read_text()) if p.exists() else 0
print('Server is now running', flush=True)
for line in sys.stdin:
    if line.strip() == 'tps':
        print('TPS: 20.0 MSPT: 3.00ms', flush=True)
    elif line.strip() == 'save-all flush':
        p.parent.mkdir(exist_ok=True)
        p.write_text(str(boots + 1))
        print('Saved the game', flush=True)
    elif line.strip() == 'stop':
        print('The server has stopped.', flush=True)
        break
"""


class RestartSmokeTest(unittest.TestCase):
    def test_two_bounded_sessions_share_only_disposable_metadata(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            exe = root / "fixture.py"
            exe.write_text(FIXTURE)
            exe.chmod(0o700)
            result = smoke(exe, root, 0)
            self.assertEqual(result["status"], "startup_restart_smoke_pass")
            self.assertEqual(result["first"]["sampled_tps"], 20)
            self.assertGreater(result["restart"]["rss_kib"], 0)
            self.assertEqual((root / "world/level.dat").read_text(), "2")


if __name__ == "__main__":
    unittest.main()

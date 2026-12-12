"""Check player-link storage and authentication requirements on a built server."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import uuid


def check(server, root, *settings, arguments=("--check",), valid=True, count=0):
    config = root / "server.properties"
    config.write_text("\n".join((
        "config-version=1", "update-checks=false", "java-enabled=true",
        "level-name=shared-world", *settings, "",
    )), encoding="utf-8")
    result = subprocess.run(
        [server, *arguments], cwd=root, env=dict(os.environ, SCULITH_NO_UPDATE="1", NO_COLOR="1"),
        input="stop\n", stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        encoding="utf-8", errors="replace", timeout=30, check=False,
    )
    assert (result.returncode == 0) == valid, result.stdout
    if valid and count:
        assert f"Shared player saves: {count}" in result.stdout, result.stdout
    if not valid:
        assert "player link" in result.stdout.lower(), result.stdout
    assert "Server is now running" not in result.stdout, result.stdout
    assert not (root / "shared-world/level.dat").exists()
    assert not (root / "shared-world/players/data").exists()


def main(server):
    with tempfile.TemporaryDirectory(prefix="sculith-player-links-") as tmp:
        root = Path(tmp)
        enabled = "allow-player-links=true"
        offline = ("--check", "--offline")
        check(server, root, arguments=offline)
        check(server, root, enabled)
        check(server, root, enabled, arguments=offline, valid=False)
        for setting in ("online-mode=false", "java-online-mode=false"):
            check(server, root, enabled, setting, valid=False)
        assert not (root / "shared-world").exists()

        folder = root / "shared-world/players/links"
        folder.mkdir(parents=True)
        record = {key: str(uuid.uuid4()) for key in ("java", "bedrock", "shared")}
        record["keep"] = "bedrock"
        data = json.dumps(record).encode()
        pending = folder / f"{record['shared']}.pending"
        pending.write_bytes(data)
        check(server, root, "allow-player-links=false", count=1)
        check(server, root, arguments=offline, valid=False)
        check(server, root, arguments=("--offline",), valid=False)
        assert pending.read_bytes() == data

        committed = pending.with_suffix(".json")
        committed.write_bytes(data)
        check(server, root, valid=False)
        pending.unlink()
        check(server, root, count=1)
        committed.write_bytes(b"{")
        check(server, root, valid=False)
        assert committed.read_bytes() == b"{"
    print("PASS: player-link checks preserve records and reject incompatible logins before opening a world")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))

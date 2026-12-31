"""Exercise the published Windows server, upgrade its saved world and restore a stopped copy."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import zipfile

from prepare_flat import command, running, wait
from shared_resources import ROOT, write_engine_settings


PUBLISHED = {
    "0.2.5": (
        "f4b158491629c33d03d365d5d6240ee8ed9c545b",
        "509e4fe96ffe9f9aecff56ef8de40f791e7a59b3764bcf3e9c1f93efde78657b",
    ),
    "0.2.6": (
        "24ec73b39817c6912ee99b75348fdf9b3df089c0",
        "d895750bfd15916e5fb0fac85051af9437315920f69aafcf0aecbca12f6c7518",
    ),
    "0.2.7": (
        "ab7d6d7a2941bd2547a1c68c7b41966584e8e1a2",
        "4aa7757368824cb977f21348e55a7f924b4001f5202b08d6a8882177c8c0b658",
    ),
    "0.2.8": (
        "e39c5c057ab4717506c792aaedf6aa2edff317b3",
        "42883c3f354f86e8d65aefa2418a69490626e05af0dac746ca3eed968f58c4b6",
    ),
}


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def snapshot(root):
    return {p.relative_to(root): digest(p) for p in root.rglob("*") if p.is_file()}


def boot(root, revision, expected, replacement=None):
    server = root / "sculith.exe"
    actual = subprocess.check_output([server, "--build-revision"], cwd=root, text=True, timeout=30)
    if actual.strip() != revision:
        raise RuntimeError(f"Wrong server revision {actual!r}")
    log = root / "upgrade.log"
    with running(server, root, log) as process:
        command(process, "forceload add 8 8")
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            command(process, "execute if loaded 8 80 8 run time query daytime")
            time.sleep(0.2)
            if b"The time is " in log.read_bytes():
                break
        else:
            raise RuntimeError("The test column did not load")

        def check_block(block):
            offset = log.stat().st_size
            command(process, f"execute if block 8 80 8 minecraft:{block} run time query gametime")
            wait(process, log, "The game time is ", offset, 15)

        check_block(expected)
        if replacement:
            command(process, f"setblock 8 80 8 minecraft:{replacement}")
            check_block(replacement)
    print(f"WINDOWS_WORLD revision={revision} opened={expected} saved={replacement or expected}", flush=True)


def verify(previous, archive, revision, work, version):
    previous_revision, checksum = PUBLISHED[version]
    if digest(previous) != checksum:
        raise RuntimeError(f"Unexpected v{version} archive")
    root = work / "server with spaces"
    with zipfile.ZipFile(previous) as source:
        source.extractall(root)
    settings = root / "server.properties"
    write_engine_settings(settings, {
        ("", "default_level_name"): '"world"',
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false", ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"', ("world", "spawn_mobs"): "false",
        ("update_checker", "enabled"): "false", ("logging", "color"): "false",
    })
    boot(root, previous_revision, "air", "gold_block")
    data = root / "plugins/data/upgrade"
    data.mkdir(parents=True)
    (data / "settings.toml").write_text("enabled = true\n", encoding="ascii")
    stopped = work / "stopped"
    shutil.copytree(root, stopped, ignore=shutil.ignore_patterns("sculith.exe"))
    protected = snapshot(stopped)
    server = root / "sculith.exe"
    old_hash = digest(server)
    powershell = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
    subprocess.run([
        powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-NonInteractive",
        "-File", ROOT / "tools/windows/update.ps1", "-ArchivePath", archive,
        "-ChecksumPath", str(archive) + ".sha256", "-ServerDirectory", root,
        "-ExpectedRevision", revision,
    ], cwd=work, timeout=120, check=True)
    backups = list(root.glob("sculith-previous-*.exe"))
    if len(backups) != 1 or digest(backups[0]) != old_hash:
        raise RuntimeError("Update did not preserve the published executable")
    for name, original in protected.items():
        if digest(root / name) != original:
            raise RuntimeError(f"Update modified {name}")
    boot(root, revision, "gold_block", "diamond_block")
    boot(root, revision, "diamond_block")
    # Restore the matching stopped world as well as the executable. Never let the
    # previous server open data written by a newer build.
    shutil.copyfile(backups[0], stopped / "sculith.exe")
    boot(stopped, previous_revision, "gold_block")
    print(f"PASS Windows v{version} upgrade, restart and backup restore revision={revision}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path)
    parser.add_argument("archive", type=Path)
    parser.add_argument("revision")
    parser.add_argument("--from-version", choices=PUBLISHED, default="0.2.5")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="sculith-upgrade-") as folder:
        verify(args.previous.resolve(strict=True), args.archive.resolve(strict=True),
               args.revision, Path(folder), args.from_version)

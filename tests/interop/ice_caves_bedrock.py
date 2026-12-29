"""Check live Bedrock biome updates, a reconnect and a cold reload on a flat world."""

import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from java_native import setup
from prepare_flat import command, running, wait
from shared_resources import free_port
from winter_blocks import place_winter_section, winter_fixture


def session(args, root, port, server, log, phase, target=None):
    transcript = root / f"{phase}.log"
    offset = log.stat().st_size
    cli = [args.probe.resolve(strict=True), f"http://127.0.0.1:{port}", "--ice-caves"]
    if target is not None:
        cli.extend(map(str, target))
    with transcript.open("w") as out, subprocess.Popen(
        cli, cwd=root, stdout=out, stderr=subprocess.STDOUT,
    ) as client:
        try:
            if target is None:
                marker = f"ICE_CAVES_READY protocol={args.protocol} "
                wait(client, transcript, marker, seconds=45)
                match = re.search(rf"{marker}cx=(-?\d+) cz=(-?\d+)", transcript.read_text())
                if not match:
                    raise RuntimeError("missing spawn column coordinates")
                target = tuple(map(int, match.groups()))
                x, z = (value * 16 for value in target)
                if args.winter:
                    place_winter_section(server, client, transcript, x, z, args.winter[0])
                command(server, f"fillbiome {x+4} 32 {z+8} {x+11} 39 {z+15} minecraft:ice_caves")
            status = client.wait(timeout=65)
            expected = 196 if args.protocol == 2259 else 46
            marker = (f"PASS ICE_CAVES protocol={args.protocol} cx={target[0]} cz={target[1]} "
                      f"biome={expected} rejoin=")
            marker += "false update=true" if phase == "live" else "true "
            if status or marker not in transcript.read_text(errors="replace"):
                raise RuntimeError(f"{phase} failed to deliver the expected Bedrock biome")
            if args.winter:
                edits, digest = args.winter
                for kind in (("updates", "column") if phase == "live" else ("column",)):
                    signature = f"WINTER_BLOCKS {kind} count={len(edits)} sha256={digest}"
                    if signature not in transcript.read_text(errors="replace"):
                        raise RuntimeError(f"{phase} winter block or water mismatch in {kind}, expected {signature}")
            wait(server, log, f"IceWire{args.protocol} left the game", offset, seconds=20)
            return target
        finally:
            if client.poll() is None:
                client.kill()
                client.wait()
            print(transcript.read_text(errors="replace")[-2000:].strip(), flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("probe", type=Path)
    cli.add_argument("protocol", type=int, choices=(2225, 2259))
    args = cli.parse_args()
    args.winter = winter_fixture() if args.protocol == 2259 else None
    with tempfile.TemporaryDirectory(prefix="ice-caves-bedrock-") as directory:
        root = Path(directory)
        java, port = free_port(), free_port()
        while java == port:
            port = free_port()
        setup(root, java, {
            ("networking.bedrock", "enabled"): "true",
            ("networking.bedrock", "online_mode"): "false",
            ("networking.bedrock.authentication", "enabled"): "false",
            ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{port}"',
            ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("networking.bedrock", "view_distance"): "4",
            ("networking.bedrock", "simulation_distance"): "4",
            ("logging", "color"): "false",
        })
        log = root / "live-server.log"
        with running(args.server, root, log) as process:
            target = session(args, root, port, process, log, "live")
            session(args, root, port, process, log, "reconnect", target)
        log = root / "restart-server.log"
        with running(args.server, root, log) as process:
            session(args, root, port, process, log, "restart", target)
        print(f"PASS ICE_CAVES_BEDROCK protocol={args.protocol} live=true reconnect=true restart=true",
              flush=True)


if __name__ == "__main__":
    main()

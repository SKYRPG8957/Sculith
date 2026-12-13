"""Fly two Bedrock clients in opposite directions on stopped copies of one flat world."""

import argparse
from contextlib import ExitStack
import json
import math
from pathlib import Path
import shutil
import subprocess
import tempfile

from prepare_flat import running
from shared_resources import free_port, write_engine_settings


def flight(root, client, port, radius, cache):
    processes = []
    reports = []
    with ExitStack() as stack:
        for direction in ("east", "west"):
            results = root / f"{direction}.json"
            log = stack.enter_context((root / f"{direction}.log").open("w"))
            cmd = [
                client, "-address", f"127.0.0.1:{port}", "-terrain-travel", "-travel-fly",
                "-travel-chunks", "36", "-travel-speed", "0.55",
                "-travel-radius", str(radius), f"-travel-cache={str(cache).lower()}",
                "-travel-settle", "4s", "-travel-drop-outside-publisher", "-travel-require-nearby",
                "-output", results,
            ]
            if direction == "west":
                cmd.append("-travel-west")
            proc = stack.enter_context(subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT))
            stack.callback(proc.kill)
            processes.append((proc, results))
        failures = []
        for proc, path in processes:
            code = proc.wait(timeout=200)
            if code != 0 or not path.is_file():
                failures.append(path.stem)
                print(path.with_suffix(".log").read_text(encoding="utf-8", errors="replace")[-1700:])
            else:
                reports.append(json.loads(path.read_bytes()))
        if failures:
            raise RuntimeError(f"failed travel probes {failures}")
    east, west = reports
    samples = 0
    for report, reverse in ((east, False), (west, True)):
        axis, diagonal = ("west", "northwest") if reverse else ("east", "southeast")
        legs = report["legs"][1:]
        if [leg["leg"] for leg in legs] != ["leg1_" + axis, "leg2_" + diagonal]:
            raise ValueError("unexpected travel legs")
        if not report["allow_flying"] or report["config"]["cache_enabled"] != cache:
            raise ValueError("creative flight or client cache configuration changed")
        for leg in legs:
            nearby = leg["nearby"]
            if (leg["chunk_radius"] != radius or nearby["moving_samples"] == 0
                    or nearby["missing_5x5_samples"] or nearby["settled_missing_columns"]
                    or leg["rubberbands"] or leg["unresolved_chunk_count"] or leg["unresolved_blob_count"]):
                raise ValueError(f"incomplete travel data for {leg['leg']}")
            samples += nearby["moving_samples"]
    a, b = [r["legs"][-1]["final_pos"] for r in reports]
    separation = math.hypot(a[0] - b[0], a[2] - b[2])
    if separation < 1800 or min(a[0], a[2]) <= 0 or max(b[0], b[2]) >= 0:
        raise ValueError(f"short travel path from {a} to {b}")
    print(f"TRAVEL_PASS radius={radius} cache={cache} samples={samples} missing=0 separation={separation:.2f}", flush=True)


def trial(server, world, client, radius, cache):
    with tempfile.TemporaryDirectory(prefix="sculith-flight-") as directory:
        root = Path(directory)
        port = free_port()
        shutil.copytree(world, root / "world")
        write_engine_settings(root / "server.properties", {
            ("", "allow_nether"): "false", ("", "allow_end"): "false",
            ("", "default_gamemode"): '"Creative"', ("", "force_gamemode"): "true",
            ("networking.java", "enabled"): "false",
            ("networking.bedrock", "online_mode"): "false",
            ("networking.bedrock.authentication", "enabled"): "false",
            ("networking.bedrock.nethernet", "address"): f'"127.0.0.1:{port}"',
            ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
            ("networking.lan_broadcast", "enabled"): "false",
            ("networking.bedrock", "view_distance"): str(radius),
            ("networking.bedrock", "simulation_distance"): "4",
            ("world", "generator"): '"flat"', ("logging", "color"): "false",
        })
        with running(server, root, root / "server.log"):
            flight(root, client, port, radius, cache)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("client", type=Path)
    parser.add_argument("--world", type=Path, required=True)
    args = parser.parse_args()
    failures = []
    for radius in (8, 16):
        for cache in (False, True):
            try:
                trial(args.server, args.world, args.client.resolve(strict=True), radius, cache)
            except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as exc:
                print(f"TRAVEL_FAIL radius={radius} cache={cache} reason={exc}", flush=True)
                failures.append((radius, cache))
    if failures:
        raise SystemExit(f"travel failures {failures}")


if __name__ == "__main__":
    main()

"""Compare Bedrock movement on Sculith and the Dragonfly version pinned by the Go probes."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile

from benchmark_summary import append_summary
from prepare_flat import wait
from shared_resources import free_port, stop_server, write_engine_settings
from world_ticks import WorldTick, measure, read_world, timing_breakdown

ROOT = Path(__file__).resolve().parent
DURATION = 60
EDGE = 3


def instrument(original):
    """Observe the Overworld tick body, retaining the upstream scheduling and game code."""
    start = "func (t ticker) tick(tx *Tx) {"
    unlock = "\tw.set.Unlock()\n\n\tif tryAdvanceDay {"
    imports = 'import (\n\t"maps"'
    for marker in (start, unlock, imports):
        if original.count(marker) != 1:
            raise ValueError("check Dragonfly's current tick boundaries before comparing")
    original = original.replace(imports, 'import (\n\t"fmt"\n\t"maps"')
    original = original.replace(start, "var comparisonEpoch = time.Now()\n\n" + start + "\n\tentered := time.Now()")
    return original.replace(unlock, r'''	w.set.Unlock()
	if w.Dimension() == Overworld {
		defer func() {
			fmt.Printf("DF_WORLD_TICK %d %d %d %d\n", tick, comparisonEpoch.UnixNano() + entered.Sub(comparisonEpoch).Nanoseconds(), time.Since(entered).Nanoseconds(), len(viewers))
		}()
	}

	if tryAdvanceDay {''')


def dragonfly(output):
    # Go forbids overlays inside the module cache. Instrument a temporary copy.
    dependency = json.loads(subprocess.check_output(
        ["go", "mod", "download", "-json", "github.com/df-mc/dragonfly"], cwd=ROOT / "bedrock",
    ))
    module = Path(dependency["Dir"])
    target = output / "dragonfly"
    shutil.copyfile(module / "LICENSE", output / "DRAGONFLY-LICENSE.txt")
    with tempfile.TemporaryDirectory(prefix="sculith-dragonfly-build-") as folder:
        tree = Path(folder) / "source"
        shutil.copytree(module, tree, copy_function=shutil.copyfile)
        tick = tree / "server/world/tick.go"
        tick.write_text(instrument(tick.read_text(encoding="utf-8")), encoding="utf-8")
        subprocess.run(["go", "build", "-mod=readonly", "-o", target, "."], cwd=tree,
                       check=True, env=dict(os.environ, GOWORK="off"))
    print("MOVEMENT_REFERENCE", dependency["Version"], dependency["Sum"], flush=True)
    return target


def settings(kind, root, port):
    address = f"127.0.0.1:{port}"
    if kind == "dragonfly":
        (root / "config.toml").write_text(f"""[Network]
Address = "{address}"
Transport = ["nethernet"]
[Network.NetherNet]
Address = "{address}"
UDPPorts = "{port}"
Domain = "self"
KeyFile = ""
[Server]
AuthEnabled = false
DisableJoinQuitMessages = true
[World]
SaveData = true
[Players]
MaxCount = 150
MaximumChunkRadius = 16
SaveData = true
[Resources]
AutoBuildPack = false
""")
        return "Dragonfly server started."
    write_engine_settings(root / "server.properties", {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("", "default_gamemode"): '"Survival"', ("", "force_gamemode"): "true",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(address),
        ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
        ("networking.lan_broadcast", "enabled"): "false",
        ("networking.bedrock", "max_players"): "150",
        ("networking.bedrock", "view_distance"): "16",
        ("networking.bedrock", "simulation_distance"): "6",
        ("world", "generator"): '"flat"', ("world", "spawn_mobs"): "false",
        ("logging", "color"): "false",
    })
    return "Server is now running"


def profile(kind, log, path):
    if kind == "dragonfly":
        ticks = []
        for line in log.read_text(errors="replace").splitlines():
            if line.startswith("DF_WORLD_TICK "):
                number, start, elapsed, count = map(int, line.split()[1:])
                ticks.append(WorldTick(number, start, start + elapsed, count, 0, False))
        return ticks
    worlds = {line.split("\t")[1] for line in path.read_text().splitlines() if line.startswith("world\t")}
    if len(worlds) != 1:
        raise ValueError(f"expected one measured world, got {len(worlds)}")
    return read_world(path, worlds.pop())


def client_metrics(data):
    """Reject incomplete comparisons even if average input and chunk counts look good."""
    for key in ("players", "spawned", "survived", "clients_granted_radius_16",
                "viewers_with_matched_peer", "known_peer_before_actor_spawn"):
        if data[key] != 100:
            raise ValueError(f"incomplete {key}: {data[key]}")
    if (data["bedrock_protocol"] != 2225 or not data["movement_only"] or data["client_errors"]
            or data["duration_s"] != DURATION + 2 * EDGE or data["join_interval_ms"] != 100):
        raise ValueError("unexpected movement workload or client errors")
    coverage = data["initial_terrain_coverage"]
    if (coverage["viewers_receiving_every_position"] != 100 or coverage["maximum_missing_positions"]
            or coverage["expected_positions_per_viewer"] != 797):
        raise ValueError("incomplete initial terrain at radius 16")
    for key in ("minimum_input_rate_percent", "minimum_matched_peer_inputs_percent"):
        if not 95 <= data[key] <= 101:
            raise ValueError(f"insufficient or inconsistent {key}: {data[key]}")
    if data["minimum_peer_motion_changes"] < 2:
        raise ValueError("missing peer motion intervals")
    motion = data["peer_input_to_visible_motion"]
    arrivals = data["intervals_between_received_peer_changes_ms"]
    for series in (motion, arrivals):
        if series["samples"] < 100 or not math.isfinite(series["p95_ms"]) or series["p95_ms"] < 0:
            raise ValueError("invalid peer motion sample")
    return {
        "min_peer_updates": data["minimum_peer_motion_changes"],
        "input_percent": data["minimum_input_rate_percent"],
        "matched_percent": data["minimum_matched_peer_inputs_percent"],
        "max_gap_ms": data["per_viewer_max_motion_gap"]["max_ms"],
        "peer_input_p95_ms": motion["p95_ms"], "peer_input_samples": motion["samples"],
        "receipt_interval_p95_ms": arrivals["p95_ms"], "receipt_samples": arrivals["samples"],
        "terrain_complete": coverage["viewers_receiving_every_position"],
        "corrections": data["server_corrections"],
    }


def compare_pair(sculith, dragonfly):
    # At the cap, a sub-tick difference in the end timestamp is not a win.
    # Keep the absolute 20 TPS and 50 ms requirements separate from margins.
    fields = ("worst_100_p95_ms", "peer_input_p95_ms", "receipt_interval_p95_ms")
    saved = {k: dragonfly[k] - sculith[k] for k in fields}
    misses = [k for k, value in saved.items() if not value > 0]
    if not sculith["tps_passed"]:
        misses.append("20_tps")
    if not sculith["p95_passed"]:
        misses.append("50_ms")
    if sculith["corrections"] > dragonfly["corrections"]:
        misses.append("corrections")
    return {"sculith": sculith["name"], "dragonfly": dragonfly["name"],
            "dragonfly_minus_sculith_ms": saved, "misses": misses, "lead": not misses}


def series_result(pairs, rounds):
    complete = len(pairs) == rounds
    return {"rounds": rounds, "valid_pairs": len(pairs), "complete": complete,
            "lead": complete and rounds >= 3 and all(pair["lead"] for pair in pairs)}


def run(kind, binary, client, directory, name):
    log = directory / f"{name}.server.log"
    output = directory / f"{name}.json"
    ticks = directory / f"{name}.ticks.tsv"
    trace = directory / f"{name}.client.log"
    port = free_port()
    with tempfile.TemporaryDirectory(prefix="sculith-movement-") as tmp:
        root = Path(tmp)
        marker = settings(kind, root, port)
        env = dict(os.environ, NO_COLOR="1", RUST_LOG="info", SCULITH_NO_UPDATE="1")
        if kind == "sculith":
            env.update(SCULITH_BENCH_TICK_PHASES="1", SCULITH_BENCH_TICK_PHASES_OUTPUT=str(ticks))
        with log.open("w") as stream, subprocess.Popen(
            [binary], cwd=root, env=env, stdin=subprocess.PIPE, text=True,
            stdout=stream, stderr=subprocess.STDOUT,
        ) as server:
            try:
                wait(server, log, marker, seconds=75)
                cmd = [
                    client, "-address", f"127.0.0.1:{port}", "-movement-only", "-walk", "-players", "100",
                    "-join-interval", "100ms", "-spawn-timeout", "90s", "-play", f"{DURATION + 2 * EDGE}s", "-output", output,
                ]
                with trace.open("w") as out:
                    status = subprocess.run(cmd, cwd=root, stdout=out, stderr=subprocess.STDOUT, timeout=185)
            finally:
                if kind == "sculith":
                    stop_server(server)
                elif server.poll() is None:
                    server.send_signal(signal.SIGINT)
                    try:
                        server.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()
        if server.returncode != 0:
            raise ValueError(f"{name} exit code {server.returncode}")
    data = json.loads(output.read_bytes())
    print("MOVEMENT_CLIENTS", name, data["spawned"], data["survived"], data["clients_granted_radius_16"], flush=True)
    if status.returncode:
        raise ValueError(f"movement client exit {status.returncode}")
    metrics = client_metrics(data)
    start, = (int(line.split()[1]) for line in trace.read_text().splitlines() if line.startswith("PLAY "))
    # Keep three seconds of identical active play before and after the measured interval.
    records = profile(kind, log, ticks)
    row = measure(records, start + EDGE * 1_000_000_000, DURATION, 100)
    row["timing"] = timing_breakdown(records, row)
    row.update(name=name, **metrics)
    print("MOVEMENT_RESULT", json.dumps(row, separators=(",", ":")), flush=True)
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True, help="cmd/burst for Bedrock 2225")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--require-lead", action="store_true",
                        help="require Sculith to meet tick targets and lead all movement metrics in 3+ pairs")
    args = parser.parse_args()
    if args.require_lead and args.rounds < 3:
        parser.error("--require-lead needs at least three rounds")
    if args.rounds < 1:
        parser.error("choose at least one round")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    client = args.client.resolve(strict=True)
    servers = {"sculith": args.server.resolve(strict=True), "dragonfly": dragonfly(output)}
    for name, path in dict(servers, client=client).items():
        with path.open("rb") as file:
            print("MOVEMENT_SHA256", name, hashlib.file_digest(file, "sha256").hexdigest(), flush=True)
    failed, pairs = [], []
    append_summary(
        "## Bedrock movement · Sculith and Dragonfly",
        "",
        "100 protocol 2225 clients. Tick targets are 20 TPS and worst rolling 100-tick P95 ≤ 50 ms. "
        "Peer delay measures input to packet receipt. The client does not render frames.",
        "",
        "| Trial | Tick targets | TPS | Worst P95 (ms) | Peer delay P95 (ms) | Receipt gap P95 (ms) | Corrections |",
        "|---|---|---:|---:|---:|---:|---:|",
    )
    for n in range(args.rounds):
        results = {}
        for kind in (list(servers) if n % 2 == 0 else reversed(servers)):
            name = f"{n + 1:02d}-{kind}"
            try:
                results[kind] = run(kind, servers[kind], client, output, name)
                row = results[kind]
                append_summary(f"| {name} | {'Pass' if row['passed'] else 'Fail'} | "
                               f"{row['completion_tps']:.6f} | {row['worst_100_p95_ms']:.6f} | "
                               f"{row['peer_input_p95_ms']:.3f} | {row['receipt_interval_p95_ms']:.3f} | "
                               f"{row['corrections']} |")
            except (ValueError, OSError, KeyError, RuntimeError, subprocess.TimeoutExpired) as exc:
                failed.append(name)
                append_summary(f"| {name} | Invalid | — | — | — | — | — |")
                print("MOVEMENT_INVALID", name, str(exc), flush=True)
                for ext in ("server", "client"):
                    log = output / f"{name}.{ext}.log"
                    if log.is_file():
                        lines = log.read_text(errors="replace").splitlines()
                        print([line[:160] for line in lines if not line.startswith("DF_WORLD_TICK ")][-6:])
        if len(results) == 2:
            pair = compare_pair(**results)
            pairs.append(pair)
            print("MOVEMENT_PAIR", json.dumps(pair, separators=(",", ":")), flush=True)
        if len(failed) == 2 and n == 0:
            break
    series = series_result(pairs, args.rounds)
    print("MOVEMENT_SERIES", json.dumps(series, separators=(",", ":")), flush=True)
    append_summary("", f"Valid pairs **{len(pairs)}/{args.rounds}** · "
                   f"Repeatable Sculith lead **{'Yes' if series['lead'] else 'No'}**",
                   "", "A lead requires at least three pairs. Sculith must meet the tick targets, "
                   "beat all three P95 values and issue no more corrections in every pair.", "")
    if failed:
        raise SystemExit(f"incomplete comparisons {failed}")
    if args.require_lead and not series["lead"]:
        raise SystemExit("no repeatable lead in Bedrock movement")


if __name__ == "__main__":
    main()

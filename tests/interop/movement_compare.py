"""Compare Sculith with a pinned Dragonfly build for the selected Bedrock protocol."""

import argparse
from contextlib import suppress
from dataclasses import dataclass, replace
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time

from benchmark_summary import append_summary
from prepare_flat import wait
from host_metrics import process_counters
from shared_resources import free_port, stop_server, write_engine_settings
from world_ticks import WorldTick, measure, read_world, timing_breakdown

DEFAULT_PROTOCOL = 2259
DURATION = 60
EDGE = 3
TRIAL_ERRORS = (ValueError, OSError, KeyError, RuntimeError, subprocess.TimeoutExpired)


@dataclass(frozen=True)
class Reference:
    game_version: str
    module: str
    checksum: str
    mod_checksum: str


REFERENCES = {
    2259: Reference("1.26.71", "v0.11.7-0.20261223100116-0c07324ab0b8",
                    "h1:pFerG5banKBeH287tkrKCo55/zFeCvRY/4/W1iHMIzo=",
                    "h1:MrEKmlB9r8i9lRdLLpFVMPEzM4TaMhUJzyHmunXeoc4="),
    2225: Reference("1.26.63", "v0.11.7-0.20261107232451-0f9a3a573626",
                    "h1:NmfKs/j7nJUqOr7W2zIo8jWRaBDeS8aTHMFkH2lcInM=",
                    "h1:3ex6YyzvR5KhrtRnA5a3rIKMaLSaEQldR0S3D+6lXxs="),
}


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


def reference_module(root, protocol):
    # Pin the server separately from the probes, whose shared registry still targets 2225.
    ref = REFERENCES[protocol]
    name = "github.com/df-mc/dragonfly"
    (root / "go.mod").write_text(f"module sculith.local/reference\n\ngo 1.27.4\n\nrequire {name} {ref.module}\n")
    (root / "go.sum").write_text(
        f"{name} {ref.module} {ref.checksum}\n{name} {ref.module}/go.mod {ref.mod_checksum}\n"
    )
    dependency = json.loads(subprocess.check_output(
        ["go", "mod", "download", "-json", name], cwd=root, env=dict(os.environ, GOWORK="off"),
    ))
    actual = tuple(dependency[key] for key in ("Path", "Version", "Sum", "GoModSum"))
    if actual != (name, ref.module, ref.checksum, ref.mod_checksum):
        raise ValueError(f"unexpected Dragonfly source for Bedrock {protocol}")
    return Path(dependency["Dir"])


def dragonfly(output, protocol):
    # Go forbids overlays inside the module cache. Instrument a temporary copy.
    target = output / "dragonfly"
    with tempfile.TemporaryDirectory(prefix="sculith-dragonfly-build-") as folder:
        module = reference_module(Path(folder), protocol)
        shutil.copyfile(module / "LICENSE", output / "DRAGONFLY-LICENSE.txt")
        tree = Path(folder) / "source"
        shutil.copytree(module, tree, copy_function=shutil.copyfile)
        tick = tree / "server/world/tick.go"
        tick.write_text(instrument(tick.read_text(encoding="utf-8")), encoding="utf-8")
        subprocess.run(["go", "build", "-mod=readonly", "-o", target, "."], cwd=tree,
                       check=True, env=dict(os.environ, GOWORK="off"))
    print("MOVEMENT_REFERENCE", REFERENCES[protocol].module, REFERENCES[protocol].checksum, flush=True)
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


def client_failures(data, players, protocol=DEFAULT_PROTOCOL, *, archived=False):
    """Keep the original first failure for scoring and all available reasons for diagnostics."""
    for key in ("players", "spawned", "survived", "clients_granted_radius_16",
                "viewers_with_matched_peer", "known_peer_before_actor_spawn"):
        if data[key] != players:
            yield f"incomplete {key}: {data[key]}"
    if protocol not in REFERENCES or data["bedrock_protocol"] != protocol:
        yield f"unexpected Bedrock protocol {data['bedrock_protocol']}, requested {protocol}"
    elif not archived or "bedrock_game_version" in data:
        if data.get("bedrock_game_version") != REFERENCES[protocol].game_version:
            yield f"unexpected Bedrock {protocol} login version {data.get('bedrock_game_version')!r}"
    if (not data["movement_only"] or data["client_errors"]
            or data["duration_s"] != DURATION + 2 * EDGE or data["join_interval_ms"] != 100):
        yield "unexpected movement workload or client errors"
    coverage = data["initial_terrain_coverage"]
    if (coverage["viewers_receiving_every_position"] != players or coverage["maximum_missing_positions"]
            or coverage["expected_positions_per_viewer"] != 797):
        yield "incomplete initial terrain at radius 16"
    for key in ("minimum_input_rate_percent", "minimum_matched_peer_inputs_percent"):
        if key not in data:
            yield f"missing {key}"
        elif not 95 <= data[key] <= 101:
            yield f"insufficient or inconsistent {key}: {data[key]}"
    if data["minimum_peer_motion_changes"] < 2:
        yield "missing peer motion intervals"
    motion = data["peer_input_to_visible_motion"]
    arrivals = data["intervals_between_received_peer_changes_ms"]
    for series in (motion, arrivals):
        if series["samples"] < 100 or not math.isfinite(series["p95_ms"]) or series["p95_ms"] < 0:
            yield "invalid peer motion sample"


def client_metrics(data, players=100, protocol=DEFAULT_PROTOCOL, *, archived=False):
    """Live trials require a login version. Older files may omit it only in explicit offline analysis."""
    failure = next(client_failures(data, players, protocol, archived=archived), None)
    if failure is not None:
        raise ValueError(failure)
    coverage = data["initial_terrain_coverage"]
    motion = data["peer_input_to_visible_motion"]
    arrivals = data["intervals_between_received_peer_changes_ms"]
    return {
        "players": players,
        "bedrock_protocol": data["bedrock_protocol"],
        "bedrock_game_version": data.get("bedrock_game_version"),
        "peer_skin_order": data.get("peer_skin_order"),
        "min_peer_updates": data["minimum_peer_motion_changes"],
        "input_percent": data["minimum_input_rate_percent"],
        "matched_percent": data["minimum_matched_peer_inputs_percent"],
        "max_gap_ms": data["per_viewer_max_motion_gap"]["max_ms"],
        "peer_input_p95_ms": motion["p95_ms"], "peer_input_samples": motion["samples"],
        "receipt_interval_p95_ms": arrivals["p95_ms"], "receipt_samples": arrivals["samples"],
        "terrain_complete": coverage["viewers_receiving_every_position"],
        "corrections": data["server_corrections"],
    }


def tick_metrics(records, start, players):
    """Keep the scored work budget and completion clock intact."""
    row = measure(records, start, DURATION, players)
    body = row
    if any(t.movement_ns for t in records):
        # The worst body-only window can differ from the worst charged window.
        bodies = [replace(t, movement_ns=0) if t.movement_ns else t for t in records]
        body = measure(bodies, start, DURATION, players)
    return dict(row, body_worst_100_p95_ms=body["worst_100_p95_ms"])


def compare_pair(sculith, dragonfly):
    # At the cap, a sub-tick difference in the end timestamp is not a win.
    # Keep the absolute 20 TPS and 50 ms requirements separate from margins.
    if any(sculith.get(key) != dragonfly.get(key) for key in ("bedrock_protocol", "bedrock_game_version")):
        raise ValueError("different Bedrock clients in one pair")
    if sculith["players"] != dragonfly["players"]:
        raise ValueError("different player counts in one pair")
    fields = ("worst_100_p95_ms", "peer_input_p95_ms", "receipt_interval_p95_ms")
    saved = {k: dragonfly[k] - sculith[k] for k in fields}
    misses = [k for k, value in saved.items() if not value > 0]
    if not sculith["tps_passed"]:
        misses.append("20_tps")
    if not sculith["p95_passed"]:
        misses.append("50_ms")
    if sculith["corrections"] > dragonfly["corrections"]:
        misses.append("corrections")
    result = {"sculith": sculith["name"], "dragonfly": dragonfly["name"],
              "dragonfly_minus_sculith_ms": saved, "misses": misses, "lead": not misses}
    if sculith["players"] != 100:
        result.update(players=sculith["players"], lead_at_players=not misses, lead=False)
    return result


def series_result(pairs, rounds, players=100):
    if any(pair.get("players", 100) != players for pair in pairs):
        raise ValueError("different player counts in one series")
    complete = len(pairs) == rounds
    key = "lead" if players == 100 else "lead_at_players"
    lead = complete and rounds >= 3 and all(pair[key] for pair in pairs)
    result = {"rounds": rounds, "valid_pairs": len(pairs), "complete": complete, "lead": lead}
    if players != 100:
        result.update(players=players, lead_at_players=lead, lead=False)
    return result


def sample_process(pid, points):
    """Read Linux process counters without touching the packet paths."""
    values = process_counters(pid)
    if "cpu_s" in values and "peak_rss_mib" in values:
        points.append((time.time_ns(), time.monotonic_ns(), values["cpu_s"], values["peak_rss_mib"]))


def host_window(points, start, seconds):
    if not points:
        return None
    end = start + seconds * 1_000_000_000
    a, b = (min(points, key=lambda p: abs(p[0] - t)) for t in (start, end))
    error = max(abs(a[0] - start), abs(b[0] - end))
    elapsed = (b[1] - a[1]) / 1e9
    if (error > 500_000_000 or abs(elapsed - seconds) > 1 or elapsed <= 0
            or b[2] < a[2] or b[3] <= 0):
        return None
    return {"mean_cpu_cores": (b[2] - a[2]) / elapsed,
            "peak_rss_mib_through_window": b[3], "boundary_error_ms": error / 1e6}


def run_client(cmd, root, out, server, samples):
    if samples is None:
        return subprocess.run(cmd, cwd=root, stdout=out, stderr=subprocess.STDOUT, timeout=185)
    with subprocess.Popen(cmd, cwd=root, stdout=out, stderr=subprocess.STDOUT) as client:
        deadline = time.monotonic() + 185
        try:
            while client.poll() is None:
                sample_process(server.pid, samples["server"])
                sample_process(client.pid, samples["client"])
                left = deadline - time.monotonic()
                if left <= 0:
                    raise subprocess.TimeoutExpired(cmd, 185)
                time.sleep(min(left, 0.25))
        finally:
            if client.poll() is None:
                client.kill()
        return client


def measurement_start(trace):
    # Keep three seconds of identical active play before and after the measured interval.
    start, = (int(line.split()[1]) for line in trace.read_text().splitlines() if line.startswith("PLAY "))
    return start + EDGE * 1_000_000_000


def host_windows(samples, start):
    return {role: host_window(points, start, DURATION) if start is not None else None
            for role, points in samples.items()}


def invalid_diagnostic(name, players, reason, output, samples, protocol):
    # A partial probe may leave either file missing. Never substitute the full process lifetime.
    try:
        start = measurement_start(output.with_suffix(".client.log"))
    except (OSError, ValueError, IndexError):
        start = None
    failures = []
    try:
        failures.extend(client_failures(json.loads(output.read_bytes()), players, protocol))
    except (OSError, ValueError, KeyError, TypeError, OverflowError) as exc:
        failures.append(f"client metrics unavailable: {exc}")
    diagnostic = {"name": name, "players": players, "reason": str(reason), "client_failures": failures,
                  "start_unix_ns": start, "duration_s": DURATION, "host": host_windows(samples, start)}
    print("MOVEMENT_DIAGNOSTIC", json.dumps(diagnostic, separators=(",", ":")), flush=True)


def run(kind, binary, client, directory, name, players=100, host_metrics=False, protocol=DEFAULT_PROTOCOL):
    samples = {"server": [], "client": []} if host_metrics else None
    output = directory / f"{name}.json"
    try:
        return run_trial(kind, binary, client, name, players, output, samples, protocol)
    except TRIAL_ERRORS as exc:
        if samples is not None:
            # Even a broken diagnostic stream must not replace the trial's original error.
            with suppress(*TRIAL_ERRORS, ArithmeticError, TypeError, IndexError):
                invalid_diagnostic(name, players, exc, output, samples, protocol)
        raise


def run_trial(kind, binary, client, name, players, output, samples, protocol):
    log = output.with_suffix(".server.log")
    ticks = output.with_suffix(".ticks.tsv")
    trace = output.with_suffix(".client.log")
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
                    client, "-address", f"127.0.0.1:{port}", "-movement-only", "-walk", "-players", str(players),
                    "-join-interval", "100ms", "-spawn-timeout", "90s", "-play", f"{DURATION + 2 * EDGE}s", "-output", output,
                ]
                with trace.open("w") as out:
                    status = run_client(cmd, root, out, server, samples)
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
    metrics = client_metrics(data, players, protocol)
    start = measurement_start(trace)
    records = profile(kind, log, ticks)
    row = tick_metrics(records, start, players)
    row["timing"] = timing_breakdown(records, row)
    row.update(name=name, **metrics)
    if samples is not None:
        row["host"] = host_windows(samples, row["start_unix_ns"])
    print("MOVEMENT_RESULT", json.dumps(row, separators=(",", ":")), flush=True)
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--client", type=Path, required=True, help="cmd/burst for the selected protocol")
    parser.add_argument("--bedrock-protocol", type=int, choices=tuple(REFERENCES), default=DEFAULT_PROTOCOL,
                        help="Bedrock client and Dragonfly reference (default: 2259)")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--players", type=int, choices=(25, 50, 100), default=100)
    parser.add_argument("--host-metrics", action="store_true",
                        help="sample server and client CPU and peak RSS from Linux /proc")
    parser.add_argument("--require-lead", action="store_true",
                        help="require Sculith to meet tick targets and lead all movement metrics in 3+ pairs")
    args = parser.parse_args()
    if args.require_lead and args.players != 100:
        parser.error("--require-lead requires 100 players")
    if args.require_lead and args.rounds < 3:
        parser.error("--require-lead needs at least three rounds")
    if args.rounds < 1:
        parser.error("choose at least one round")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    client = args.client.resolve(strict=True)
    protocol = args.bedrock_protocol
    servers = {"sculith": args.server.resolve(strict=True), "dragonfly": dragonfly(output, protocol)}
    for name, path in dict(servers, client=client).items():
        with path.open("rb") as file:
            print("MOVEMENT_SHA256", name, hashlib.file_digest(file, "sha256").hexdigest(), flush=True)
    failed, pairs = [], []
    append_summary(
        "## Bedrock movement · Sculith and Dragonfly",
        "",
        f"{args.players} protocol {protocol} clients ({REFERENCES[protocol].game_version}). "
        "Tick targets are 20 TPS (starts less than 5 ms behind schedule) and worst rolling 100-tick P95 ≤ 50 ms. "
        "Peer delay measures input to packet receipt. The client does not render frames.",
        "",
        "Tick and CPU metrics use the middle 60 seconds. Packet metrics use all 66 seconds. "
        "Worst P95 charges between-tick movement to Sculith. Dragonfly measures the world tick body only. "
        "Body P95 is diagnostic on both servers. Corrections count only `CorrectPlayerMovePrediction` packets.",
        "",
        "| Trial | Tick targets | TPS | Worst P95 (ms) | Peer delay P95 (ms) | Receipt gap P95 (ms) | Corrections | Body P95 (ms) |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    )
    for n in range(args.rounds):
        results = {}
        for kind in (list(servers) if n % 2 == 0 else reversed(servers)):
            name = f"{n + 1:02d}-{kind}"
            try:
                results[kind] = run(kind, servers[kind], client, output, name, args.players,
                                    args.host_metrics, protocol)
                row = results[kind]
                append_summary(f"| {name} | {'Pass' if row['passed'] else 'Fail'} | "
                               f"{row['completion_tps']:.6f} | {row['worst_100_p95_ms']:.6f} | "
                               f"{row['peer_input_p95_ms']:.3f} | {row['receipt_interval_p95_ms']:.3f} | "
                               f"{row['corrections']} | {row['body_worst_100_p95_ms']:.6f} |")
            except TRIAL_ERRORS as exc:
                failed.append(name)
                append_summary(f"| {name} | Invalid | — | — | — | — | — | — |")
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
    series = series_result(pairs, args.rounds, args.players)
    print("MOVEMENT_SERIES", json.dumps(series, separators=(",", ":")), flush=True)
    scope = "" if args.players == 100 else f" at {args.players} players only"
    lead = series.get("lead_at_players", series["lead"])
    append_summary("", f"Valid pairs **{len(pairs)}/{args.rounds}** · "
                   f"Repeatable Sculith lead{scope} **{'Yes' if lead else 'No'}**",
                   "", "A lead requires at least three pairs. Sculith must meet the tick targets, "
                   "beat all three P95 values and issue no more corrections in every pair.", "")
    if failed:
        raise SystemExit(f"incomplete comparisons {failed}")
    if args.require_lead and not series["lead"]:
        raise SystemExit("no repeatable lead in Bedrock movement")


if __name__ == "__main__":
    main()

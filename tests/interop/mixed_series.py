"""Repeat a controlled 3:1 Bedrock/Java workload against one server binary."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys

from cpu_placement import CpuPlacement
from mixed_profile import diagnostic_outputs, summarize
from mixed_report import load_trial
from world_ticks import read_world, timing_breakdown


def schedule(rounds, holds):
    # Reverse the order in the second block to cover all six permutations.
    choices = ("base", "full", "rpg")
    orders = [choices[i:] + choices[:i] for i in range(3)]
    orders += [order[::-1] for order in orders]
    for phase, count in (("wave", rounds), ("hold", holds)):
        for i in range(count):
            for kind in orders[i % len(orders)]:
                yield f"{phase}-{i + 1:02d}-{kind}", kind, phase == "hold"


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def world_hash(root):
    state = hashlib.sha256()
    for path in sorted(root.rglob("*")):
        if path.is_symlink():
            raise ValueError(f"world copy must not contain links: {path}")
        if path.is_file():
            state.update(path.relative_to(root).as_posix().encode("utf-8") + b"\0")
            state.update(bytes.fromhex(digest(path)))
    return state.hexdigest()


def command(args, result, kind, hold):
    players = getattr(args, "players", 100)
    java_players = players // 4
    server_cpus = getattr(args, "server_cpus", None)
    placement = ["--server-cpus", server_cpus, "--load-cpus", args.load_cpus] if server_cpus else []
    flags = {"base": [], "full": ["--full-pack"], "rpg": ["--rpg", str(args.rpg)]}
    return [
        sys.executable, str(Path(__file__).with_name("bedrock_burst.py")),
        "--server", str(args.server), "--world", str(args.world), "--flat-copy", "--client", str(args.client),
        "--output", str(result), "--players", str(players - java_players), "--java-players", str(java_players),
        "--java-protocol", *map(str, args.java_protocol),
        "--arrow-wave", "1024", "--play", "112" if hold else "60",
        "--hold-seconds", "60" if hold else "0", *placement, *flags[kind],
    ]


def run_once(cmd, path, *, env=None):
    # Each trial owns a server, a Go client and the Python supervisor.
    # A timeout must not leave a process competing with a later trial.
    with path.with_suffix(".run.log").open("x") as output, subprocess.Popen(
        cmd, stdout=output, stderr=subprocess.STDOUT, start_new_session=True, env=env,
    ) as process:
        try:
            return process.wait(timeout=360)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()


def validate(path, kind, hold, hashes, protocols=(777,), players=100, expected_placement=None):
    record, phases = load_trial(path)
    if expected_placement is not None and record.get("cpu_placement") != expected_placement:
        raise ValueError("recorded server/load CPU affinity does not match the requested placement")
    java_players = players // 4
    wave = record["arrow_wave"]
    checks = record["checks"]
    content = re.match(r"(\d+) entities, (\d+) items, (\d+) modules", record["server_content"] or "")
    if (not content or (int(content[3]) > 0) != (kind == "full")
            or record["rpg_loaded"] != (kind == "rpg")
            or (kind == "rpg" and not checks["everyone_received_rpg_reply"])):
        raise ValueError("unexpected content modules or missing Wasm replies")
    if kind == "full":
        assets = Path(__file__).resolve().parents[2] / "assets"
        for index, key in enumerate(("entities", "items"), 1):
            if int(content[index]) != len(json.loads((assets / f"{key}.json").read_bytes())):
                raise ValueError("full profile is missing entries in " + key)
    java = record["java"]
    declared = protocols[0] if len(protocols) == 1 else list(protocols)
    viewers = [row["protocol"] for row in java["viewers"]]
    if java["protocol"] != declared or viewers != [protocols[i % len(protocols)] for i in range(java_players)]:
        raise ValueError("Java client versions do not match the requested workload")
    if (record["bedrock_protocol"] != 2259
            or record["world_preparation"] != "flat copy"
            or record["server_sha256"] != hashes["server"] or record["client_sha256"] != hashes["client"]
            or record["players"] != players - java_players or record["shared_players"] != players
            or record["duration_s"] != (112 if hold else 60) or record["hold_seconds"] != (60 if hold else 0)
            or record["pigs_requested"] != 0 or record["view_chunks"] != 16 or record["simulation_chunks"] != 4
            or wave["seed_count"] != 1024 or wave["child_count"] != 1024 or wave["live_arrow_count"] != 2048
            or wave["command_executions"] != 1 or wave["players"] != players or wave["coordinated"]):
        raise ValueError("unexpected binary or workload")
    return record, phases


def emit(label, row):
    print(label, json.dumps(row, separators=(",", ":"), allow_nan=False), flush=True)


def failure_detail(path):
    """Keep the reason visible even when the full JSON is larger than the log tail."""
    try:
        record = json.loads(path.read_bytes())
    except (OSError, ValueError):
        return {}
    if not isinstance(record, dict):
        return {}
    java = record.get("java", {}).get("viewers", [])
    receipts = record.get("arrow_receipts", {})
    wave = record.get("arrow_wave", {})
    return {
        "failed_checks": [key for key, ok in record.get("checks", {}).items() if not ok],
        "world_error": record.get("shared_world_error"),
        "wave_error": wave.get("error"),
        "server_content": record.get("server_content"),
        "bedrock_alive": record.get("survived"),
        "bedrock_inputs_percent": record.get("minimum_input_rate_percent"),
        "bedrock_errors": list(record.get("client_errors", {}).values())[:2],
        "bedrock_complete": receipts.get("complete_viewers"),
        "java_errors": [v["error"] for v in java if "error" in v][:2],
        "java_min_inputs": min((v.get("sent", 0) for v in java), default=None),
        "java_min_receipts": min((v.get("count", 0) for v in java), default=None),
        "spawn_ms": wave.get("world_tick_ms"),
        "host": record.get("host_intervals", {}).get("play"),
        "gap_ms": record.get("per_viewer_max_motion_gap", {}).get("max_ms"),
    }


def result_row(name, record, phase, metrics):
    intervals = record["host_intervals"].get("play", {})
    return {
        "name": name, "phase": phase, "profile": record["ticks_sha256"],
        "players": metrics["players"], "ticks": metrics["completed_ticks"],
        "protocols": [record["bedrock_protocol"], record["java"]["protocol"]],
        "content": record["server_content"].split(" [", 1)[0],
        "seconds": metrics["duration_seconds"], "span_ns": metrics["completion_span_ns"],
        "tps": metrics["completion_tps"], "p95_ms": metrics["worst_100_p95_ms"],
        "worst_first_tick": metrics["worst_window_first"], "max_ms": metrics["maximum_ms"],
        "above_50_ms": metrics["ticks_above_50_ms"],
        "spawn_ms": record["arrow_wave"]["world_tick_ms"],
        "dispatch_ms": record["arrow_wave"]["dispatch_ns"] / 1_000_000,
        "entity_ms": record["arrow_wave"]["entity_ns"] / 1_000_000,
        "player_ms": record["arrow_wave"]["player_ns"] / 1_000_000,
        "chunk_ms": record["arrow_wave"]["chunk_ns"] / 1_000_000,
        "block_ms": record["arrow_wave"]["block_entity_ns"] / 1_000_000,
        "server_cores_play": intervals.get("server_mean_cpu_cores"),
        "bedrock_cores_play": intervals.get("client_mean_cpu_cores"),
        "java_reader_cores_play": round(sum(
            v["cpu_ns"] for v in record["java"]["viewers"]
        ) / (1_000_000_000 * record["duration_s"]), 3),
        "host_cores": len(record.get("cohost_cpu_affinity", [])) or None,
        "host_quota": record.get("cohost_cpu_max"),
        "cpu_placement": record.get("cpu_placement"),
        "host_throttled_us": intervals.get("host_cpu_throttled_usec"),
        "host_udp_rcvbuf_errors": intervals.get("host_udp_rcvbuf_errors"),
        "inputs_percent": record["minimum_input_rate_percent"],
        "java_min_inputs": min(v["sent"] for v in record["java"]["viewers"]),
        "min_matched_percent": record.get("minimum_matched_peer_inputs_percent"),
        "peer_worst_p95_ms": record["per_viewer_motion_p95"].get("max_ms"),
        "arrow_ids": len(record["arrow_receipts"]["common_runtime_ids"]),
        "same_arrow_order": record["java"].get("order_matches_bedrock"),
        "tick_delta_ns": metrics["completion_delta_ns"],
        "motion_gap_ms_play": record["per_viewer_max_motion_gap"].get("max_ms"),
        "failed_checks_play": [key for key, ok in record["checks"].items() if not ok],
        "passed": metrics["passed"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("server", "world", "client", "rpg", "output"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--java-protocol", type=int, nargs="+", choices=(777, 778), default=[777],
                        help="Java play protocols in viewer order, alternating if both are given")
    parser.add_argument("--rounds", type=int, default=6, help="wave runs per profile")
    parser.add_argument("--holds", type=int, default=3, help="additional 60-second holds per profile")
    parser.add_argument("--profile", action="store_true", help="record a separate base run with detailed tick timings")
    parser.add_argument("--players", type=int, choices=(100, 200), default=100,
                        help="total local clients; default release workload remains 100")
    parser.add_argument("--server-cpus", help="dedicated Linux logical CPU list for the server")
    parser.add_argument("--load-cpus", help="separate Linux logical CPU list for load generators")
    args = parser.parse_args()
    try:
        cpus = os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
        layout = CpuPlacement.build(args.server_cpus, args.load_cpus, cpus)
    except (ValueError, OSError) as error:
        parser.error(str(error))
    expected_placement = None if layout is None else {
        "server_logical_cpus": sorted(layout.server), "load_logical_cpus": sorted(layout.load),
    }
    if os.name != "posix":
        parser.error("run the series on a POSIX host with process group support")
    if len(set(args.java_protocol)) != len(args.java_protocol):
        parser.error("choose each Java protocol at most once")
    if min(args.rounds, args.holds) < 0 or not args.rounds + args.holds:
        parser.error("choose non-negative counts with at least one round")
    if (not (args.world / "level.dat").is_file()
            or args.world.resolve() in args.output.resolve().parents):
        parser.error("supply a stopped world and a separate new output directory")
    args.output.mkdir(parents=True, exist_ok=False)
    hashes = {key: digest(getattr(args, key)) for key in ("server", "client", "rpg")}
    hashes["world"] = world_hash(args.world)
    revision = subprocess.check_output([args.server.resolve(), "--build-revision"], text=True).strip()
    emit("MIXED_INPUT", dict(hashes, revision=revision, rounds=args.rounds, holds=args.holds,
                             java_protocols=args.java_protocol, players=args.players,
                             cpu_placement=expected_placement))
    failures, seen, passed = [], set(), True
    rows = args.output / "results.jsonl"
    for name, kind, hold in schedule(args.rounds, args.holds):
        path = args.output / f"{name}.json"
        print("MIXED_START", name, flush=True)
        try:
            status = run_once(command(args, path, kind, hold), path)
            if status:
                raise ValueError(f"workload exited with status {status}")
            record, phases = validate(path, kind, hold, hashes, args.java_protocol, args.players, expected_placement)
            if record["ticks_sha256"] in seen:
                raise ValueError("a previous tick profile was reused")
            wave = record["arrow_wave"]
            profile = read_world(path.with_suffix(".ticks.tsv"), wave["world"])
            details = {key: timing_breakdown(profile, metrics, wave["command_block_tick"])
                       for key, metrics in phases.items()}
            seen.add(record["ticks_sha256"])
            for phase, metrics in phases.items():
                row = result_row(name, record, phase, metrics)
                row["timing"] = details[phase]
                emit("MIXED_RESULT", row)
                with rows.open("a") as output:
                    print(json.dumps(row), file=output)
                passed &= row["passed"]
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
            failures.append(name)
            emit("MIXED_INVALID", {"name": name, "reason": str(exc), **failure_detail(path)})
            for log in sorted(args.output.glob(f"{name}.*.log")):
                with log.open("rb") as source:
                    source.seek(max(0, log.stat().st_size - 4096))
                    for line in source.read().decode(errors="replace").splitlines()[-6:]:
                        print(log.name, line[:240], flush=True)
            if len(failures) >= 3 and not seen:
                raise RuntimeError("three invalid trials in a row, check setup before continuing") from exc
    if args.profile and seen:
        path = args.output / "diagnostic.json"
        env = {**os.environ, **diagnostic_outputs(path)}
        try:
            status = run_once(command(args, path, "base", False), path, env=env)
            if status:
                raise ValueError(f"diagnostic workload exited with status {status}")
            record, phases = validate(path, "base", False, hashes, args.java_protocol, args.players, expected_placement)
            if record["ticks_sha256"] in seen:
                raise ValueError("reused a scored run for diagnostics")
            emit("MIXED_PROFILE", summarize(path, record["arrow_wave"], phases["play"]))
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
            emit("MIXED_PROFILE_INVALID", {"reason": str(exc), **failure_detail(path)})
    if world_hash(args.world) != hashes["world"] or digest(args.rpg) != hashes["rpg"]:
        raise ValueError("input world or plugin changed")
    emit("MIXED_SUMMARY", {"valid": len(seen), "invalid": failures, "passed": passed and not failures})
    if failures:
        return 1
    return 0 if passed else 2


if __name__ == "__main__":
    sys.exit(main())

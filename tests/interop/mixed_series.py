"""Repeat the same 75 Bedrock + 25 Java workload against one release candidate."""

import argparse
import hashlib
from itertools import pairwise
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys

from benchmark_summary import append_summary, mixed_row
from mixed_profile import diagnostic_outputs, summarize
from mixed_report import load_trial, require_cadence
from tick_costs import log_times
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
    flags = {"base": [], "full": ["--full-pack"], "rpg": ["--rpg", str(args.rpg)]}
    return [
        sys.executable, str(Path(__file__).with_name("bedrock_burst.py")),
        "--server", str(args.server), "--world", str(args.world), "--flat-copy", "--client", str(args.client),
        "--output", str(result), "--players", "75", "--java-players", "25",
        "--java-protocol", *map(str, args.java_protocol),
        "--arrow-wave", "1024", "--play", "112" if hold else "60",
        "--hold-seconds", "60" if hold else "0", *flags[kind],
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


def validate(path, kind, hold, hashes, protocols=(779,)):
    record, phases = load_trial(path)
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
    if java["protocol"] != declared or viewers != [protocols[i % len(protocols)] for i in range(25)]:
        raise ValueError("Java client versions do not match the requested workload")
    if record["bedrock_protocol"] != 2259 or record.get("bedrock_game_version") != "1.26.71":
        raise ValueError("expected a Bedrock 1.26.71 login on protocol 2259")
    if (record["world_preparation"] != "flat copy"
            or record["server_sha256"] != hashes["server"] or record["client_sha256"] != hashes["client"]
            or record["players"] != 75 or record["shared_players"] != 100
            or record["duration_s"] != (112 if hold else 60) or record["hold_seconds"] != (60 if hold else 0)
            or record["pigs_requested"] != 0 or record["view_chunks"] != 16 or record["simulation_chunks"] != 4
            or wave["seed_count"] != 1024 or wave["child_count"] != 1024 or wave["live_arrow_count"] != 2048
            or wave["command_executions"] != 1 or wave["players"] != 100 or wave["coordinated"]):
        raise ValueError("unexpected binary or workload")
    return record, phases


def emit(label, row):
    print(label, json.dumps(row, separators=(",", ":"), allow_nan=False), flush=True)


def motion_timeline(ticks, record):
    """Align a receiver's longest pause with the command tick on the shared host."""
    gap = record.get("worst_motion_gap")
    if not gap or record.get("play_start_unix_ns") is None:
        return None
    command = record["arrow_wave"]["command_block_tick"]
    tick = next((t for t in ticks if t.number == command), None)
    if tick is None:
        return None
    origin = record["play_start_unix_ns"]
    arrivals = {row["viewer"]: row for row in record.get("arrow_receipts", {}).get("arrivals", ())}

    def with_delivery(window):
        delivery = arrivals.get(window.get("viewer"))
        return {**window, "arrow_delivery": delivery} if delivery else window

    result = {
        **with_delivery(gap),
        "command_start_ms": (tick.start_ns - origin) / 1e6,
        "command_end_ms": (tick.end_ns - origin) / 1e6,
    }
    if arrivals and all("peer_changes" in row and "longest_uninterrupted_run" in row
                        for row in arrivals.values()):
        result["interleaving"] = {
            "viewers": len(arrivals),
            "with_peer_changes": sum(row["peer_changes"] > 0 for row in arrivals.values()),
            "longest_run": max(row["longest_uninterrupted_run"] for row in arrivals.values()),
        }
    if (received := record.get("worst_received_change_gap")) is not None:
        result["received_change_gap"] = with_delivery(received)
    return result


def endpoint_costs(log, world, ticks, phases, *, gaps=None, command_tick=None):
    """Read the completion endpoints and optional arrow tick in one pass over the log."""
    endpoints = {metrics[edge] for metrics in phases.values() for edge in ("first_tick", "last_tick")}
    if command_tick is not None:
        endpoints.add(command_tick)
    selected = {tick.number: tick for tick in ticks if tick.number in endpoints}
    if selected.keys() != endpoints:
        raise ValueError("missing completion endpoint or command tick")
    times = log_times(log, world, selected, gaps=gaps)
    if gaps and gaps.keys() != endpoints:
        raise ValueError("incomplete endpoint gap timings")
    costs = {}
    for number, tick in selected.items():
        parts = dict(zip(("chunk", "player", "entity", "block_entity"), times[number], strict=True))
        if tick.phases_ns is not None:
            parts.update(zip(("prelude", "snapshot", "visibility", "packets"), tick.phases_ns, strict=True))
        # Early movement is charged to work/P95 but ran before the body clock
        # started. Counting it here would double charge the start time.
        parts["other"] = tick.body_ns - sum(parts.values())
        if min(parts.values()) < 0:
            raise ValueError(f"overlapping endpoint phase timings at tick {number}")
        if gaps:
            # Preserve the original body totals. The residual includes handoff to
            # the tracker and collection of block entities after tracking.
            gap = gaps[number]
            gap["tracker_handoff"] = parts["other"] - sum(gap.values())
            if gap["tracker_handoff"] < 0:
                raise ValueError(f"overlapping endpoint gap timings at tick {number}")
        costs[number] = parts
    return costs


def cleanup_transition(ticks, wave):
    """Time the population change separately from waiting for the console reply."""
    cleanup = wave.get("cleanup")
    if not cleanup or "wait_ms" not in cleanup:
        return None
    start = cleanup["start_unix_ns"]
    end = start + round(cleanup["wait_ms"] * 1_000_000)
    result = {"command_round_trip_ms": cleanup["wait_ms"]}
    # The command can run between ticks. Its effect may first be sampled
    # after the reply. Never attribute an unrelated, later drop to it.
    for before, after in pairwise(ticks):
        if (before.end_ns <= end and after.start_ns >= start
                and after.number == before.number + 1
                and before.entities - after.entities == wave["live_arrow_count"]):
            result.update(
                before_tick=before.number, after_tick=after.number,
                entities_before=before.entities, entities_after=after.entities,
                between_ticks_ms=(after.start_ns - before.end_ns) / 1e6,
                completion_gap_ms=(after.end_ns - before.end_ns) / 1e6,
            )
            break
    return result


def cleanup_detail(path, wave):
    """Correlate the failed command with the final log and this world's ticks."""
    if not wave.get("cleanup"):
        return None
    detail = dict(wave["cleanup"], hold_counts=wave.get("hold_counts"))
    try:
        with path.with_suffix(".server.log").open("rb") as log:
            log.seek(detail["log_offset"])
            detail["logged_kills"] = [int(n) for n in re.findall(rb"Killed (\d+) entities\b", log.read())]
    except (OSError, ValueError, KeyError):
        pass
    try:
        ticks = read_world(path.with_suffix(".ticks.tsv"), wave["world"])
        start = detail["start_unix_ns"]
        # Exclude the tick overlapping the command. These are total entity
        # counts, not a substitute for a successful tagged arrow selector.
        detail["entities_before"] = next((t.entities for t in reversed(ticks) if t.end_ns <= start), None)
        detail["entities_after"] = next((t.entities for t in ticks if t.start_ns >= start), None)
        detail["min_entities_after"] = min((t.entities for t in ticks if t.start_ns >= start), default=None)
    except (OSError, ValueError, KeyError):
        pass
    return detail


def bedrock_delivery(record):
    """Keep initial terrain and arrow completion separate, including partial reports."""
    terrain = record.get("initial_terrain_coverage") or {}
    receipts = record.get("arrow_receipts") or {}
    return {
        "terrain_positions": terrain.get("expected_positions_per_viewer"),
        "terrain_complete": terrain.get("viewers_receiving_every_position"),
        "terrain_max_missing": terrain.get("maximum_missing_positions"),
        "bedrock_complete": receipts.get("complete_viewers"),
        "peer_skin_order": record.get("peer_skin_order"),
    }


def failure_detail(path):
    """Keep the reason visible even when the full JSON is larger than the log tail."""
    try:
        record = json.loads(path.read_bytes())
    except (OSError, ValueError):
        return {}
    if not isinstance(record, dict):
        return {}
    java = record.get("java", {}).get("viewers", [])
    wave = record.get("arrow_wave", {})
    return {
        "failed_checks": [key for key, ok in record.get("checks", {}).items() if ok is False],
        "unverified_checks": [key for key, ok in record.get("checks", {}).items() if ok is None],
        "tick_phases": record.get("tick_phases"),
        "world_error": record.get("shared_world_error"),
        "wave_error": wave.get("error"),
        "cleanup": cleanup_detail(path, wave),
        "server_content": record.get("server_content"),
        "bedrock_alive": record.get("survived"),
        **bedrock_delivery(record),
        "bedrock_inputs_percent": record.get("minimum_input_rate_percent"),
        "bedrock_errors": list(record.get("client_errors", {}).values())[:2],
        "java_errors": [v["error"] for v in java if "error" in v][:2],
        "java_min_inputs": min((v.get("sent", 0) for v in java), default=None),
        "java_min_receipts": min((v.get("count", 0) for v in java), default=None),
        "spawn_ms": wave.get("world_tick_ms"),
        "host": record.get("host_intervals", {}).get("play"),
        "gap_ms": record.get("per_viewer_max_motion_gap", {}).get("max_ms"),
    }


def result_row(name, record, phase, metrics):
    intervals = record["host_intervals"].get("play", {})
    failed_checks = [key for key, ok in record["checks"].items() if not ok]
    return {
        "name": name, "phase": phase, "profile": record["ticks_sha256"],
        "players": metrics["players"], "ticks": metrics["completed_ticks"],
        "protocols": [record["bedrock_protocol"], record["java"]["protocol"]],
        "bedrock_game_version": record.get("bedrock_game_version"),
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
        "server_peak_rss_mib": record.get("peak_rss_mib", {}).get("server"),
        "bedrock_peak_rss_mib": record.get("peak_rss_mib", {}).get("client"),
        "java_reader_cores_play": round(sum(
            v["cpu_ns"] for v in record["java"]["viewers"]
        ) / (1_000_000_000 * record["duration_s"]), 3),
        "host_cores": len(record.get("cohost_cpu_affinity", [])) or None,
        "host_quota": record.get("cohost_cpu_max"),
        "host_throttled_us": intervals.get("host_cpu_throttled_usec"),
        "host_udp_rcvbuf_errors": intervals.get("host_udp_rcvbuf_errors"),
        "inputs_percent": record["minimum_input_rate_percent"],
        "java_min_inputs": min(v["sent"] for v in record["java"]["viewers"]),
        "min_matched_percent": record.get("minimum_matched_peer_inputs_percent"),
        "peer_worst_p95_ms": record["per_viewer_motion_p95"].get("max_ms"),
        **bedrock_delivery(record),
        "arrow_ids": len(record["arrow_receipts"]["common_runtime_ids"]),
        "same_arrow_order": record["java"].get("order_matches_bedrock"),
        "tick_delta_ns": metrics["completion_delta_ns"],
        "schedule_slip_ns": metrics["schedule_slip_ns"],
        "whole_ticks_over_budget": metrics["whole_ticks_over_budget"],
        "motion_gap_ms_play": record["per_viewer_max_motion_gap"].get("max_ms"),
        "failed_checks_play": failed_checks,
        "all_checks_passed": not failed_checks,
        "passed": metrics["passed"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("server", "world", "client", "rpg", "output"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--java-protocol", type=int, nargs="+", choices=(777, 778, 779), default=[779],
                        help="Java play protocols in viewer order, alternating if both are given")
    parser.add_argument("--rounds", type=int, default=6, help="wave runs per profile")
    parser.add_argument("--holds", type=int, default=3, help="additional 60-second holds per profile")
    parser.add_argument("--profile", action="store_true", help="record a separate base run with detailed tick timings")
    args = parser.parse_args()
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
                             java_protocols=args.java_protocol))
    failures, seen, intervals_passed = [], set(), True
    failed_checks = {}
    rows = args.output / "results.jsonl"
    append_summary(
        "## Shared world · 75 Bedrock + 25 Java",
        "",
        f"Bedrock 1.26.71 (2259) and Java {', '.join(map(str, args.java_protocol))}. "
        "A command block adds 1,024 arrows to 1,024 already in the world. "
        "Hold measures 60 seconds with both groups present in the same run.",
        "",
        "Each interval requires 20 TPS and P95 ≤ 50 ms in every 100-tick window. "
        "It misses 20 TPS when the last tick starts 5 ms or more behind schedule, or when a whole tick is missing. "
        "The final column counts full 50 ms periods of overrun.",
        "",
        "| Trial | Interval | Tick targets | TPS | Start behind schedule (ms) | Worst P95 (ms) | Spawn tick (ms) | Full periods over budget |",
        "|---|---|---|---:|---:|---:|---:|---:|",
    )
    for name, kind, hold in schedule(args.rounds, args.holds):
        path = args.output / f"{name}.json"
        print("MIXED_START", name, flush=True)
        try:
            status = run_once(command(args, path, kind, hold), path)
            if status:
                raise ValueError(f"workload exited with status {status}")
            record, phases = validate(path, kind, hold, hashes, args.java_protocol)
            require_cadence(record)
            if record["ticks_sha256"] in seen:
                raise ValueError("a previous tick profile was reused")
            wave = record["arrow_wave"]
            profile = read_world(path.with_suffix(".ticks.tsv"), wave["world"])
            details = {key: timing_breakdown(profile, metrics, wave["command_block_tick"])
                       for key, metrics in phases.items()}
            gaps = {}
            command_tick = wave["command_block_tick"]
            endpoints = endpoint_costs(path.with_suffix(".server.log"), wave["world"], profile, phases,
                                       gaps=gaps, command_tick=command_tick)
            seen.add(record["ticks_sha256"])
            for phase, metrics in phases.items():
                row = result_row(name, record, phase, metrics)
                row["timing"] = details[phase]
                row["timing"]["first_body_ns"] = endpoints[metrics["first_tick"]]
                row["timing"]["last_body_ns"] = endpoints[metrics["last_tick"]]
                if gaps:
                    row["timing"]["first_other_ns"] = gaps[metrics["first_tick"]]
                    row["timing"]["last_other_ns"] = gaps[metrics["last_tick"]]
                if phase == "play":
                    # The command runs inside the chunk phase. Record that phase
                    # unchanged and keep pre-tick movement outside the body.
                    row["timing"]["command_body_ns"] = endpoints[command_tick]
                    row["timing"]["command_movement_ns"] = next(
                        tick.movement_ns for tick in profile if tick.number == command_tick
                    )
                    if gaps:
                        row["timing"]["command_other_ns"] = gaps[command_tick]
                    # A hold and its enclosing play interval share one set of
                    # workload checks. A failed budget is still a valid trial.
                    if not row["all_checks_passed"]:
                        failed_checks[name] = row["failed_checks_play"]
                    row["cleanup"] = cleanup_transition(profile, wave)
                    row["motion_timeline"] = motion_timeline(profile, record)
                emit("MIXED_RESULT", row)
                with rows.open("a") as output:
                    print(json.dumps(row), file=output)
                intervals_passed &= row["passed"]
                append_summary(mixed_row(row))
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
            failures.append(name)
            append_summary(f"| {name} | — | Invalid | — | — | — | — |")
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
            record, phases = validate(path, "base", False, hashes, args.java_protocol)
            if record["ticks_sha256"] in seen:
                raise ValueError("reused a scored run for diagnostics")
            emit("MIXED_PROFILE", summarize(path, record["arrow_wave"], phases["play"]))
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired) as exc:
            emit("MIXED_PROFILE_INVALID", {"reason": str(exc), **failure_detail(path)})
    if world_hash(args.world) != hashes["world"] or digest(args.rpg) != hashes["rpg"]:
        raise ValueError("input world or plugin changed")
    intervals_passed = intervals_passed and not failures
    all_checks_passed = not failed_checks and not failures
    passed = intervals_passed and all_checks_passed
    emit("MIXED_SUMMARY", {
        "valid": len(seen), "invalid": failures, "intervals_passed": intervals_passed,
        "all_checks_passed": all_checks_passed, "failed_checks": failed_checks, "passed": passed,
    })
    append_summary("", f"Valid trials **{len(seen)}** · Invalid trials **{len(failures)}** · "
                   f"All intervals passed **{'Yes' if intervals_passed else 'No'}** · "
                   f"All workload checks passed **{'Yes' if all_checks_passed else 'No'}** · "
                   f"Series passed **{'Yes' if passed else 'No'}**", "")
    for name, checks in failed_checks.items():
        append_summary(f"- {name} failed " + ", ".join(f"`{key}`" for key in checks))
    if failures:
        return 1
    return 0 if passed else 2


if __name__ == "__main__":
    sys.exit(main())

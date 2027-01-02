"""Run the pinned Sculith Bedrock 100-client probe, against two Sculith builds.

This is one server-wide real-client workload, not a claim about all gameplay.
CPU seconds per completed world tick is the primary metric; 20 TPS is a cap.
No speedup is scored if either trial is invalid or quality gates regress.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
PIN = "a42d1755d00a4188d24056f6d78c68a55dd21d6b"
sys.path.insert(0, str(ROOT / "baseline/tests/interop"))
import movement_compare as mc

FIELDS = ("players", "bedrock_protocol", "bedrock_game_version", "duration_seconds",
          "terrain_complete", "min_entities", "max_entities")
LATENCY = ("worst_100_p95_ms", "peer_input_p95_ms", "receipt_interval_p95_ms", "max_gap_ms")

def hash_file(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()

def primary(row):
    host = row["host"]["server"]
    ticks = row["completed_ticks"]
    cpu = host["cpu_seconds"]
    # /proc counters have 10ms resolution on this host class. Zero is not evidence.
    if not (math.isfinite(cpu) and cpu > 0 and ticks > 0):
        raise ValueError("invalid server CPU or completed ticks")
    return cpu / ticks

def compare(base, candidate):
    reasons = [key for key in FIELDS if base[key] != candidate[key]]
    if not base["passed"] or not candidate["passed"]:
        reasons.append("strict tick gate")
    if candidate["completed_ticks"] < base["completed_ticks"]:
        reasons.append("fewer completed ticks")
    for key in ("input_percent", "matched_percent", "min_peer_updates", "peer_input_samples", "receipt_samples"):
        if candidate[key] < base[key]:
            reasons.append("reduced " + key)
    if candidate["corrections"] > base["corrections"]:
        reasons.append("more corrections")
    for key in LATENCY:
        if not math.isfinite(candidate[key]) or candidate[key] > base[key]:
            reasons.append("regressed " + key)
    ratio = primary(base) / primary(candidate)
    # Conservative quantization bound: do not cross the threshold by one counter tick.
    base_error = base["host"]["server"].get("counter_resolution_seconds", 0.0)
    candidate_error = candidate["host"]["server"].get("counter_resolution_seconds", 0.0)
    conservative = ((max(0.0, base["host"]["server"]["cpu_seconds"] - base_error) / base["completed_ticks"])
                    / ((candidate["host"]["server"]["cpu_seconds"] + candidate_error) / candidate["completed_ticks"]))
    return {"cpu_seconds_per_tick_baseline": primary(base),
            "cpu_seconds_per_tick_candidate": primary(candidate),
            "cpu_speedup_raw": ratio, "cpu_speedup_conservative": conservative, "valid_quality_pair": not reasons,
            "reasons": reasons, "500x": not reasons and conservative >= 500.0}

def save(path, data):
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n")
    os.replace(temp, path)

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--baseline", type=Path, required=True)
    p.add_argument("--candidate", type=Path)
    p.add_argument("--client", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--rounds", type=int, default=3)
    args = p.parse_args()
    if args.rounds < 3:
        p.error("minimum 3 trials or pairs")
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    binaries = {"baseline": args.baseline.resolve(strict=True)}
    if args.candidate:
        binaries["candidate"] = args.candidate.resolve(strict=True)
    client = args.client.resolve(strict=True)
    hashes = {name: hash_file(path) for name, path in binaries.items()}
    revisions = {name: subprocess.check_output([path, "--build-revision"], text=True).strip()
                 for name, path in binaries.items()}
    if revisions["baseline"] != PIN:
        raise ValueError(f"wrong baseline revision: {revisions['baseline']!r}")
    if args.candidate and hashes["baseline"] == hashes["candidate"]:
        raise ValueError("identical binaries cannot show an optimization")
    original = mc.settings
    original_host_window = mc.host_window
    def exact_host_window(points, start, seconds):
        row = original_host_window(points, start, seconds)
        if row is None:
            return None
        end = start + seconds * 1_000_000_000
        a, b = (min(points, key=lambda v: abs(v[0] - t)) for t in (start, end))
        row["cpu_seconds"] = b[2] - a[2]
        row["elapsed_seconds"] = (b[1] - a[1]) / 1e9
        row["counter_resolution_seconds"] = 1 / os.sysconf("SC_CLK_TCK")
        return row
    mc.host_window = exact_host_window
    def seeded(kind, root, port):
        marker = original(kind, root, port)
        with (root / "server.properties").open("a", encoding="utf-8") as f:
            f.write('engine.seed="0"\n')
        return marker
    mc.settings = seeded
    report = {"baseline_revision": PIN, "revisions": revisions, "sha256": hashes,
              "probe_sha256": hash_file(client), "host": platform.platform(),
              "cpu_affinity": sorted(os.sched_getaffinity(0)), "seed": 0,
              "players": 100, "duration_seconds": mc.DURATION,
              "protocol": mc.DEFAULT_PROTOCOL, "trials": [], "pairs": [],
              "errors": [], "goal_met": False}
    save(out / "report.json", report)
    for i in range(args.rounds):
        results = {}
        order = list(binaries) if i % 2 == 0 else list(reversed(binaries))
        for name in order:
            trial = f"{i+1:02d}-{name}"
            try:
                row = mc.run("sculith", binaries[name], client, out, trial, 100, True, mc.DEFAULT_PROTOCOL)
                row["cpu_seconds_per_tick"] = primary(row)
                results[name] = row
                report["trials"].append(row)
            except Exception as e:
                report["errors"].append({"trial": trial, "error": str(e)})
            save(out / "report.json", report)
        if len(results) == 2:
            report["pairs"].append(compare(results["baseline"], results["candidate"]))
            save(out / "report.json", report)
    pairs = report["pairs"]
    report["goal_met"] = len(pairs) == args.rounds and not report["errors"] and all(r["500x"] for r in pairs)
    if pairs:
        report["median_raw_cpu_speedup"] = statistics.median(r["cpu_speedup_raw"] for r in pairs)
    save(out / "report.json", report)
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if not report["errors"] else 1

if __name__ == "__main__":
    sys.exit(main())

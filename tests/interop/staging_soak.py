"""Observe an already-running staging server; never connect or send commands."""

import argparse
import csv
import io
import json
import math
from pathlib import Path
import re
from statistics import median
import time

from soak_identity import pin_process, verified_capture, write_proof

HOURS = {"24h": 24, "72h": 72}
FIELDS = ("elapsed_s", "identity", "rss_kib", "tps", "mspt")
STATUS = re.compile(r"TPS:\s+(\d+(?:\.\d+)?)\s+MSPT:\s+(\d+(?:\.\d+)?)ms")
ANSI = re.compile(r"\x1b\[[0-9;]*m")
MAX_LOG_READ = 65536


def profile_identity(pid):
    proc = Path("/proc") / str(pid)
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    if stat[0] == "Z":
        raise ProcessLookupError("staging process is a zombie")
    status = (proc / "status").read_text()
    rss = next((line.split()[1] for line in status.splitlines()
                if line.startswith("VmRSS:")), None)
    if rss is None:
        raise ProcessLookupError("staging process has no resident memory")
    after = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    if after[19] != stat[19] or after[0] == "Z":
        raise ProcessLookupError("staging process identity changed during sample")
    return stat[19], int(rss)


def capture(args, pinned=None):
    """Sample process RSS plus *new* complete /tps rows from one open file."""
    start = time.monotonic()
    seconds = HOURS[args.profile] * 3600
    pending = b""
    with args.log.open("rb") as log, args.csv.open("x", newline="") as out:
        log.seek(0, 2)
        initial, _ = profile_identity(args.pid)
        writer = csv.writer(out)
        writer.writerow(FIELDS)
        while True:
            when = time.monotonic() - start
            try:
                identity, rss = profile_identity(args.pid)
            except (FileNotFoundError, ProcessLookupError):
                identity, rss = "exited", ""
            if pinned is not None and not pinned.matches():
                identity, rss = "exited", ""
            if identity != initial:
                writer.writerow((f"{when:.3f}", identity, rss, "", ""))
                out.flush()
                return 1
            data = log.read(MAX_LOG_READ + 1)
            matches = []
            if len(data) > MAX_LOG_READ:
                # Catch-up rows cannot be assigned to the current sample.
                log.seek(0, 2)
                pending = b""
            elif data:
                data = pending + data
                lines = data.split(b"\n")
                pending = lines.pop()
                if len(pending) > 4096:
                    pending = b""
                matches = [m.groups() for line in lines
                           if (m := STATUS.search(ANSI.sub("", line.decode(errors="replace"))))]
            tps, mspt = matches[-1] if len(matches) == 1 else ("", "")
            writer.writerow((f"{when:.3f}", identity, rss, tps, mspt))
            out.flush()
            if when >= seconds:
                return 0
            time.sleep(min(args.interval, seconds - when))


def finite(value):
    number = float(value)
    if not math.isfinite(number) or number < 0:
        raise ValueError("invalid non-negative metric")
    return number


def assess(rows, duration, interval, min_tps, max_mspt, max_rss_growth_mib):
    """Assess sampled thresholds, not percentile/tick-by-tick behavior."""
    times, memory, metrics = [], [], []
    identity = None
    for row in rows:
        t = finite(row["elapsed_s"])
        if times and t <= times[-1]:
            raise ValueError("timestamps must be strictly increasing")
        session = row["identity"]
        if not session:
            raise ValueError("missing process identity")
        if session == "exited" or (identity is not None and session != identity):
            return {"status": "fail", "reason": "staging process exited or was replaced"}
        identity = session
        times.append(t)
        rss = finite(row["rss_kib"])
        if not rss:
            raise ValueError("missing positive RSS")
        memory.append((t, rss))
        if row["tps"] and row["mspt"]:
            metrics.append((t, finite(row["tps"]), finite(row["mspt"])))
    deadline = interval * 3
    def covered(xs):
        return (len(xs) >= 2 and xs[0] <= deadline and xs[-1] >= duration - deadline
                and all(b - a <= deadline for a, b in zip(xs, xs[1:])))
    if (not times or times[-1] < duration or not covered(times)
            or not covered([t for t, _, _ in metrics])):
        return {"status": "insufficient_evidence", "reason": "duration, RSS or TPS coverage incomplete"}
    start = [rss for t, rss in memory if 3600 <= t < 7200]
    end = [rss for t, rss in memory if duration - 3600 <= t <= duration]
    if not start or not end:
        return {"status": "insufficient_evidence", "reason": "missing post-warm-up or final RSS baseline"}
    minimum = min(tps for _, tps, _ in metrics)
    maximum = max(mspt for _, _, mspt in metrics)
    growth = (median(end) - median(start)) / 1024
    return {
        "status": "pass" if minimum >= min_tps and maximum <= max_mspt
        and growth <= max_rss_growth_mib else "fail",
        "duration_s": times[-1], "rss_samples": len(memory), "console_samples": len(metrics),
        "minimum_sampled_tps": minimum, "maximum_sampled_mspt": maximum,
        "median_rss_growth_mib": growth, "peak_sampled_rss_kib": max(r for _, r in memory),
    }


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest="mode", required=True)
    for mode in ("capture", "report"):
        cmd = sub.add_parser(mode)
        cmd.add_argument("--profile", choices=HOURS, required=True)
        cmd.add_argument("--interval", type=int, default=60, choices=range(10, 121), metavar="10..120")
        cmd.add_argument("--csv", type=Path, required=True)
        cmd.add_argument("--expected-sha256", help="candidate executable SHA-256")
        cmd.add_argument("--proof", type=Path, help="new proof file on capture; matching file on report")
        if mode == "capture":
            cmd.add_argument("--pid", type=int, required=True)
            cmd.add_argument("--log", type=Path, required=True)
            cmd.add_argument("--staging", required=True, action="store_true")
        else:
            cmd.add_argument("--min-tps", type=finite, required=True)
            cmd.add_argument("--max-mspt", type=finite, required=True)
            cmd.add_argument("--max-rss-growth-mib", type=finite, required=True)
    args = cli.parse_args()
    try:
        if (args.expected_sha256 is None) != (args.proof is None):
            cli.error("provide --expected-sha256 and --proof together")
        if args.mode == "capture":
            if args.pid <= 1:
                cli.error("provide an existing staging server PID")
            if args.proof is None:
                return capture(args)
            if args.proof.exists() or args.proof.is_symlink():
                cli.error("capture proof must be a new file")
            if args.proof.resolve() in (args.csv.resolve(), args.log.resolve()):
                cli.error("proof, CSV, and console log must be separate files")
            pinned = pin_process(args.pid, args.expected_sha256)
            status = capture(args, pinned)
            write_proof(args.proof, args.csv, args.expected_sha256, args.profile, args.interval, status)
            return status
        if args.proof is not None:
            status, capture_bytes = verified_capture(
                args.proof, args.csv, args.expected_sha256, args.profile, args.interval
            )
            if status:
                print(json.dumps({"status": "fail", "reason": "pinned capture lost the original staging executable"}))
                return 1
            stream = io.StringIO(capture_bytes.decode("utf-8"), newline="")
        else:
            stream = args.csv.open(newline="")
        with stream:
            reader = csv.DictReader(stream)
            if tuple(reader.fieldnames or ()) != FIELDS:
                raise ValueError("bad evidence header")
            result = assess(reader, HOURS[args.profile] * 3600, args.interval,
                            args.min_tps, args.max_mspt, args.max_rss_growth_mib)
    except (OSError, ValueError, KeyError) as error:
        result = {"status": "insufficient_evidence", "reason": str(error)}
    print(json.dumps(result, sort_keys=True))
    return {"pass": 0, "fail": 1, "insufficient_evidence": 2}[result["status"]]


if __name__ == "__main__":
    raise SystemExit(main())

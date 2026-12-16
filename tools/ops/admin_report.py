"""Make an offline Sculith admin panel from explicitly supplied evidence."""

import argparse
import csv
from html import escape
import io
import json
import os
from pathlib import Path
import stat
import sys

# Reuse the staging capture schema and acceptance policy, not a second verdict.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests" / "interop"))
from soak_identity import MAX_PROOF_BYTES, verify_capture_bytes  # noqa: E402
from staging_soak import FIELDS, HOURS, assess, finite  # noqa: E402

MAX_CSV_BYTES = 4 * 1024 * 1024
MAX_HEALTH_BYTES = 16 * 1024
MAX_ROWS = 30_000
CHART_BUCKETS = 144
STATES = {"starting", "healthy", "stalled", "recovering", "stopping", "unavailable"}
HEALTH_NUMBERS = {
    "completedTicks": "Completed ticks",
    "withoutProgressMs": "Without progress (ms)",
    "stallThresholdMs": "Stall threshold (ms)",
}
VERDICTS = {
    "pass": ("Sampled thresholds passed", 0),
    "fail": ("Staging criteria failed", 1),
    "insufficient_evidence": ("Insufficient evidence", 2),
}


def read_bounded_bytes(path, limit):
    """Read a limited regular file; reject pipes before reading."""
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError("evidence must be a regular file, not a symlink or pipe")
    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0)
    flags |= getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_NOFOLLOW", 0)
    with os.fdopen(os.open(path, flags), "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("evidence is no longer a regular file")
        if info.st_size > limit:
            raise ValueError(f"evidence too large (limit {limit:,} bytes)")
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError(f"evidence too large (limit {limit:,} bytes)")
    return data


def load_health(path):
    raw = json.loads(read_bounded_bytes(path, MAX_HEALTH_BYTES))
    if isinstance(raw, dict) and raw.get("jsonrpc") == "2.0":
        raw = raw.get("result") if "error" not in raw else None
    if not isinstance(raw, dict) or not isinstance(raw.get("state"), str) or raw["state"] not in STATES:
        raise ValueError("not a sculith:server/tick_health result")
    selected = {"state": raw["state"]}
    for key in HEALTH_NUMBERS:
        if key in raw:
            number = raw[key]
            if type(number) is not int or not 0 <= number < 2 ** 64:
                raise ValueError(f"invalid tick health field: {key}")
            selected[key] = number
    return selected


def load_soak(data, duration):
    reader = csv.DictReader(io.StringIO(data.decode("utf-8"), newline=""),
                            strict=True)
    if tuple(reader.fieldnames or ()) != FIELDS:
        raise ValueError("invalid staging evidence header")
    rows = []
    last = -1.0
    for row in reader:
        if len(rows) >= MAX_ROWS:
            raise ValueError("too many staging evidence rows")
        if tuple(row) != FIELDS or any(value is None or len(value) > 96 for value in row.values()):
            raise ValueError("invalid staging evidence row")
        elapsed = finite(row["elapsed_s"])
        if elapsed <= last or elapsed > duration + 3600:
            raise ValueError("staging timestamps are out of order or outside the profile window")
        last = elapsed
        if not row["identity"].isprintable():
            raise ValueError("missing or invalid process identity")
        if row["identity"] != "exited" and not 0 < finite(row["rss_kib"]) <= 2 ** 40:
            raise ValueError("invalid RSS measurement")
        if bool(row["tps"]) != bool(row["mspt"]):
            raise ValueError("TPS and MSPT must be present together")
        if row["tps"] and (finite(row["tps"]) > 1000 or finite(row["mspt"]) > 86400000):
            raise ValueError("invalid TPS or MSPT measurement")
        rows.append(row)
    return rows


def series_before_restart(rows):
    """Do not combine two lifetimes into one chart even if a CSV includes both."""
    result = {"rss": [], "tps": [], "mspt": []}
    if rows:
        identity = rows[0]["identity"]
        for row in rows:
            if row["identity"] != identity or row["identity"] == "exited":
                break
            when = float(row["elapsed_s"])
            result["rss"].append((when, float(row["rss_kib"]) / 1024))
            if row["tps"]:
                result["tps"].append((when, float(row["tps"])))
                result["mspt"].append((when, float(row["mspt"])))
    return result


def label(text):
    safe = "".join(char if char.isprintable() else "�" for char in text[:160])
    return escape(safe)


def chart(title, points, duration, threshold=None):
    if not points:
        return f'<article class="chart"><h3>{escape(title)}</h3><p>No samples.</p></article>'
    bins = {}
    top = max(max(value for _, value in points), threshold or 0, 1.0)
    for elapsed, value in points:
        index = min(CHART_BUCKETS - 1, int(elapsed / duration * CHART_BUCKETS))
        low, high = bins.get(index, (value, value))
        bins[index] = min(low, value), max(high, value)

    def y(value):
        return 100 - value / top * 90

    marks = []
    if threshold is not None:
        edge = y(threshold)
        marks.append(f'<path class="threshold" d="M0,{edge:.3f} H{CHART_BUCKETS}"/>')
    for index, (low, high) in sorted(bins.items()):
        x = index + 0.5
        bottom, upper = y(low), y(high)
        # Include constant-value buckets as visible single marks.
        marks.append(f'<path class="range" d="M{x:.3f},{bottom:.3f} V{min(upper, bottom - 0.6):.3f}"/>')
    return (f'<article class="chart"><h3>{escape(title)}</h3>'
            f'<p>{len(points):,} samples · range 0–{top:,.1f}</p>'
            f'<svg role="img" aria-label="{escape(title)} sampled min–max by time bucket" '
            f'viewBox="0 0 {CHART_BUCKETS} 104" preserveAspectRatio="none">'
            + "".join(marks) + '</svg><p class="axis">0 h<span>'
            f'{duration / 3600:.0f} h</span></p></article>')


def metrics(items):
    return '<dl>' + "".join(f'<div><dt>{escape(name)}</dt><dd>{escape(value)}</dd></div>'
                            for name, value in items) + '</dl>'


def health_card(source, health):
    measurements = [(name, f"{health[key]:,}" if key in health else "Not reported")
                    for key, name in HEALTH_NUMBERS.items()]
    return ('<section><p class="eyebrow">Saved tick health · not live</p>'
            f'<h2>{escape(health["state"])}</h2><p>Source: {label(source.name)}. '
            'This snapshot is independent of any soak evidence on this page.</p>'
            f'{metrics(measurements)}</section>')


def soak_card(source, profile, duration, rows, verdict, thresholds, candidate):
    title, _ = VERDICTS[verdict["status"]]
    stats = series_before_restart(rows)
    minimum, maximum, growth = thresholds
    measurements = [
        ("Elapsed (h)", f'{float(rows[-1]["elapsed_s"]) / 3600:,.2f}' if rows else "None"),
        ("RSS samples before restart", f'{len(stats["rss"]):,}'),
        ("Console TPS/MSPT samples before restart", f'{len(stats["tps"]):,}'),
    ]
    if "median_rss_growth_mib" in verdict:
        measurements += [
            ("Minimum sampled TPS", f'{verdict["minimum_sampled_tps"]:.2f}'),
            ("Maximum sampled MSPT", f'{verdict["maximum_sampled_mspt"]:.2f}'),
            ("Median RSS growth (MiB)", f'{verdict["median_rss_growth_mib"]:+.2f}'),
        ]
    reason = f'<p>{escape(verdict["reason"])}</p>' if "reason" in verdict else ""
    provenance = (f'Candidate SHA-256 matched capture proof: {escape(candidate)}'
                  if candidate else 'Unpinned CSV: executable identity not verified.')
    return (f'<section class="{verdict["status"]}"><p class="eyebrow">{escape(profile)} staging soak</p>'
            f'<h2>{title}</h2><p>Source: {label(source.name)}</p><p>{provenance}</p>{reason}'
            f'<p>TPS ≥ {minimum:g} · MSPT ≤ {maximum:g} ms · median RSS growth ≤ {growth:g} MiB</p>'
            f'{metrics(measurements)}<div class="charts">'
            f'{chart("TPS", stats["tps"], duration, minimum)}'
            f'{chart("MSPT (ms)", stats["mspt"], duration, maximum)}'
            f'{chart("RSS (MiB)", stats["rss"], duration)}</div>'
            '<p>Marks show the sampled min–max within each bucket. Blank buckets have no readings; '
            'short gaps may share a bucket with valid samples. Dashed lines show TPS/MSPT thresholds. '
            'This is not a per-tick percentile or a production load claim.</p></section>')


HTML_HEAD = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy"
      content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<title>Sculith · Local admin report</title>
<style>
:root{color-scheme:dark;--bg:#11171d;--panel:#192229;--line:#364650;--ink:#e5edf2;--muted:#a8bac5;--mint:#8edcb8}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--ink);font:16px/1.55 system-ui,sans-serif}
main{max-width:75rem;margin:auto;padding:2rem clamp(1rem,5vw,3rem)}header{margin-bottom:2rem}
h1{font-size:clamp(2.25rem,6vw,4.55rem);line-height:1.05;margin:.45rem 0}.eyebrow{color:var(--mint);font:600 .8rem ui-monospace,monospace;text-transform:uppercase;letter-spacing:.13em}
h2{font-size:1.75rem;line-height:1.2;margin:.4rem 0;text-transform:none}h3{font-size:1.1rem;margin:.1rem 0}
p{margin:.6rem 0;color:var(--muted);overflow-wrap:anywhere}
section{border:1px solid var(--line);border-left:4px solid var(--mint);border-radius:.7rem;background:var(--panel);padding:clamp(1rem,3vw,2rem);margin:1rem 0}
section.fail{border-left-color:#ff9c9c}section.insufficient_evidence{border-left-color:#e5bf7e}
dl,.charts{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,15rem),1fr));gap:.7rem}
dt{color:var(--muted);font-size:.83rem}dd{margin:0;font-size:1.28rem;font-variant-numeric:tabular-nums}
dl div,.chart{background:#121a20;padding:.8rem;border-radius:.4rem}.axis{display:flex;justify-content:space-between}
svg{width:100%;height:7rem;background:#151f26;display:block}
.range{stroke:var(--mint);fill:none;stroke-width:.8}.threshold{stroke:#e5bf7e;stroke-width:.6;stroke-dasharray:3 2}
footer{font-size:.88rem;color:var(--muted)}
</style></head><body><main><header>
<p class="eyebrow">Sculith operations · offline evidence</p>
<h1>Local admin report</h1><p>A read-only snapshot from supplied files. No server management connection is made.</p>
</header>"""


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--csv", type=Path, help="CSV captured by staging_soak.py")
    cli.add_argument("--health-json", type=Path, help="Saved sculith:server/tick_health response")
    cli.add_argument("--profile", choices=HOURS)
    cli.add_argument("--proof", type=Path, help="Proof produced by the pinned soak capture")
    cli.add_argument("--expected-sha256", help="Expected staging executable SHA-256")
    cli.add_argument("--interval", type=int, choices=range(10, 121), default=60, metavar="10..120")
    cli.add_argument("--min-tps", type=finite)
    cli.add_argument("--max-mspt", type=finite)
    cli.add_argument("--max-rss-growth-mib", type=finite)
    cli.add_argument("--output", type=Path, required=True, help="New HTML file; never overwritten")
    args = cli.parse_args(argv)
    if not args.csv and not args.health_json:
        cli.error("provide --csv, --health-json, or both")

    cards, code = [], 0
    try:
        if (args.proof is None) != (args.expected_sha256 is None) or (args.proof and not args.csv):
            raise ValueError("--proof and --expected-sha256 require each other and --csv")
        if args.health_json:
            cards.append(health_card(args.health_json, load_health(args.health_json)))
        if args.csv:
            thresholds = (args.min_tps, args.max_mspt, args.max_rss_growth_mib)
            if not args.profile or any(value is None for value in thresholds):
                raise ValueError("--csv requires --profile and all three acceptance thresholds")
            duration = HOURS[args.profile] * 3600
            observed = read_bounded_bytes(args.csv, MAX_CSV_BYTES)
            status = 0
            if args.proof:
                status = verify_capture_bytes(
                    read_bounded_bytes(args.proof, MAX_PROOF_BYTES),
                    observed, args.expected_sha256, args.profile, args.interval,
                )
            rows = load_soak(observed, duration)
            verdict = (
                {"status": "fail", "reason": "Pinned capture lost the original staging executable."}
                if status else assess(rows, duration, args.interval, *thresholds)
            )
            code = VERDICTS[verdict["status"]][1]
            cards.append(soak_card(args.csv, args.profile, duration, rows, verdict, thresholds, args.expected_sha256))
        with args.output.open("x", encoding="utf-8") as report:
            report.write(HTML_HEAD + "".join(cards) +
                         '<footer>Static local HTML · no scripts, remote assets or command controls.</footer>'
                         '</main></body></html>\n')
    except (OSError, ValueError, csv.Error, RecursionError) as error:
        print(f"Could not finish admin report: {error}", file=sys.stderr)
        return 2
    return code


if __name__ == "__main__":
    raise SystemExit(main())

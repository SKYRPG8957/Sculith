# Offline admin report

`admin_report.py` turns local staging evidence into a self-contained HTML page.
It needs only Python 3. Open the generated file directly in a browser. No port,
JavaScript, web assets, server authentication, or command action is involved.

For `staging_soak.py`'s CSV, use the same profile and sample interval used at capture:

```sh
python3 tools/ops/admin_report.py --csv soak-24h.csv --profile 24h \
  --interval 60 --min-tps 19 --max-mspt 50 --max-rss-growth-mib 128 \
  --output staging-report.html
```

For a release candidate, additionally pass `--proof soak-proof.json` and
`--expected-sha256 <digest>` from your independently recorded candidate
executable. The panel checks the CSV bytes, profile, and interval against the
local proof and rejects changes. If the capture lost the original executable,
the panel reports failure even if the visible samples otherwise pass. Without
these flags the CSV is labeled unpinned. A proof file is local evidence, not a
signed attestation.

The TPS, MSPT, and RSS charts show each time bucket's sampled minimum and maximum,
not a smoothed or interpolated trace. A process restart is a failure and charts
stop at the restart. Empty buckets indicate missing evidence. For detailed
capture limits, see [Staging soak](../../docs/staging-soak.md).

If you already have a local JSON response from the authenticated management
method `sculith:server/tick_health`, add it with `--health-json tick-health.json`.
This option can also be used on its own:

```sh
python3 tools/ops/admin_report.py --health-json tick-health.json --output health.html
```

The health card shows an independent saved snapshot, not a live or correlated
server assertion. It reports only the watchdog state, completed ticks, time
without progress, and stall threshold. Do not provide any credentials to this tool.

The output must be a new file. The tool rejects non-regular or oversized input
files. It includes input basenames but never the raw records, authentication
fields, or process identity. Treat the generated HTML as potentially private
operational evidence.

With a soak CSV, exit codes mirror the staging assessor: **0** passed, **1**
failed, **2** insufficient or invalid evidence. A valid insufficient-evidence CSV
still yields a clearly marked page; malformed or unreadable files do not. For a
health-only report, **0** means the report was written, not that the saved state
was healthy.

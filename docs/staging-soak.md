# 24 h / 72 h staging soak (Linux)

Use a disposable staging world and locally controlled clients. Record the
exact revision, server settings, machine limits, and intended gameplay/load
separately. The observer does not connect, create clients, submit commands,
start/stop the server, or change the world.

1. Start the staging server and keep a single, non-rotating console log.
2. Set up the **staging console supervisor** to issue `tps` once every minute,
   slightly before the observer's minute boundary. Do not mix player action
   bars or other worlds into this console feed. Without a fresh console
   response per sample the observer records a gap rather than reusing
   an old value. Large log bursts also discard ambiguous timing evidence.
3. Observe the existing PID:

```sh
python3 tests/interop/staging_soak.py capture --staging --profile 24h \
  --pid STAGING_PID --log staging.log --csv soak-24h.csv
python3 tests/interop/staging_soak.py report --profile 24h --csv soak-24h.csv \
  --min-tps 19 --max-mspt 50 --max-rss-growth-mib 128
```

Use `--profile 72h` and a fresh evidence filename for 72 hours. Both modes take
`--interval` (10–120 seconds, default 60); use the same interval for observation
and reporting and arrange independent TPS sampling accordingly. Thresholds above
are example acceptance criteria, not release promises.

Report exit codes: **0** sampled thresholds pass; **1** process replaced/exited or
threshold exceeded; **2** insufficient duration, coverage, or malformed evidence.
The report compares the median RSS in hours 1–2 (after warm-up) with the final
hour's median, and checks the worst observed TPS/MSPT sample. This does not prove
a memory leak or leak-free runtime, a player load, tail latency, or continuous
20 TPS. Preserve CSV and console logs; don't rotate, replay or concatenate them.

## A short preflight before committing a staging slot

On Linux, run `python3 tests/interop/staging_restart_smoke.py /path/to/sculith`.
Use a trusted binary and retain its build revision separately. The wrapper
starts the binary twice with the same disposable flat world, listeners disabled,
and discards the test directory at exit. It requires readiness, a console TPS
response, a flush, and a clean stop on each launch, as well as world metadata
after the first stop. This is not evidence of client load or a 24/72-hour soak.

### Bound evidence to the release candidate

On Linux, use the expected SHA-256 from the candidate builder rather than
from untrusted report text. Supply `--expected-sha256 HASH --proof
soak-24h.proof.json` to both capture and report. Capture hashes the actual
`/proc/PID/exe` and checks its identity on every sample; if it changes or
disappears, the capture records failure. The sidecar pins the observed CSV,
profile and sample interval. Report assesses the same bytes it verified and
refuses different, missing or edited evidence.

An unbound report can still be useful for local debugging. A successful
sidecar check is not an attestation of the operator, workload or elapsed
time; keep external runner records, revision, CPU allocation and console log
alongside it.

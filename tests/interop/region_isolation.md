# Staging regional timing evidence

Use a disposable local copy of the same build, seed, dimension and fixed tick
rate for both runs. Put two player groups in disjoint **active** chunk extents
in the same dimension; don't open/close other regions during each hold. Run
with `SCULITH_REGION_TIMING=1` and capture the INFO-level console output to
separate files. Region IDs are runtime assignments: verify the same mapping
from the region layout trace in both captures. If the worlds have different
UUIDs or the region mapping differs, collect the stages in one staging process.
Keep one group unchanged and increase gameplay workload in the other only.
Verify the workload independently (e.g. bot/client counters); the reader cannot
infer what the players did. Use a warm-up and cool-down in each log.

Pick equal 5–600s windows inside the baseline and workload holds using
`due_ns` from each capture (relative monotonic clock; not epoch timestamps):

    python3 tests/interop/region_isolation.py baseline.log loaded.log \
      --world WORLD_UUID --peer 0 --subject 1 \
      --baseline-start-ns BASELINE_DUE --loaded-start-ns LOADED_DUE --seconds 30

Compare the peer's completion throughput, p95/p99 end-to-end lateness, and
sample counts separately from the loaded subject. Work duration excludes queue
delay; completion lateness includes it.
Also compare the time spent running subject jobs and the number of peer jobs
that completed strictly inside those jobs. A sustained peer rate alone could
come from jobs running only between subject jobs; nonzero overlap shows actual
peer progress during observed subject work. Equal timestamps do not prove
overlap. Same-owner overlap at the window edges is rejected. Low sample rate or missing edges may
indicate an overloaded region or incomplete logs, and should not be treated as
a pass. This is evidence about dispatched regional jobs, not global TPS,
the entire server's isolation, or a comparison benchmark with Folia. The
opt-in trace adds logging overhead; enable it in both runs, not production.

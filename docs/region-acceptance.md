# Regional execution acceptance for 0.2.5

The region scheduler already dispatches disjoint, eligible work independently.
This is separate from proving the whole game can tick region-locally. Keep a
world-level fallback whenever ownership or the safety of the operation is
unknown. Do not infer correctness from a throughput or TPS result alone.

| Boundary | Expected behavior | Verification |
| --- | --- | --- |
| Unrelated region changes | Existing regions keep their own cadence and bounded catch-up | Scheduler regression with layout churn and a stable peer |
| Current membership change | An overlapping successor waits for its predecessor's permit and next deadline. A disjoint region can continue. | Merge, split, retirement/reappearance, and randomized ownership churn |
| Interrupted dispatch | A rejected dispatch cannot spend a step or leave a live permit behind | Scheduler interrupted-dispatch regression |
| Region handoff to plugin | The requested chunk must still be owned by the active region; notification is not permission to mutate, tick or load a chunk | Bounded mailbox tests (including fairness with unrelated regions) and real staging cross-border follow-up |
| Native actor move and navigation | Reject stale entity identity and old owner; hand off only settled, valid operations; selected AI must have a world fallback | Identity/revision, overlapping permits, actual moving-entity stress |
| World timing and interactions | Preserve redstone and fluid deadlines, cross-boundary effects, and plugin callbacks that require ordered world coordination | Real mixed multi-region Java/Bedrock fixtures, still required |

The opt-in [isolation measurement](../tests/interop/region_isolation.md)
compares a loaded region against an unchanged peer (counts, throughput,
queue latency and p95/p99 completion), on the same pinned executable.
Use two, four and eight available server CPUs with separate load driver
affinity. Record workload, edition mix and region ownership. It does not
prove equivalent Folia behavior; do not set a performance claim without
comparable workload, hardware and repeated live measurements.

This track does not replace [release stability verification](stability-025.md).
World recovery, Wasm, long-run memory, actual clients, optional terrain
work, and operator tooling remain separate gates.

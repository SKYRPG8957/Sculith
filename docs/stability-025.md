# 0.2.5 stability track

Keep this track separate from the 0.2.4 release candidate. Do not turn an
unverified feature or an example into a production claim.

## P0: prove the existing engine holds up

| Gate | Evidence required |
|---|---|
| Long runs | 24-hour soak and separate 72-hour mixed workload on an isolated staging server. Record workload, RSS growth after warmup, MSPT, log and executable hashes, hardware, and observation coverage. Use [the staging observer](staging-soak.md); a process restart or missing evidence is not a pass. |
| Storage and recovery | Recover copied worlds/journals after scoped shutdown and controlled interruption; review diagnostics and prove unchanged saves can reopen, with no lost or duplicated committed arrivals. Run world writes against copies only. The [snapshot guard](world-snapshot.md) is not a live backup. |
| Virtual/native handoff | Check cold-cache XYZ movement separately from cache-following routes. Exercise automatic materialize/dematerialize/restore on the real host, including unloaded worlds and crash recovery. At most one authority owns a logical actor. |
| Compatible clients | Record rendered Java and Bedrock behavior, forms, HUD/model/pack delivery, inventory, scale and movement on supported versions. Protocol bots alone cannot prove rendered results. |
| Plugin and network isolation | Run allowed test components in staging, verify host limits and cleanup, and validate packet bounds with local decoder unit tests. No shared process isolation claims for native plugins. |
| Failure response | Confirm status errors are visible, readiness does not claim a healthy server after a stall, and restart/rollback never overwrites healthy or unknown data. |

The optional [Linux systemd unit](linux-supervision.md) handles abnormal
process exits; the tick watchdog reports a stall but does not stop or
restart the engine. [WIT compatibility](../tests/plugin-abi/README.md) is
checked separately from actual linking and lifecycle execution.

`[plugins].legacy_callback_fuel` opts into instruction counting on the
sequential Wasm v0.1 host. It is not wall time, and nested calls share the
root call's budget. It does not add the same limit to concurrent v0.2
invocations or to native code. The Wasm startup guard covers configured
non-shared linear memory, not host allocation or whole-process RSS.

## P1: measure and harden behavior

- Repeat identical steady and burst tests on 2, 4 and 8 server cores with load
  drivers assigned separately. Compare 100-, 200-, and 500-client scenarios
  as targets, not proven capacity. Separate steady, burst, recovery and
  chunk-generation observations; never drop required updates to improve a score.
- Track vanilla compatibility and plugin ABI with matching real clients and
  versioned fixtures. Aim for 100 crash-recovery runs and 1,000 reload cycles on
  throwaway worlds; record completed runs and results.
- Measure virtual-object capacity after bounds and correctness are verified.
  100,000 virtual objects is a test target, not the current scheduler limit.
- Implement online backups only after an engine-wide consistent checkpoint
  covers player sessions, metadata, pending region writes, and plugin state.
  Keep optional work budgets separate from essential server or protocol work.

## P2

A management panel and package manager are deferred until the operational
gates above have evidence. A local synthetic result or static review is not
a substitute for packaging, launching and verifying the target server.

## Integration status and remaining evidence

| Track | Implemented here | Evidence still needed |
| --- | --- | --- |
| Continuous operation | Watchdog, optional service, staging observer, offline health and soak report | Run real 24 h and 72 h jobs with captured coverage on the target binary |
| Storage and recovery | Same-directory unique atomic staging; offline full, incremental and CoW workflows; forced-exit smoke tooling | Live globally consistent checkpoint, write-failure integration and staged process-crash trials |
| Virtual/native lifecycle | Ownership coordinator and durable final pose checkpoint before native removal | Concrete Minecraft entity/save adapter and repeated close/reopen tests in a running server |
| Plugin loading and isolation | Frozen WIT compatibility check, native ABI check, startup memory cap, legacy CPU fuel and concurrent admission cap, digest-pinned local staging | Real-client plugin checks, concurrent per-callback interruption and transactional runtime rollback |
| Java/Bedrock compatibility | Bounded packet validation, executable fixtures, built-in comparison tools | Record actual client sessions, rendered packs/HUD, vanilla behaviors and client-side regressions |
| Instantaneous and mixed load | Optional work shedding, dedicated server/load affinity and 100/200 workload configurations | Comparable 2/4/8 CPU results, 500-client cohort, large virtual-object and AI stress evidence |
| Additional chunk work | Directional delivery, optional saved-summary warm (earliest edge on diagonals; signed world bounds), opt-in event/cadence, exact byte sharing and loaded-terrain route candidates | Real decode/generation prefetch design, live measurement, GPU parity/performance, world-scale ownership and state sync |
| Operator experience | Static local diagnostics and a no-execution verified package staging tool | Signed catalogs, live deployment/rollback controls and supported operator integration |

An entry in the middle column is not an acceptance pass for the right column.

### Region/plugin boundary

The native `World::request_regional_handoff` API issues a bounded one-shot
notification when the active region observes a currently owned chunk. A
receiver waits off the tick thread. The receipt is not a permit to mutate
the world and does not authorize the caller's subsequent work after ownership
changes. Missing or retired terrain is not loaded to fulfill a request.
Native plugins must be rebuilt against this candidate's ABI.

# Bedrock block-use interoperability

This Go client uses pinned gophertunnel and Dragonfly implementations. It is a
test tool, not a server dependency. Use a scratch world and loopback listeners.
It connects through NetherNet; it does not verify Windows GDK rendering.

## Bedrock versions

The probes log in as Bedrock 1.26.71 on protocol 2259 and 1.26.63 on protocol 2225.
Build both clients from this folder. The nested Go workspace pins gophertunnel
v1.64.0 for 2259. Rebuild older binaries to record the login version in burst reports.

```sh
go build -o /tmp/travel-2225 ./cmd/burst
(cd protocol-2259 && go build -o /tmp/travel-2259 ../cmd/burst)
```

### Forwarded Bedrock joins

Run from the repository root on Linux. Each probe joins a temporary server
through a loopback UDP forward. The test requires a spawn and datagrams in both
directions. It exercises an explicit IPv4 address and a DNS name without public DNS.

```sh
(cd tests/interop/bedrock && go build -mod=readonly -o /tmp/probe-2225 .)
(cd tests/interop/bedrock/protocol-2259 && go build -mod=readonly -o /tmp/probe-2259 ..)
python3 tests/interop/bedrock_forwarding.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
```

### Continuous travel

Use a fresh copy of a creative flat Overworld for each run. Set the server view distance to 8 and bind it to loopback. Run the following command once for each combination of `version` (2225 or 2259) and `cache` (true or false). Restart with a fresh copy between runs so each flight starts at the same position.

```sh
version=2259
cache=true
"/tmp/travel-$version" -address 127.0.0.1:19132 -terrain-travel \
  -travel-fly -travel-cache="$cache" -travel-chunks 6 -travel-speed 0.4 \
  -travel-radius 8 -travel-settle 4s -travel-drop-outside-publisher \
  -travel-require-nearby -output "/tmp/travel-$version-$cache.json"
```

With `-travel-require-nearby`, the client samples the 5×5 area every nine movement inputs and at the end of the east and southeast legs, before waiting for late data. A column must fall inside the current publisher radius and include the v9 Overworld bottom section at Y −4. Cached columns also need every section and biome blob. This check expects Sculith's full columns. It excludes headers that only advertise subchunks for later requests.

On a publisher move or resize, the nearby check keeps the overlap. Returning to an expired column requires a fresh LevelChunk header, even when a late reply supplies all of its cached blobs. In nearby mode, publisher-filtered and radius-filtered coverage report live floors. Raw coverage retains the receipt history.

Read `legs[].nearby` for the number of moving samples with a missing center, 3×3 or 5×5 area. The first gap records the input tick, player chunk, missing chunk and active publisher. `settled_missing_columns` counts columns after the wait. A gap during movement still fails the command if the column arrives later. Pending cache requests and server teleports during travel also fail the check. The client writes the report before returning a failing status. Without the flag, the client keeps its existing diagnostic behavior.

Run the regression tests on both protocol versions from this folder.

```sh
go test ./cmd/burst
(cd protocol-2259 && go test ../cmd/burst)
```

## Gameplay checks

Run the four-observer winter test from the repository root. It starts a temporary
flat world with the full pack. Both protocols join before and after a mob is
equipped. Each observer checks the two hand slots, six drops and two adjacent
grids of 25 blocks against its own registry and the earlier block shapes.

```sh
(cd tests/interop/bedrock && go build -mod=readonly -o /tmp/probe-2225 .)
(cd tests/interop/bedrock/protocol-2259 && go build -mod=readonly -o /tmp/probe-2259 ..)
python3 tests/interop/winter_views.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
python3 tests/interop/winter_events.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
python3 tests/interop/arrow_order.py target/release/sculith /tmp/probe-2225 /tmp/probe-2259
```

`arrow_order.py` connects both Bedrock protocols and the latest supported Java
protocol to one world. It spawns 512 arrows, removes the 256 odd positions from
farthest to nearest, then clears the survivors. Each viewer maps its own entity
IDs to the spawn coordinates. All three must receive the same ordered removals
and the server must report 256 survivors after the first command and zero
after the second.

`winter_events.py` runs a second flat world with two concurrent observers.
Each one sees 18 falling blocks and 18 pairs of impact particles and sounds.
The 2259 observer checks all 16 zombie conversion sounds. The 2225 observer
checks the six supported sounds and the pointed dripstone fallback for icicles.
The observer also checks the source actor ID, flags and age-dependent position.

`winter_views.py` requires four `WINTER_VIEW_PASS` records. A missing update or a
different actor ID fails the run. Check how those states render in the app
separately.

`--pick-check` also checks hotbar selection against the pick behavior in
Dragonfly `0f9a3a573626`: select an existing hotbar stack without moving it,
or create a new Creative item in the first empty hotbar slot. The check sends
different client hint values, including 9, moves a stack into storage through
`ItemStackRequest`, and picks it back into an occupied hand. It verifies all 36
inventory slots after each pick. Run through the combined harness with `--picking`.

`--actor-pick-check` picks a nearby pig, reuses its egg after selecting another
hotbar slot, and rejects a distant pig and a 64-bit ID that would alias the nearby
pig if truncated. The harness option `--actor-picking` prepares those entities.
The client-origin latency echo orders the rejection checks before the valid pick.
Actor data copying and entities without a mapped spawn egg are not implemented.

`--pick-events` and `--pick-mutation` are driven by the harness's `--pick-events`
option with the native connection fixture installed. They check cancellation and
inventory changes made during a Rust slot-selection callback. The combined
harness also exercises the same operations over the stock Java protocol.

`--creative-inventory` on the harness runs `--survival-creative-check` and
`--creative-inventory-check` after changing the copied server's default mode.
They check creative creation permissions, catalogue IDs 0 and UINT32_MAX,
repetition bytes 0/1/255, excessive transfers, full stacks, invalid destinations,
and every inventory slot after rejection.
On 2259 the probe requests a full stack of chiseled soulshale using its received
creative ID. It checks the block state in the hotbar and verifies that survival
mode rejects the same request. On 2225 it checks that the native entry is absent.
Invalid creative IDs are also sent after a slot swap in the same request; the
swap must not take effect. No plugin is needed for these checks.

The harness also runs `--creative-flow`: create a cursor stack, split it into
the hotbar through an ordinary request, create another stack and drop a new
stack into the world. It checks both inventory and cursor state throughout.

`--creative-events` requires the native event fixture and runs `--creative-deny`
and `--creative-mutate`. A later event vetoes an earlier planned swap, and
cursor creation and drops must also be rejected without changing any slots.
Callbacks read the screen and inventory; another callback writes a stack that
must survive the rejected plan. The harness exercises the same veto and mutation
over Java and requires an explicit correction packet there.

It also runs `--destroy-deny`, `--destroy-mutate` and `--destroy-allow` for partial
and full destruction, including a cursor clear and multiple reductions of one
slot. A veto preserves preceding moves; a callback-written stack survives.
Both editions include allowed clears as controls. Destruction must not spawn
a world item.

`--inventory-requests` seeds two diamond stacks and a grass stack through console
commands in the copied world. Survival and Creative clients send failing
requests after a slot swap or drop; every main-inventory slot and the cursor
must retain their previous state. Cases cover incompatible/full stacks, counts,
slot bounds, standalone consumption and Creative-only destruction. Positive
cases cover same-slot transfers, cursor splits, storage swaps and world drops.
A Spectator client must fail to move a stack.

`--legacy-inventory` also uses console-seeded Survival inventory. A slot query
must return the requested values without dropping items. Forged normal/mismatch
journals, invalid query bounds, unowned hands and unmatched drops must preserve
all slots. Predicted journals in standalone and input-carried item use cannot
grant or spawn items. A valid legacy drop removes one server-owned item. Survival
placement with a predicted inventory decrement must place a diamond block and
consume exactly one item on both paths, checked against Dragonfly's block registry.

`--legacy-events` requires the native fixture and checks that legacy drops and
implicit hotbar selection honor the existing Rust cancellation callbacks.

`--click-events` checks the existing click event on both editions: original
slot/cursor snapshots, click veto before the interaction event, and a native
callback mutation retained when the plan becomes stale. Native requests report
an unknown gesture; the Java number-key swap retains its button value. A cursor
drop is vetoed as an outside click, then returned to its destination without
losing items. The legacy probe also checks that hotbar drops do not invent a
UI click. The native fixture is required.

`--inventory-events` uses the native fixture to veto ordinary interaction or
item dropping and mutate a destination during a callback. It checks the whole
request is rejected while preserving callback-made changes. The Java check
vetoes a normal inventory swap and requires a correction before its ping reply.

`--item-use-events` checks that interaction callbacks precede equipping a helmet
and starting consumption. Cancelled uses preserve inventory; callback-written
grass stacks survive. Allowed controls equip the helmet or eat a golden apple.
Native checks include standalone and input-carried use requests, head-slot
queries and delayed drop checks. Java checks require an explicit correction
after veto or mutation. Callbacks read the inventory, screen, head equipment
and active-use timer before any default effects.

`--close-events` opens the player inventory, moves one item onto the cursor and
closes it. Both editions must return held items without losing them. Native
correction must use the UI window and preserve a callback-written inventory and
cursor stack, which the client then moves back into inventory. A delayed latency
barrier checks that returning items with available space creates no world drop.

`--tracking-events` on the harness uses the native fixture to delete a nearby
mob inside outgoing spawn and motion callbacks. It runs `--tracking-events`
and `--tracking-data-events` in the client, checks packet cancellation and
despawn, then requires a normal latency reply after removal completes.
On failure, the harness reports the failing mode, client handshake milestones
and server events since that connection's offer. The evidence directory keeps
both client logs and `logs/nethernet.log`. Each mode runs once. The selected local ICE
candidate is classified by loopback status. Send events record write attempts.

Prepare a Java 26.3 flat world with grass at Y=-61. In the official Java server:

```
forceload add 0 0
setworldspawn 0 -60 0
setblock 2 -60 2 minecraft:diamond_block
save-all
stop
```

Wait for the force-loaded chunk before setting the block. Copy the stopped
world to the Sculith scratch directory, select `world.chunk.type = "anvil"`,
and start Sculith there. For this local test only, use Creative mode and disable
both edition authentication settings and `online_mode`. Set `spawn_protection = 0`
in this scratch configuration: the probe builds beside spawn. Restrict both
listeners to `127.0.0.1`. Leave the original map untouched.

```sh
go build -mod=readonly -o probe .
./probe http://127.0.0.1:19132
```

The probe picks the imported diamond block, places and breaks through standalone
and input-carried transactions, tests a negative predicted held-stack ID and an
input-carried slot journal, then leaves a new marker at `(3,-60,2)`. Updates are
checked against Dragonfly's block-state registry. A timeout or missing committed
update fails the probe.

Stop the server with `stop`, restart the same world, then:

```sh
./probe http://127.0.0.1:19132 --read-persisted
```

This must pick the newly saved diamond marker. To check Anvil output with the
official Java server, use another copy of the stopped world, force-load chunk
`0,0`, then run `execute if block 3 -60 2 minecraft:diamond_block run say
SCULITH_SAVED_MARKER`. That also checks a different implementation can read the
saved region.

The binary fixture beside the Rust PlayerAuthInput tests was independently
encoded by gophertunnel `e2251a60f71d` for protocol 2225. It includes the mainhand
byte previously missing from the input-carried item-use decoder.

For a shared-pack transfer and Java configuration regression test, from the
repository root:

```sh
python3 tests/interop/shared_resources.py /path/to/sculith /path/to/probe \
  --world /path/to/stopped-flat-world --delayed --building
```

This copies the world and test resource fixtures into a temporary directory. It
checks both archive transfers, a delayed and fragmented Java pack acknowledgement,
one configuration exchange, Java play entry, and the four native building paths.
It changes the source after startup to check that active transfers use the same
frozen snapshot. The copied test world disables natural spawning and mob loot
before joining, so entity cleanup cannot leave unrelated drops in later checks.
It disables spawn protection and removes mobs before the building probe. No
original world is changed. This is protocol testing;
it does not check rendering or audio playback.

With the Rust fixture installed, `./probe http://127.0.0.1:19132 --forms-check`
checks shared simple, modal, custom and dismissed forms. See the fixture README
for the combined `--forms --plugin` harness invocation.

The same harness accepts `--models` with the Rust fixture. It checks native actor
registration, spawn metadata, scale and position updates, removal and late
watchers against Java, then restarts the copied world and checks persistence.
The `--models-check` and `--model-snapshot` probe modes are driven by that harness;
`--model-unavailable` checks that a missing mapping does not leak a fallback actor.

`--packet-edits` checks ID and payload replacement, cancellation and an untouched
sentinel from the stable Rust Wasm fixture. `--connections-plugin` installs the
native connection fixture into the scratch server and checks the pre-player
stages. See the [connection fixture](../connections/README.md) for its build and
harness invocation.

## Bedrock load test

Build the burst client and run the harness from the repository root with an
optimized server, a stopped flat world and the Sculith RPG Wasm example.

```sh
(cd tests/interop/bedrock && go build -mod=readonly -o /tmp/sculith-burst ./cmd/burst)
python3 tests/interop/bedrock_burst.py --server /path/to/sculith \
  --world /path/to/stopped-flat-world --client /tmp/sculith-burst \
  --rpg /path/to/sculith_rpg.wasm --players 100 --play 60 \
  --port 19195 --arrow-wave 1024 --output /tmp/sculith-arrows-1024.json
```

The harness copies the world and drives clients at 20 inputs per second on
loopback. Natural spawning is disabled before the first login. The default
uses the base engine with no summoned pigs. Bows and arrows work in this mode.

For a separate mob workload, pass `--pigs 64`. The harness installs the pack
in the temporary server, enables only `pigs` and summons 64 invulnerable pigs
with AI enabled. It checks the server replies and the viewers that saw pigs.
Record `server_content` and `pigs_requested` alongside the timings. Compare
runs with the same mob count and module selection.

At view distance 16, the Bedrock client
checks all 797 columns in the published circle. Extra columns outside the
circle cannot stand in for missing terrain.

Set `--arrow-wave` to `256` or `1024` to fire one repeating command
block while everyone is playing. The report records its success count, the
number of spawned arrows and timings for the matching world tick. Rebuild
the client after updating the driver. Each viewer must receive the same child
actor IDs exactly once. `arrow_receipts` reports missing or excess IDs,
duplicates and invalid zero IDs. Only new arrows at the child position count.
When the Bedrock viewers agree on the order too, the report includes
`common_arrival_order`. Mixed runs compare the unsorted sequence against every
Java viewer and report `same_arrow_order` independently of ID equality and TPS.

The driver timestamps JOIN, PLAY and FINISHED on its monotonic clock. It aligns
the server's cadence trace using the shortest observed output delay. It checks
every consecutive 100-tick window separately for join and play. A shorter phase
uses all ticks in that phase. Missing markers, an incomplete trace or a phase
with no completed ticks leave the corresponding timing check unverified.
`--require-budgets` requires both phases to be measured. Check `tick_phases`
for the reason when `tick_summary` contains a null value. In this mode incomplete
cadence data exits with code 1, even if the other phase exceeded its budget.

The server cadence trace measures server work. For release tests also record
the shared world's completed ticks and work time. Mark real-client FPS
separately. Repeat with the same world, client, CPU allocation and settings.

### Shared Bedrock and Java load

Run the driver with Python 3.11+ from the repository root. Use a copy of
the same stopped flat world for each run. The driver stages one temporary
server and gives it a loopback Java listener for the additional viewers.
Java clients join before the Bedrock group and start moving at the Bedrock
play marker. Each client sends movement at 20 Hz. The repeatable candidate
series defaults to Java 26.4.1 (779). With `--java-protocol 777 778 779`, 25 Java
viewers alternate between 26.3 (9), 26.4 (8) and 26.4.1 (8). Each viewer records
its protocol and the IDs of the arrows it received. Compare like cohorts.

```sh
python3 tests/interop/bedrock_burst.py --server target/release/sculith \
  --world /tmp/flat --client /tmp/travel-2259 --players 75 --java-players 25 \
  --play 60 --arrow-wave 1024 --output /tmp/sculith-qa/base-1.json
```

Use a new output file for each run. Repeat with `--full-pack` for all
Sculith Vanilla modules and separately with `--rpg /path/to/sculith_rpg.wasm`
for a Wasm workload. Keep the pig count at zero in all three runs.
Use `--play 112 --hold-seconds 60` to keep both groups of 1,024 arrows alive.
In that mode the driver also checks the tagged population six times and the
number of entities on every tick of the hold. Each Java viewer's sorted IDs
must match the Bedrock viewers' common IDs. Missing IDs, duplicates, early
disconnects and the wrong number of players in the measured world fail the run.

The JSON report and its sibling `.ticks.tsv` file belong together.
Recompute per-run results from the command block's world with the following
command. Supply the JSON files for one server binary. Never mix profiling
and non-profiling runs in a comparison.

```sh
python3 tests/interop/mixed_report.py /tmp/sculith-qa/base-1.json > /tmp/sculith-qa.csv
```

The gate requires 20 TPS and a P95 of at most 50 ms in every sliding window of
100 consecutive world ticks. The server starts ticks on a fixed 50 ms schedule
and never early. An interval misses 20 TPS when its last tick starts 5 ms or
more behind the schedule of the first (`schedule_slip_ns`), or when a whole tick
is missing (`whole_ticks_over_budget`). Over one minute, a steady slowdown of
0.01% is enough. The first-to-last completion rate also contains the difference
in work between those two ticks, so it can fall just below 20 on a server that
is on time. It is reported but not scored. In the CSV,
`passed` covers those two interval targets. `trial_passed` includes every interval
and all recorded workload checks, including the spawn tick and packet delivery.
The play and hold rows share the same `trial_passed` and `failed_checks` values.
Exit code 1 indicates invalid evidence, including an incomplete join or play
cadence trace. Code 2 indicates a measured failure. This command checks only
the supplied reports. Use `MIXED_SUMMARY` for the full series verdict.
Check player FPS separately on the official clients. For a quick protocol
check, replace `--world` with `--empty-flat` and reduce the client count.

### Repeat a candidate run

Run the following from the repository root on Linux with Python 3.11 or newer.
The driver opens a separate loopback server and copies the stopped fixture
for each trial. Keep the output outside that fixture. Allocate a new path
for each series. The Go commands for both clients are under [Bedrock versions](#bedrock-versions).

```sh
cargo build --locked --release -p sculith
cargo build --release --locked --target wasm32-wasip2 --manifest-path examples/sculith-rpg/Cargo.toml
root=$(mktemp -d)
python3 tests/interop/prepare_flat.py target/release/sculith "$root/fixture"
python3 tests/interop/mixed_series.py --server target/release/sculith \
  --world "$root/fixture/world" --client /tmp/travel-2259 \
  --rpg examples/sculith-rpg/target/wasm32-wasip2/release/sculith_rpg.wasm \
  --output "$root/results"
```

Add `--profile` for a separate 60-second base run after the scored trials.
The `MIXED_PROFILE` record reports mean, P95 and command tick times in ms
for each phase. Bedrock and Java input times are part of total input time.
The detailed traces stay in `diagnostic.*.tsv`. A missing trace or a clock
mismatch produces `MIXED_PROFILE_INVALID`. Neither result changes the
27 trials or their release scores. To review the scored reports separately,
exclude `diagnostic.json` from the input list.

```sh
python3 tests/interop/mixed_report.py "$root"/results/wave-*.json "$root"/results/hold-*.json > "$root/results.csv"
```

In each `MIXED_RESULT`, compare `timing.first_tick_ms` with
`timing.last_tick_ms` to see which work changed between the two endpoints.
The difference of the totals explains `work_delta_ns` after conversion to
nanoseconds. Add `start_delta_ns` to recover the full completion time error.

For the play interval, `motion_timeline` locates the longest gap between
matched movement updates for a Bedrock viewer. Subtract `duration_ms` from
`end_after_play_start_ms` to find its start. Compare that interval with
`command_start_ms` through `command_end_ms` on the same host clock.
`play_start` and `play_end` include the time to the nearest matched update.
For `between_updates`, compare the receive gap with `matched_input_spacing_ms`.
A gap may occur outside the arrow wave or span several world ticks.
These timestamps bracket the world tick body. The 50 ms spawn budget uses
`spawn_ms`, which also charges movement processed between ticks. Command
dispatch time is a part of this total.

For the full play interval, `MIXED_RESULT.cleanup.command_round_trip_ms`
measures the time from submitting the arrow removal command to observing
its console reply. When consecutive ticks show the matching drop in entity
count, `between_ticks_ms` covers the time from the earlier tick's end to the
next start. `completion_gap_ms` also includes that next tick. These values
include scheduling delays. They cannot isolate command execution time.

The Rust workflow offers `779` and `777 778 779` under `java_clients`. The local
`--java-protocol` option can also select a subset of these versions.
The series verifies all 25 viewer versions before accepting a measurement.

The six wave rounds cover all permutations of base, full and base with the
RPG plugin. Three further rounds hold 2,048 arrows for 60 seconds. Every
run has 75 Bedrock 1.26.71 players (2259) and 25 Java players (779 by default), view distance
16 and simulation distance 4. Each server exits before the next starts.
A nonzero exit status preserves the failed trials. Code 1 means a run was
invalid, including missing join or play cadence observations. Code 2 means
all runs were valid and at least one missed a tick target or workload check.
Movement gaps describe network delivery. Record rendered frames separately
in each game app.

To cover the opposite quadrants in the same world, run both directions
together at view distances 8 and 16 with the client cache on and off.

```sh
for version in 2225 2259; do
  python3 tests/interop/paired_travel.py target/release/sculith "/tmp/travel-$version" \
    --world "$root/fixture/world"
done
```

### Windows

Run the following from the repository root in PowerShell with Python 3.11+
and Go installed. Use a stopped, flat test world. Build the RPG Wasm plugin
separately and supply its path. Reports and logs go in a new directory for
each run. The server ZIP only needs to provide `sculith.exe`.

```powershell
Push-Location tests/interop/bedrock
go build -o ../windows/bedrock-test-client.exe ./cmd/burst
Pop-Location
py -3 tests/interop/windows/run-test.py C:\Sculith\sculith.exe --world C:\QA\flat --rpg C:\QA\sculith_rpg.wasm --output-dir C:\QA\reports --quick
```

The quick check runs two clients for eight seconds. Omit `--quick` for
100 Bedrock clients and a 60-second play phase. Both modes use the pigs
module, 64 pigs, a required resource pack and RPG healing. Use `--client`
to select a different test client.

### Compare movement on local servers

Start each server on loopback with the same flat world settings, view distance
and CPU allocation. Use the same burst client for both servers. For a separate
movement test with 100 players, start logins 100 ms apart and wait for everyone
to spawn before starting the 45-second movement window.

```sh
/tmp/sculith-burst -address 127.0.0.1:19195 -players 100 -join-interval 100ms \
  -movement-only -play 45s -output /tmp/movement.json
```

Omit `-join-interval` to test simultaneous admissions. Keep the results of
these two tests separate. `-movement-only` skips RPG commands and client
latency probes. A server may send a temporary position while searching for a
spawn. The client waits for the resolved position within the admission timeout.

Check `spawned` and `survived` against the requested player count.
`minimum_peer_motion_changes` counts distinct horizontal updates for the
viewer who saw the fewest. The latency samples require a matching input
position. Check `minimum_matched_peer_inputs_percent` before comparing
latencies, since position corrections can reduce the sample set.

The comparison adds `-walk` to `-movement-only`. Each player starts at its
negotiated spawn and sends a 20 Hz walking path, including per-step delta,
heading, forward movement, vertical collision and teleport acknowledgements.
`peer_input_to_visible_motion` measures time from sending the input to another
client reading that position. `intervals_between_received_peer_changes_ms`
counts consecutive position changes at the receiving client, including
positions that did not match an input. Neither metric measures rendered FPS.

To repeat the comparison on a Linux host, run the following from the repository
root with a fresh output path. The two servers run one at a time, in alternating
order. Each uses its flat generator, view distance 16, simulation distance 6
and an offline NetherNet listener on loopback. The default run uses 100 Bedrock
1.26.71 clients on protocol 2259. Tick and CPU metrics use the middle 60 seconds
of the 66-second walk.
Peer delay, receipt intervals and corrections cover the full walk. Only
`CorrectPlayerMovePrediction` packets count as corrections.

```sh
python3 tests/interop/movement_compare.py --server target/release/sculith \
  --client /tmp/travel-2259 --output /tmp/sculith-comparison --rounds 3 --host-metrics
```

For a separate 1.26.63 comparison, pass `--bedrock-protocol 2225 --client /tmp/travel-2225`
with a fresh output directory. Live comparisons check the protocol and
`bedrock_game_version` on both servers. For older files that lack a login version,
`movement_compare.client_metrics(data, protocol=2225, archived=True)` keeps the
version unknown. Supply the actual protocol and player count for that file.
The shared-world series accepts only 1.26.71. Use `mixed_report.py` to inspect
archived shared-world measurements.

For smaller servers, set `--players 25` or `--players 50`. Use a new output directory
for each size. The same delivery and timing checks apply to every player.
Only the 100-player series can pass `--require-lead`.

On Linux, `--host-metrics` samples each process separately. The `host` section
of `MOVEMENT_RESULT` gives the average number of CPU cores used in the central
minute and the highest resident memory in MiB since process start through
the sample nearest its end. `boundary_error_ms` is the larger of the two
timing errors. A missing sample or a boundary error over 500 ms leaves
that process's measurements null. `MIXED_RESULT` reports CPU over the full
play phase and peak resident memory through the workload markers.

With `--host-metrics`, a rejected trial also emits `MOVEMENT_DIAGNOSTIC`
with the original error, available client failures and the same resource
window. It never counts towards a valid pair. For missing initial terrain,
open the trial's client JSON and inspect `initial_terrain_missing_samples`.
It lists up to eight affected viewers and eight missing positions per viewer.
The counts before play and the first publisher change follow packet reads on
the test client. A later receipt still counts towards full coverage.

The driver verifies the Dragonfly module and go.mod checksums for
[2259](https://github.com/df-mc/dragonfly/tree/0c07324ab0b81a36fd4db54c55d3ed72ebc403cb) or
[2225](https://github.com/df-mc/dragonfly/tree/0f9a3a5736267db60bf46e92d408f81be1de9a64) before building.
A temporary copy records times inside
[the Overworld tick](https://github.com/df-mc/dragonfly/blob/0c07324ab0b81a36fd4db54c55d3ed72ebc403cb/server/world/tick.go).
The upstream [MIT license](https://github.com/df-mc/dragonfly/blob/0c07324ab0b81a36fd4db54c55d3ed72ebc403cb/LICENSE)
is copied alongside the comparison binary. Sculith uses its own tick profiler.
The two engines divide network and simulation work differently. Compare the
tick completion rate together with movement delivery, input rate and maximum
gap. This test covers Bedrock movement only. Use the separate mixed series
for Java, plugins and command blocks.

A valid pair needs all 100 viewers to survive, see their designated peer
and receive all 797 initial chunk positions in the radius-16 disk. Minimum
input and matching rates must each reach 95%. `MOVEMENT_PAIR` shows
Dragonfly minus Sculith in milliseconds. Positive values favor Sculith.
Use `--require-lead` to fail unless every pair in a series of at least three
meets the Sculith 20 TPS and 50 ms budgets, has fewer milliseconds in all
three columns (worst rolling 100-tick P95, input P95, receipt-interval P95)
and has no more prediction corrections than Dragonfly. Equal values are ties.
`MOVEMENT_SERIES` never reports a lead for missing pairs or shorter series.

Sculith charges movement processed between ticks to the next tick's work
budget. The optional `movement` line precedes the corresponding `world`
line in the profile and gives the world, tick and additional nanoseconds.
The completion clock and tick count are unchanged. Dragonfly's instrumented
world tick excludes its independent network work. On both servers,
`body_worst_100_p95_ms` in `MOVEMENT_RESULT` reports the worst rolling
100-tick P95 for the tick body alone. Its worst window can differ from
the scored window. This diagnostic does not affect pass or lead decisions.
Use delivery measurements and total CPU usage to interpret the differences.

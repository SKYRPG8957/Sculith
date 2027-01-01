# Java 26.4.1 movement comparison

Run the full Sculith Vanilla pack and [Paper 26.4.1 build 94](https://papermc.io/downloads/paper)
on the same Linux host. Each server gets a clean, temporary world. The controller and client
connect only to IPv4 loopback. The load is 100 unmodified-protocol observers walking in one
chunk, with no arrows. The [mixed Bedrock/Java release check](../bedrock/README.md#repeat-a-candidate-run)
is separate.

Use a machine with at least two CPUs available to the process, Python 3.11+, Go 1.27.4,
a JDK 25, curl and taskset. Build Sculith from the revision under test, using its own
assets and vanilla pack. The build prepares the flat-world preset. From the repository root
run the following only if you accept the [Minecraft EULA](https://www.minecraft.net/eula).

```sh
cargo build --locked --release -p sculith
python3 -m unittest discover -s tests/interop -p test_paper_compare.py
(cd tests/interop/java_motion && go test main.go main_test.go)
work=$(mktemp -d)
python3 -u tests/interop/paper_compare.py target/release/sculith \
  --accept-minecraft-eula --cache "$work/downloads" --output "$work/run"
```

The controller verifies both server JAR downloads against pinned SHA-256 digests.
Keep the cache local. Use a fresh output path for each run. To check the harness
quickly, add `--players 4 --seconds 7 --rounds 1`. A single pair cannot establish a
repeatable result.

In GitHub Actions, run the Rust workflow manually and enable `compare_paper` only
if you accept the Minecraft EULA. Choose the Sculith build with `paper_source`.

* `release` (default) verifies the latest public release tag and rebuilds that commit.
* `candidate` builds the selected workflow commit with its native test plugin,
  using the same Cargo packages as the release check. The plugin stays unloaded
  during the movement comparison.

Both modes check the official game versions and run the observer from the workflow
commit. The job log includes the source revision, hashes, tick data and any failed
trials. Servers, worlds and plugins stay on the runner.

## Measurement

* Run three pairs of 60 seconds, reversing the order in the middle pair. Reserve
  disjoint CPU sets for the server and client processes. The first set receives
  the extra CPU when the number of CPUs is odd.
* Use an offline creative flat world with one dimension, a stone platform at Y=100,
  4-chunk view and simulation distances, and a compression threshold of 256 bytes.
  Disable natural spawning, the daylight and weather cycles, and update checking.
  Disable Paper's bundled spark profiler. Record the Java server's tick end events
  with the included TickTrace listener, which writes its buffer after shutdown.
* Confirm each client sees the other 99 players at their assigned positions and the
  surrounding 3×3 chunks. Wait for terrain traffic to settle before moving.
  Stagger 20 positions per second per player across each 50 ms interval. Each step
  identifies one position on the 1/4096-block network grid. Allow two seconds for
  final delivery after the timed window.
* Reject missing inputs, send delays of 50 ms or more, corrections, roster changes,
  unrecognized or reordered movements, and incomplete clocks. Every directed pair
  must have a movement interval and receive the exact final position. Intermediate
  positions can be coalesced. Compare the fraction of positions received
  (`coverage`), receipt gaps and delivery delay together. The observer counts the
  endpoint of each movement packet once. Percentiles use 0.25 ms upper bounds.
  Samples above 2 seconds are counted and a percentile in that range reports the maximum.
* Compute TPS from completed ticks and slide the 100-tick window one tick at a time.
  Sculith records shared-world work including between-tick movement. Paper reports
  server tick duration. The two clocks cover different code paths. A valid trial
  can fail the 20 TPS or 50 ms P95 goal. Neither clock measures graphics or FPS.

## Evidence

`settings.json` records source and binary hashes. Each trial retains the console,
client events, its verdict and, on success, the measured tick CSV. Use `--print-ticks`
to include the same rows as `JAVA_TICKS` batches in the log. CPU is process CPU
seconds per elapsed second during input, RSS is the maximum observed at the boundaries
and at 250 ms sampling intervals. Host CPU steal and throttling are separate diagnostics.

`JAVA_SUMMARY` identifies valid pairs. Incomplete pairs produce a nonzero exit code
and remain visible. A successful exit confirms that all requested pairs are usable.
Read `world.passed` in each `JAVA_TRIAL` for the tick goals.

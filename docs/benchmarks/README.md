# Sculith at 100 players

[한국어](../performance.ko.md) · [Test procedure](../release-checks.ko.md)

## Candidate checks in December 2026

Each run used 75 Bedrock and 25 Java protocol clients with up to 2,048 arrows. A trial had to reach 20 TPS and keep the worst rolling 100-tick P95 at or below 50 ms. Sustained trials had to pass both the full run and the 60-second hold.

### Bedrock 1.26.71 and Java 26.4.1

| Build and log | Both tick targets | Both sustained intervals | At least 20 TPS | P95 ≤ 50 ms | All checks |
| --- | ---: | ---: | ---: | ---: | ---: |
| [`125dc9bd3`](https://github.com/SKYRPG8957/Sculith/actions/runs/52304802362/job/161760481336) | 8/27 | 2/9 | 16/36 | 36/36 | 4/27 |
| [`2363a2688`](https://github.com/SKYRPG8957/Sculith/actions/runs/52349306979/job/161912682860) | 7/27 | 0/9 | 12/36 | 36/36 | 4/27 |
| [`cc8e4eab7`](https://github.com/SKYRPG8957/Sculith/actions/runs/52402021703/job/162092597418) | 7/27 | 1/9 | 10/36 | 35/36 | 0/27 |
| [`2af0ab0c3`](https://github.com/SKYRPG8957/Sculith/actions/runs/52425061115/job/162170390671) | 12/27 | 1/9 | 17/36 | 36/36 | 2/27 |
| [`f50fd5970`](https://github.com/SKYRPG8957/Sculith/actions/runs/52442293612/job/162228049373) | 13/27 | 4/9 | 20/36 | 36/36 | 9/27 |
| [`3444517b4`](https://github.com/SKYRPG8957/Sculith/actions/runs/52455725004/job/162272342043) | 9/27 | 1/9 | 15/36 | 36/36 | 6/27 |
| [`6ecf331c4`](https://github.com/SKYRPG8957/Sculith/actions/runs/52469698216/job/162318109595) | 10/27 | 1/9 | 17/36 | 36/36 | 2/27 |
| [`249ded2db`](https://github.com/SKYRPG8957/Sculith/actions/runs/52488186994/job/162379390485) | 9/27 | 3/9 | 16/36 | 36/36 | 7/27 |
| [`41c95252d`](https://github.com/SKYRPG8957/Sculith/actions/runs/52567735746/job/162651389824) | 10/27 | 1/9 | 17/36 | 36/36 | 3/27 |
| [`e18c32e42`](https://github.com/SKYRPG8957/Sculith/actions/runs/52586105518/job/162715372076) | 11/27 | 2/9 | 16/36 | 36/36 | 9/27 |
| [`575c8991b`](https://github.com/SKYRPG8957/Sculith/actions/runs/52709906307/job/163129309559) | 9/27 | 2/9 | 15/36 | 36/36 | 8/27 |
| [`369c193e4`](https://github.com/SKYRPG8957/Sculith/actions/runs/52727084529/job/163186975249) | 9/27 | 1/9 | 15/36 | 36/36 | 4/27 |
| [`24ec73b39`](https://github.com/SKYRPG8957/Sculith/actions/runs/52750053114/job/163264709047) | 5/27 | 0/9 | 11/36 | 36/36 | 1/27 |
| [`ee47f9a82`](https://github.com/SKYRPG8957/Sculith/actions/runs/52779642296/job/163364955832) | 11/27 | 3/9 | 17/36 | 36/36 | 9/27 |
| [`ab7d6d7a2`](https://github.com/SKYRPG8957/Sculith/actions/runs/52829565385/job/163535674474) | 9/27 | 2/9 | 16/36 | 36/36 | 6/27 |
| [`bd6e827d6`](https://github.com/SKYRPG8957/Sculith/actions/runs/52876284716/job/163693902981) | 13/27 | 1/9 | 20/36 | 36/36 | 6/27 |
| [`e39c5c057`](https://github.com/SKYRPG8957/Sculith/actions/runs/52906796450/job/163794537040) | 20/27 | 4/9 | 28/36 | 36/36 | 14/27 |

[`18d3ba94d`](https://github.com/SKYRPG8957/Sculith/actions/runs/52557046376/job/162614152855) did not reach the mixed test because the earlier Java check failed.

#### Release `e39c5c057`

[0.2.8](https://github.com/SKYRPG8957/Sculith/releases/tag/v0.2.8) met both tick targets in 20 of 27 trials.
Fourteen passed every check. The worst rolling 100-tick P95 was 20.05 ms.
The single tick that raised the arrow count from 1,024 to 2,048 exceeded 50 ms in 7 trials.
Eight intervals missed 20 TPS by 0.068–5.736 ms of elapsed time.
The mixed test on [`3007b62ec`](https://github.com/SKYRPG8957/Sculith/actions/runs/52903922702) was cancelled and is excluded.

| Profile | Both tick targets | All checks | Lowest TPS | Worst P95 ms | Peak spawn tick ms | Median CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 6/9 | 5/9 | 19.999480 | 20.05 | 61.18 | 0.650 | 299.5 |
| Full vanilla pack | 7/9 | 3/9 | 19.998087 | 16.85 | 68.13 | 0.655 | 315.8 |
| Base + Wasm RPG | 7/9 | 6/9 | 19.999902 | 16.64 | 55.45 | 0.661 | 384.7 |

Both servers met the tick targets in all three pairs with 100 Bedrock clients moving.
Sculith had lower input latency, CPU use and peak memory. Dragonfly had shorter ticks and
shorter intervals between movement updates. These are medians across the three pairs.
Client frame rates were not measured.

| Server | Worst rolling P95 ms | Input delivery P95 ms | Update interval P95 ms | CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sculith | 10.71 | 22.83 | 63.11 | 0.624 | 228.7 |
| Dragonfly | 2.35 | 45.20 | 55.09 | 0.901 | 293.8 |

#### Candidate `ee47f9a82`

The worst rolling 100-tick P95 was 22.00 ms. In 19 of 36 windows the time between the first and last completed ticks exceeded the 20 TPS budget by 0.125–2.444 ms. Those windows failed. The arrow spawn tick took over 50 ms in six of 27 trials. In the first full-pack burst, the longest gap between matching movement updates was 252.95 ms.

| Profile | Both tick targets | All checks | Lowest TPS | Worst P95 ms | Peak spawn tick ms | CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 3/9 | 3/9 | 19.999185 | 22.00 | 56.76 | 0.693 | 294.6 |
| Full vanilla pack | 6/9 | 4/9 | 19.999275 | 19.16 | 75.76 | 0.678 | 315.0 |
| Base + Wasm RPG | 2/9 | 2/9 | 19.999361 | 21.01 | 50.78 | 0.692 | 399.1 |

The same run compared 100 Bedrock clients moving on Sculith and Dragonfly in three pairs. Both servers met the tick targets in all three trials. Sculith delivered inputs sooner. Dragonfly recorded shorter tick times and intervals between updates at P95. These protocol clients cannot measure frame rate.

| Server | Tick P95 ms | Input delivery P95 ms | Receive interval P95 ms | CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sculith | 10.48 | 21.63 | 59.64 | 0.610 | 227.1 |
| Dragonfly | 7.46 | 45.73 | 55.04 | 0.863 | 298.5 |

The lowest TPS includes hold windows. Movement percentiles and CPU figures are medians across trials. Peak RSS is the maximum for the server process. Runner hardware can differ between builds.

#### Earlier candidate `369c193e4`

The next two tables cover `369c193e4`. The arrow spawn tick exceeded 50 ms in 9 of 27 trials. The longest interval between movement updates overlapped that tick in 26 trials. The longest gap with the full pack was 222.25 ms. The last column of the results above also requires passing the spawn and packet checks. We use unrounded TPS for each verdict. Runner hardware can vary across builds.

| Profile | Both tick targets | All checks | Lowest TPS | Worst P95 ms | Peak spawn tick ms | CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Base | 2/9 | 1/9 | 19.998711 | 20.01 | 81.57 | 0.697 | 299.1 |
| Full vanilla pack | 1/9 | 0/9 | 19.999066 | 19.88 | 70.51 | 0.689 | 309.6 |
| Base + Wasm RPG | 6/9 | 3/9 | 19.998781 | 21.10 | 66.54 | 0.699 | 385.7 |

CPU is the median of the mean core counts for each trial. RSS is the highest resident memory use across nine trials. The next table shows medians from three movement runs with 100 Bedrock clients. Client FPS remains unmeasured.

| Server | Both tick targets | Tick P95 ms | Movement latency P95 ms | Receipt gap P95 ms | CPU cores | Peak RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Sculith | 3/3 | 11.45 | 21.93 | 60.23 | 0.604 | 225.2 |
| Dragonfly | 2/3 | 1.82 | 49.74 | 55.34 | 0.965 | 292.1 |

### Earlier protocol combinations

| Build and runner log | Trials passing both targets | Sustained trials passing both intervals | Intervals at 20 TPS or above | Intervals within the P95 limit |
| --- | ---: | ---: | ---: | ---: |
| [`eb80dd0cb`](https://github.com/SKYRPG8957/Sculith/actions/runs/50780511931/job/156705438479) | 8/27 | 1/9 | 13/36 | 36/36 |
| [`a86ae8d4e`](https://github.com/SKYRPG8957/Sculith/actions/runs/50828741883/job/156870152593) | 9/27 | 0/9 | 15/36 | 36/36 |
| [`f4b158491`](https://github.com/SKYRPG8957/Sculith/actions/runs/51928346208/job/160551445651) | 12/27 | 1/9 | 20/36 | 36/36 |
| [`035cbb707`](https://github.com/SKYRPG8957/Sculith/actions/runs/51946053774/job/160607174421) | 12/27 | 0/9 | 17/36 | 36/36 |
| [`36fed7859`](https://github.com/SKYRPG8957/Sculith/actions/runs/52040062910/job/160906639034) | 13/27 | 3/9 | 20/36 | 36/36 |
| [`7aa258749`](https://github.com/SKYRPG8957/Sculith/actions/runs/52053704914/job/160950477129) | 11/27 | 3/9 | 17/36 | 36/36 |

All 27 runs of `36fed7859` produced valid samples. The highest rolling P95 was 23.05 ms.
16 intervals missed the 20 TPS budget by up to 3.663 ms. The lowest result was 19.99923 TPS,
which rounds to 20.0 on the in-game display. The arrow spawn tick took 55.84 ms at the median
and 95.57 ms at the maximum. It exceeded 50 ms in 16 runs. Five runs met both criteria in the
table and kept that single tick within 50 ms.

In three 100-player Bedrock movement runs, Sculith met 20 TPS three times and Dragonfly twice.
Median input-to-peer P95 was 21.72 ms for Sculith and 47.56 ms for Dragonfly. Median worst
rolling tick P95 was 12.84 ms and 1.84 ms respectively. The corresponding median P95 gaps
between received movements were 59.28 ms and 54.46 ms. These protocol clients did not measure frame rate.

The `035cbb707` run reached a worst rolling P95 of 23.93 ms. In 19 intervals the elapsed time
exceeded the 20 TPS budget by up to 11.670 ms. The spawn tick took over 50 ms in 24 of 27 trials
(median 68.36 ms, maximum 108.77 ms). The builds ran on separate runners.

In three Bedrock movement pairs on this candidate, median input-to-peer P95 was 22.57 ms for Sculith
and 48.63 ms for Dragonfly. Median worst rolling tick P95 was 15.69 ms and 4.59 ms respectively.
Median receipt-interval P95 was 58.99 ms and 55.53 ms. Sculith sustained 20 TPS in two runs and Dragonfly in three.

[0.2.5](https://github.com/SKYRPG8957/Sculith/releases/tag/v0.2.5) build `f4b158491` peaked at 27.66 ms for the worst rolling P95.
In 16 intervals the completion span exceeded the 20 TPS budget by up to 4.143 ms.
The spawn tick itself exceeded 50 ms in 22 of 27 trials. An individual stall can fall outside the rolling P95.

Across three valid 100-player Bedrock movement pairs, median input-to-peer P95 was 21.34 ms on Sculith and
49.61 ms on Dragonfly. Median worst rolling tick P95 was 11.28 ms and 3.73 ms respectively.
Median receipt-interval P95 was 58.93 ms and 55.20 ms. The results did not establish a repeatable lead.

The [`a86ae8d4e` candidate job](https://github.com/SKYRPG8957/Sculith/actions/runs/50828741883/job/156870152593) failed steps 11 and 15. The mixed load missed the repeated tick targets. In a separate Rust plugin tracking test with Java 777, Bedrock 2225 timed out while connecting (`dial: context deadline exceeded`). The 2259 test passed. The timeout cause remains unknown. These protocol clients cannot verify game rendering or FPS.

## Detailed results for `eb80dd0cb`

[Sculith 0.2.4](https://github.com/SKYRPG8957/Sculith/releases/tag/v0.2.4) · [Source](https://github.com/SKYRPG8957/Sculith/commit/eb80dd0cb285388114ca986cd0cf3750d932a985) · [Runner log](https://github.com/SKYRPG8957/Sculith/actions/runs/50780511931/job/156705438479)

The tables and CSV files below cover only `eb80dd0cb`. In 23 intervals, the server missed 20 TPS by up to 5.143 ms of elapsed time. The server and test clients ran on the same GitHub-hosted Ubuntu runner. These measurements do not establish a player limit.

## Mixed editions with 2,048 arrows

[Download the mixed trial data](mixed-100.csv)

75 Bedrock 1.26.70, 13 Java 26.3 and 12 Java 26.4 clients moved in one world. A command block spawned 1,024 more arrows alongside 1,024 already in the world. The test compared the arrow IDs received on both editions. View distance was 16 chunks and simulation distance was four.

| Configuration | Trials passing both targets | Highest rolling P95 | Median duration of the spawn tick |
| --- | ---: | ---: | ---: |
| Base engine | 2/9 | 26.76 ms | 82.90 ms |
| Full Sculith Vanilla pack | 3/9 | 23.83 ms | 70.49 ms |
| Base engine with [RPG Wasm](../../examples/sculith-rpg/) | 3/9 | 24.87 ms | 64.72 ms |

Each configuration ran six 60-second trials and three 112-second trials. All trials have a `play` row. The longer trials also have a `hold` row for the 60 seconds with all 2,048 arrows alive. Both rows must pass. The full pack loads its catalogue, but the test exercises only the gameplay above.

The spawn tick alone took more than 50 ms in 26 trials. A single long tick can disappear in a percentile, so the CSV includes the longest tick and the count above 50 ms. Among the 19 full intervals that missed 20 TPS, the excess elapsed time ranged from 0.358 to 3.853 ms.

### CPU and movement updates

| Configuration | Server cores | Bedrock client cores | Java reader cores | Trials with a gap over 250 ms |
| --- | ---: | ---: | ---: | ---: |
| Base engine | 0.769 | 0.735 | 0.559 | 5/9 |
| Full Sculith Vanilla | 0.763 | 0.727 | 0.552 | 3/9 |
| Base with RPG Wasm | 0.764 | 0.722 | 0.528 | 2/9 |

Each CPU entry is the median of nine full-trial means. A value of 1.0 represents one busy logical CPU. The Java column covers only the test client's packet reader threads. This runner log did not record server memory.

In 10 of 27 trials, at least one Bedrock observer waited more than 250 ms between updates from a moving peer. The longest gap was 301.9 ms. The CSV reports the longest gap per trial in `motion_gap_ms_play`. CPU and gap measurements appear only on the `play` rows.

## Bedrock movement

[Download all three pairs](bedrock-100.csv)

100 Bedrock 1.26.63 clients walked on each server's flat world for 66 seconds. The test scored the middle 60 seconds on loopback with NetherNet, view distance 16 and simulation distance six. Each client received all 797 initial chunk positions and tracked a designated peer. The order of the two servers alternated.

| Server | TPS | Worst rolling P95 | Input to peer receipt P95 | Interval between peer updates P95 |
| --- | ---: | ---: | ---: | ---: |
| Sculith | 20.000492 | 14.273 ms | 21.363 ms | 59.173 ms |
| [Dragonfly `0f9a3a573626`](https://github.com/df-mc/dragonfly/tree/0f9a3a5736267db60bf46e92d408f81be1de9a64) | 20.000300 | 4.789 ms | 38.283 ms | 56.277 ms |

Values are medians of the three runs. In all three pairs, Sculith had lower P95 latency from input to peer receipt. Dragonfly had lower P95 tick times and shorter P95 intervals between peer updates. The engines divide work between network and world threads differently. Neither server sent position corrections. Sculith did not meet the [criteria for a repeatable lead](../../tests/interop/bedrock/README.md#repeat-a-candidate-run).

## Memory reclamation on Linux

Linux builds linked against glibc use mimalloc with a default purge delay of zero. An explicit `MIMALLOC_PURGE_DELAY` overrides this setting. Run `MIMALLOC_PURGE_DELAY=1000 ./sculith` to compare the previous one-second delay. Keep the build, world copies and workload fixed and record peak RSS, CPU usage and worst rolling 100-tick P95 together. The setting has no effect on Windows.

## Reproduce and audit

Each mixed interval records the first and last tick in `MIXED_RESULT.timing`.
The `first_body_ns` and `last_body_ns` maps give the time spent in each phase.
Newer logs also break down the `other` entry in `first_other_ns` and
`last_other_ns`. These values cover player setup, entity setup, velocity
updates, time around tracking including block entity collection, and the end
of the tick. They already count toward the tick duration.

1. Check out the linked revision and follow the [candidate procedure](../../tests/interop/bedrock/README.md#repeat-a-candidate-run). Match the Java client set in the run log. Use `--java-protocol 779` for the 26.4.1 table and `--java-protocol 777 778` for the older two-version run. The [CI workflow](../../.github/workflows/rust.yml) records the build commands.
2. Compare `MIXED_INPUT`, `MIXED_RESULT` and `MOVEMENT_RESULT` in the runner log to the CSV files. Each row records the commit. The mixed data also include the hash of the tick trace.
3. Compute TPS as `(ticks - 1) × 1,000,000,000 / elapsed_ns`. Results up to `9fe5ccb` count a positive `delta_ns` as a miss, even if the display rounds to 20.0. That happens whenever the last tick takes longer than the first. Later results miss 20 TPS when the last tick starts 5 ms or more behind schedule (`schedule_slip_ns`) or when a whole tick is missing. The `whole_ticks_over_budget` diagnostic counts full 50 ms periods of excess time. A longer final tick and a change in tick start times can both contribute to the overrun. Check the completed count and both endpoints before attributing a delay to a missed tick.
4. For each consecutive window of 100 ticks, sort the processing durations and take the 95th value. Move the window by one tick. The highest value across all windows must be at most 50 ms. The CSV records this result in `p95_ms`. Recomputing it requires the original tick trace or a fresh run.

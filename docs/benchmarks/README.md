# Sculith at 100 players

[Tested revision `4d249660a`](https://github.com/SKYRPG8957/Sculith/commit/4d249660a0e603931e1dc493a98a934d6a2168c0) · [Runner log](https://github.com/SKYRPG8957/Sculith/actions/runs/50653026048/job/156298649104) · [한국어](../performance.ko.md)

On 20 December 2026, **7 of 27 mixed-edition trials met both tick targets**. All 36 measured intervals passed the processing-time target. The other 20 trials fell short of 20 TPS in at least one interval. The server and test clients ran on the same GitHub-hosted Ubuntu runner. These measurements do not establish a player limit or measure game FPS.

## Mixed editions with 2,048 arrows

[Download the mixed trial data](mixed-100.csv)

75 Bedrock 1.26.70, 13 Java 26.3 and 12 Java 26.4 clients moved in one world. A command block spawned 1,024 more arrows alongside 1,024 already in the world. The test compared the arrow IDs received on both editions. View distance was 16 chunks and simulation distance was four.

| Configuration | Trials passing both targets | Highest rolling P95 | Median duration of the spawn tick |
| --- | ---: | ---: | ---: |
| Base engine | 2/9 | 21.30 ms | 49.26 ms |
| Full Sculith Vanilla pack | 2/9 | 17.32 ms | 55.42 ms |
| Base engine with [RPG Wasm](../../examples/sculith-rpg/) | 3/9 | 19.81 ms | 52.40 ms |

Each configuration ran six 60-second trials and three 112-second trials. All trials have a `play` row. The longer trials also have a `hold` row for the 60 seconds with all 2,048 arrows alive. Both rows must pass. The full pack loads its catalogue, but the test exercises only the gameplay above.

The spawn tick alone took more than 50 ms in 16 trials. A single long tick can disappear in a percentile, so the CSV includes the longest tick and the count above 50 ms. Among the 18 full intervals that missed 20 TPS, the excess elapsed time ranged from 0.08 to 7.45 ms.

## Bedrock movement

[Download all three pairs](bedrock-100.csv)

100 Bedrock 1.26.63 clients walked on each server's flat world for 66 seconds. The test scored the middle 60 seconds on loopback with NetherNet, view distance 16 and simulation distance six. Each client received all 797 initial chunk positions and tracked a designated peer. The order of the two servers alternated.

| Server | TPS | Worst rolling P95 | Input to peer receipt P95 | Interval between peer updates P95 |
| --- | ---: | ---: | ---: | ---: |
| Sculith | 20.000301 | 10.834 ms | 20.850 ms | 58.614 ms |
| [Dragonfly `0f9a3a573626`](https://github.com/df-mc/dragonfly/tree/0f9a3a5736267db60bf46e92d408f81be1de9a64) | 19.999804 | 1.453 ms | 48.228 ms | 54.535 ms |

Values are medians of the three runs. In every pair, motion reached the other client sooner on Sculith. Dragonfly spent less time in the measured world tick and had shorter intervals between position updates. The engines divide work between network and world threads differently. Neither server sent position corrections. Sculith did not meet the [criteria for a repeatable lead](../../tests/interop/bedrock/README.md#repeat-a-candidate-run).

## Reproduce and audit

1. Check out the linked revision and follow the [candidate procedure](../../tests/interop/bedrock/README.md#repeat-a-candidate-run). Use both Java protocols, `777 778`. The [CI workflow](../../.github/workflows/rust.yml) records the build commands.
2. Compare `MIXED_INPUT`, `MIXED_RESULT` and `MOVEMENT_RESULT` in the runner log to the CSV files. Each row records the commit. The mixed data also include the hash of the tick trace.
3. Compute TPS as `(ticks - 1) × 1,000,000,000 / elapsed_ns`. A positive `delta_ns` means the interval missed 20 TPS, even if the display rounds to 20.0.
4. For each consecutive window of 100 ticks, sort the processing durations and take the 95th value. Move the window by one tick. The highest value across all windows must be at most 50 ms. The CSV records this result in `p95_ms`. Recomputing it requires the original tick trace or a fresh run.

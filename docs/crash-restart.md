# Isolated crash and restart smoke

This POSIX test exercises a forced process exit **after** the server confirms an
explicit save. It never connects to a live server. Use only a trusted, local
test build and a prepared, stopped, disposable flat fixture.

```sh
root=$(mktemp -d)
python3 tests/interop/prepare_flat.py target/release/sculith "$root/fixture"
python3 tests/interop/crash_restart.py --server target/release/sculith \
  --fixture "$root/fixture/world" --fixture-stopped --output "$root/trial"
```

The driver copies the fixture into a fresh staging directory and rejects
links and special files. It only writes to the staged copy, starts a copied
binary with networking disabled, changes one previously clear probe position,
waits for the block check and successful `save-all flush`, and kills that
process with SIGKILL. It then starts the same staged save again and verifies
the block through a server command before asking for a clean stop. If the
default probe at `0 -60 0` is not suitable for the fixture, select a different
test position using `--position X Y Z`.

The raw logs and `report.json` contain evidence from the trial. Failed trials
are not counted as a pass; their logs and copied save are retained. The test
reports any journal replay revisions the server logged but does not require
one to pass. It does not test killing during a save, all entity or player
data, plugin data, or protection against a machine-wide power failure.

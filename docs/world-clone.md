# Offline copy-on-write world clone

Use a stopped, cleanly saved Sculith world as input and a **new** directory as
output. On Linux with Python 3.12+ and a filesystem supporting the
`FICLONE` operation between the source and output, this forks each regular
file as a filesystem reflink. The two files have different inodes and the
filesystem keeps future writes separate. It never uses hard links.

```sh
python3 tools/world_clone.py --server-stopped /srv/sculith/world /srv/sandbox/branch-world
```

Strict mode is the default: it fails if any file cannot be reflinked and does
not publish the staged clone. To opt into byte copying where a filesystem or
Python installation does not support reflinks, add `--allow-full-copy`.
I/O errors still fail. JSON output shows how many files actually used each
method, plus logical bytes; logical bytes do not measure on-disk use.

The tool shares the [Linux storage lease](world-snapshot.md) with updated
Sculith builds and refuses a pending engine checkpoint. Cleanly stop the
original even when the lease is available, because older builds and unrelated
tools can ignore it. A clone is not a hot or engine-level copy-on-write
simulation, nor an authenticated archive. Keep both directories under
trusted parents and don't substitute a clone for a separate backup:
reflinked files ordinarily share a physical storage device. Data outside the
input save, including separate plugin state/configuration, is not cloned.

For a local correctness test, point `SCULITH_REFLINK_TEST_PARENT` at a
scratch directory on a reflink-capable filesystem before running
`python3 -m unittest discover -s tools -p test_world_clone.py`.
The actual reflink test explicitly skips if that filesystem lacks support.

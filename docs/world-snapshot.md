# Offline world snapshot

Run the tool with Python 3.11 or newer. Stop Sculith cleanly first and
wait for the process to exit. The tool does not freeze a live world or
detect every concurrent write; don't start the server or edit either
tree while taking or restoring a snapshot.

On Linux, updated Sculith and the snapshot tool take the same exclusive
storage lease. Creation fails if the running server owns the lease, and
server startup fails while a snapshot is copying. Always stop the server
cleanly and wait for the process to exit: the lease does not establish
that an older build or unrelated program has stopped or that a crash was
recovered. Use a local filesystem with working `flock` support and do not
delete or replace `.sculith-storage.lock`. The tool creates this reserved
file in the source save if necessary and excludes it from the snapshot.
Other operating systems still rely on the explicit offline requirement.
`save-off` and `save-all flush` are not a freeze for hot filesystem copies.

```sh
python3 tools/world_snapshot.py create --server-stopped /srv/sculith/world /srv/backups/world-2026-12-15
python3 tools/world_snapshot.py verify /srv/backups/world-2026-12-15
python3 tools/world_snapshot.py restore /srv/backups/world-2026-12-15 /srv/restore/world
```

Use a trusted, existing parent directory for each new destination.
Create and restore never intentionally replace an existing path.
They stage and verify data before publishing the directory. Restore
writes a separate save so an operator can test it before switching worlds.
The tool copies the save tree, including dimensions and any cache files
stored beneath it, and keeps regular file modification timestamps when the
filesystem supports that precision. Before publication, it rechecks the recorded identities, sizes and timestamps
of source files and directories without re-reading all the file contents. That
can catch edits to entries visited earlier, but does not make this an online
backup. The SHA-256 manifest catches data
corruption, missing files and unexpected entries. It does not authenticate
the snapshot's author. Symbolic links, junctions and special files are rejected.
Archives are complete copies: budget space for the full save on the
destination disk. If the process is killed during staging, inspect the
parent for a leftover `.sculith-snapshot-*` directory or sibling
`.<destination>.sculith-snapshot.lock` file before rerunning.

Server configuration, plugin data/journals stored outside this save tree,
and other worlds need separate offline backups. Permissions, ownership and
filesystem ACLs are not preserved. This tool does not publish releases,
work with a running server, or replace a production world.

## Incremental version against a full base

After taking a full snapshot with the command above, keep it immutable and
take later versions with the incremental tool:

```sh
python3 tools/world_snapshot_delta.py create --server-stopped /srv/sculith/world /srv/backups/world-2026-12-15 /srv/backups/world-2026-12-16
python3 tools/world_snapshot_delta.py verify /srv/backups/world-2026-12-15 /srv/backups/world-2026-12-16
python3 tools/world_snapshot_delta.py restore /srv/backups/world-2026-12-15 /srv/backups/world-2026-12-16 /srv/restore/world-2026-12-16
```

Only added and changed file bytes are stored in the incremental directory.
The manifest records the complete target tree, including deletions, empty
directories and modification times. The tool reads and hashes full inventories
while validating or taking a version; reduced backup size does not imply a
proportional reduction in read I/O. Each delta requires the original full
base by exact manifest SHA-256; it cannot depend on another delta. Keep the
full base until its last dependent version is safely retired. Capture rechecks
the base manifest, base data and the stopped save immediately before publishing;
a detected change discards the pending delta. Restoration
checks both inventories and every written file before publishing a separate
complete save; it does not use shared hard links or modify the base.
An outstanding `.sculith-world-checkpoint` must be recovered on a disposable
copy before using this incremental workflow. This is still an offline
operation, not an engine-wide online backup.

# Offline world snapshot

Run the tool with Python 3.11 or newer. Stop Sculith cleanly first and
wait for the process to exit. The tool does not freeze a live world or
detect every concurrent write; don't start the server or edit either
tree while taking or restoring a snapshot.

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
filesystem supports that precision. The SHA-256 manifest catches data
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

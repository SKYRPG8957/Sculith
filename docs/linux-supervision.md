# Linux supervision with systemd

An optional [service unit](../tools/ops/sculith.service) runs a verified release
as a dedicated `sculith` account, with executable files in `/opt/sculith` and
persistent settings, packs, plugins and saves in `/var/lib/sculith`.
It does not download binaries or enable remote management. Install and start it
only after checking the account, executable provenance, game listener
configuration, and the permissions of a disposable copy of a world.

- Abnormal process exits restart after 10 seconds, with at most three starts
  in 120 seconds. A clean stop does not trigger a restart. After the limit,
  inspect the logs and the world with the server stopped; do not repeatedly
  reset the failure counter without understanding the cause.
- A controlled stop sends SIGINT to Sculith's shutdown handler and allows up
  to 180 seconds. Increase this timeout for saves proven to need longer.
  The timeout is not a guarantee that a stopped or overloaded server
  has finished saving. An in-process tick stall is not a process exit.
- Stage changes and practice restoring a verified backup into a new storage
  directory first. The unit does not replace a world, change versions,
  or assert crash consistency. It should not run alongside another
  server instance using the same storage directory.
- Check the proposed unit without starting it:
  `systemd-analyze verify tools/ops/sculith.service`. Runtime rehearsal on
  a staging machine is still required.

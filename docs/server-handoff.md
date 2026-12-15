# Optional handoff between Sculith servers

Each instance still owns its own world and persistent player data. Use an
operator-configured handoff to reconnect a Java or Bedrock client to a
separate destination without manually typing its address.

In the source server's `sculith.toml`:

```toml
[networking.handoff.lobby]
host = "example.org"
java_port = 25565
bedrock_port = 19132
```

The ports above are also the defaults. The host must be reachable **from the
client** on the appropriate port. Set `accepts_transfers = true` on the Java
destination if it was disabled. Restart the source after changing its
configuration. A player with `sculith:command.shard` (op level 3 by default)
can then run `/shard lobby`. The command only moves the player invoking it.
With no directory entries configured, there are no valid destinations.
The destination still applies its own authentication and allowlist.

The command requests a reconnect; it cannot confirm that the client
joined the destination. It does not copy inventories, chunk or plugin state,
coordinate ownership, or synchronize world ticks. Do not configure separate
instances to write to the same save directory.

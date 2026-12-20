# Optional handoff between Sculith servers

Each instance still owns its own world and persistent player data. Use an
operator-configured handoff to reconnect a Java or Bedrock client to a
separate destination without manually typing its address.

Stop the source server and add a destination to its `server.properties`.
Replace `example.org` with a host that both clients can reach.

```properties
engine.networking.handoff.lobby.host="example.org"
engine.networking.handoff.lobby.java_port=25565
engine.networking.handoff.lobby.bedrock_port=19132
```

The ports above are the defaults. If the destination has disabled Java
transfers, set `engine.accepts_transfers=true` in its `server.properties`
and restart it. Run `./sculith --check` or `.\sculith.exe --check` in the source
server directory before starting it again.

A player with `sculith:command.shard` (OP level 3 by default)
can then run `/shard lobby`. The command only moves the player invoking it.
With no directory entries configured, there are no valid destinations.
The destination still applies its own authentication and allowlist.

The command requests a reconnect. Check the destination's log to confirm
that the player joined. The transfer does not copy inventories, chunk or plugin state,
coordinate ownership, or synchronize world ticks. Do not configure separate
instances to write to the same save directory.

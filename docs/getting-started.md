# Start your first Sculith server

[한국어](getting-started.ko.md) · [Compatibility](compatibility.md) · [Updates and recovery](distribution.md)

[Sculith Windows x64](https://github.com/SKYRPG8957/Sculith/releases/latest) accepts **Bedrock 1.26.70 and 1.26.63** and **Java 26.4 and 26.3**. Start in an empty folder with a new world or a copy of an existing one. Check the [compatibility matrix](compatibility.md) for gameplay limitations.

Both Bedrock versions use the same port. The startup log shows `Bedrock 1.26.70 (protocol 2259)`. Sculith accepts Java 26.4 and 26.3 on the same Java port. For Java 26.4 on Alpha 5, see [proxy setup](java-version-compatibility.md).

## 1. Download and extract

1. Open [Windows releases](https://github.com/SKYRPG8957/Sculith/releases/latest) and expand **Assets**.
2. Download `sculith-windows-x64-*.zip` and its matching `.zip.sha256` file. The **Source code** links are for building from source.
3. Open PowerShell in the folder containing the downloaded ZIP and check its SHA-256 hash. Compare the full hash with the matching `.sha256` file.

   ```powershell
   Get-FileHash -Algorithm SHA256 -Path 'sculith-windows-x64-*.zip'
   ```

4. Extract the whole ZIP into a new writable server folder. In File Explorer, open that folder, type `powershell` in the address bar, and press Enter. The terminal should open where `sculith.exe` is located. The prebuilt package does not require a Rust toolchain.

## 2. Enable the editions you want to test

Create the settings file without starting the server:

```powershell
.\sculith.exe --init-server-properties
notepad .\server.properties
```

Bedrock connections are enabled by default. **Java connections are disabled by default.** To use Java or test crossplay, change the existing line to:

```properties
java-enabled=true
```

Save the file. Keep the default authentication settings for ordinary play. Configuration changes take effect after restarting the server.

Check the effective settings, then start the server:

```powershell
.\sculith.exe --check
.\sculith.exe
```

For crossplay, the check should show both Bedrock and Java enabled. The fresh defaults use Bedrock port **19132** and Java port **25565**. A successful check validates the configuration; the following connection test checks whether you can actually join.

Wait for `Server is now running` in the console and keep the window open. If a published update is offered, you can press Enter to start the installed version or follow the [update guide](distribution.md).

With Bedrock enabled, startup requires both TCP signaling and UDP transport. For Windows errors 10013 or 10048, check whether another process or a Windows reservation holds either port. By default, choose a `server-port` available for both protocols. If you use `server-udp-ports`, check the **local** UDP port in that mapping. For a Java-only server, set `java-enabled=true` and `bedrock-enabled=false`.

## 3. Join the server

For the first crossplay test, keep the server PC and the other device on the same local network. On Windows, `ipconfig` shows the server PC's IPv4 address for the active network adapter.

| Client | Address to enter |
| --- | --- |
| Java 26.4 or 26.3 on the server PC | Multiplayer → Direct Connection → `127.0.0.1:25565` |
| Java 26.4 or 26.3 on another device | The server PC's local IPv4 address followed by `:25565` |
| Bedrock 1.26.70 or 1.26.63 on another device with Add Server available | The server PC's local IPv4 address; port `19132` |

For example, if the server PC is `192.168.1.20`, another Java client uses `192.168.1.20:25565`. A Bedrock client uses address `192.168.1.20` and port `19132`. Replace that example address with your own. If you changed either port, use the configured value.

`0.0.0.0` in the server output is a listening address, not an address to enter in Minecraft. If a firewall prompt appears, allow the server on the local network you are using. Bedrock uses the same port for **TCP and UDP** by default. Java uses **TCP**. Internet hosting needs separate network configuration after this local test works.

Use normal startup for other devices. `--offline` is a same-PC test mode: it binds to loopback and disables authentication and LAN discovery. It does not enable a disabled Java listener.

To keep your inventory and position when switching editions, see [Link a Bedrock and Java save](player-links.md).

### Bedrock behind a router

If the public IP works but a domain stalls before spawn, check the UDP address the server advertises. Bedrock starts the join over TCP and uses UDP for the game connection. Remote players cannot reach a private address behind your router.

For a public address of `play.example.org:29132` and a server listening on port `19132`, point the DNS A record at one public IPv4 address. Disable ordinary HTTP proxying. Forward **both TCP and UDP 29132** to the server PC on **TCP and UDP 19132**, allow them through the firewall, then edit `server.properties` and restart.

```properties
server-port=19132
server-public-ip=play.example.org
server-udp-ports=29132:19132
```

Replace the example name with your domain. Players enter that name and port `29132`. Omit `server-udp-ports` when both sides use the same port as `server-port`. Keep `server-ip` set to a local interface or `0.0.0.0`.

- Set `server-public-ip` to a public IPv4 address. Sculith also accepts a DNS name. If the name resolves to a private address on the server, enter the public IPv4 directly. Remove the old `engine.networking.bedrock.nethernet.external_ip` override when using this setting.
- `server-udp-ports` accepts one mapping in the form `port` or `public:local`. Port ranges are unsupported. If you keep the BDS 1.26.63 `host:public:local` syntax, leave `server-public-ip` empty.
- Sculith refreshes the configured hostname every 60 seconds. With no usable IPv4 address or multiple distinct IPv4 addresses, new direct joins pause until a retry succeeds. Retries run every 15 seconds. Existing sessions keep their routes.
- Verify the setting with `--check`, then join from another network. If only local players fail with the public address, check whether your router supports NAT loopback.

### Diagnose a Bedrock disconnect

Stop the server, set `nethernet-diagnostics=true` in `server.properties`, restart and reproduce the problem.
Read `logs/nethernet.log` in the server folder. Each attempt has a `session` number and a time in milliseconds since diagnostics started.

| Last event | What to check |
| --- | --- |
| No new `offer` | Check DNS and the TCP port. Refreshing the server list alone does not start a session. |
| `public_dns_unavailable` | Verify that the server resolves `server-public-ip` to one IPv4 address. |
| `answer_ready` followed by ICE failure | Check the UDP destination, firewall and port forwarding. |
| `channel_open kind=Reliable` | One reliable channel is enough. Look for `accepted` and `network_settings`. |
| `login_accepted` or `player_registered` | The server records `spawn_queued` after queuing the first terrain and the spawn packet. If this takes a long time, check chunk preparation and the outgoing queue. |
| `spawn_queued` | The client confirms world loading with `client_initialized`. If `timeout reason=idle` comes first, record the time between events in this session and the game version. |

`timeout reason=idle` records the time since the last incoming batch (`idle_ms`) and the
outgoing queue size (`queued_bytes`). Before the first spawn, check whether `ready_columns`
reached five. `pending_columns` counts columns still being dispatched. `terrain=unavailable`
means the server could not sample the terrain queue at disconnect.

Share only the relevant session lines. The diagnostics omit addresses, names, credentials and packet contents.
Keep the regular server log and `nethernet-key.der` private. Restarting or reaching 4 MiB rotates the log to
`logs/nethernet.previous.log`. Only the previous file is kept. A `dropped` count indicates missed log lines.
Set the option back to `false` and restart when finished.

## Try a short play test

Run `/tps true` in game to display your world's TPS and the server's tick time (MSPT) on the action bar. Use `/tps false` to hide it. Use `/tps detail` to check for slow ticks in the current world. You can [grant access through a role](roles.md) without giving the player OP. If the screen stutters, record the client's frame rate too.

1. Find each other and confirm movement is visible in both clients.
2. Move more than 16 blocks away from the initial spawn before testing building; fresh settings protect that spawn area. Break and replace a dirt block, and check the change in the other edition.
3. Collect an item, disconnect and reconnect, and check that player's position and inventory.
4. Type `stop` in the **server console** and wait for it to exit. Start `.\sculith.exe` again and check the world and each player's saved state.

These checks help report the behavior you observed. They do not establish full vanilla compatibility or production readiness.

## Tell us what happened

[Share your first-run result](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml), including a successful installation or the step where you got stuck. English and Korean feedback are welcome.

Get the exact server revision with:

```powershell
.\sculith.exe --build-revision
```

Include the Minecraft client version, Windows version, relevant console output, and whether you used the new world without plugins. For a reproducible gameplay bug, use the [bug report form](https://github.com/SKYRPG8957/Sculith/issues/new?template=bug_report.yml).

| Where you get stuck | First thing to check |
| --- | --- |
| The executable exits immediately | Start it from PowerShell in the extracted folder so you can read the error. Run `--check` and keep the output. |
| Java cannot join | Check `java-enabled=true`, the Java version, and the configured address/port. Restart after editing settings. |
| Another device cannot join | Use the server PC's actual local IPv4 address, normal startup, the same network, and the appropriate firewall rule. |
| Blocks do not change near spawn | Move beyond the default 16-block spawn protection radius and repeat the test. |
| The client reports an incompatible version | Compare its exact version with the [compatibility guide](compatibility.md). |

## Next steps

See the [server handbook](README.md) for backup, update and recovery steps. To enable more entities, items or trading on a compatible build, follow the [Sculith Vanilla guide](../packs/sculith-vanilla/README.md). Download `sculith-vanilla.scpack` from the same release as the server. See [shared resource packs](resources.md) for texture and animation settings.

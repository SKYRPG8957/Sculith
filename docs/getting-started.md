# Start your first Sculith server

[한국어](getting-started.ko.md) · [Compatibility](compatibility.md) · [Updates and recovery](distribution.md)

This guide uses the Windows x64 test release with **Bedrock 1.26.63** and **Java 26.3**. Sculith is currently an alpha: start in a new folder with a new world. Check the [compatibility matrix](compatibility.md) for partial gameplay and other limitations.

**Newer clients** require a few changes. Windows Alpha 4 predates Bedrock 1.26.70 support. A build that logs `Bedrock 1.26.70 (protocol 2259)` on startup accepts both 1.26.70 and 1.26.63. For Java 26.4, set up [Velocity and ViaVersion 5.13.0](java-version-compatibility.md) and start Sculith without `--offline` to enable forwarding.

## 1. Download and extract

1. Open [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases). Choose the Windows alpha you want to test and expand **Assets**.
2. Download `sculith-windows-x64-<revision>.zip` and its matching `.zip.sha256` file. The separate **Source code** downloads are for building the project yourself; use the Windows package for this guide.
3. Open PowerShell in the folder containing the downloaded ZIP and check its SHA-256 hash. Replace the filename below with the file you downloaded, and compare the full hash with the matching `.sha256` file.

   ```powershell
   Get-FileHash -Algorithm SHA256 -LiteralPath 'sculith-windows-x64-<revision>.zip'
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

## 3. Join the server

For the first crossplay test, keep the server PC and the other device on the same local network. On Windows, `ipconfig` shows the server PC's IPv4 address for the active network adapter.

| Client | Address to enter |
| --- | --- |
| Java 26.3 on the server PC | Multiplayer → Direct Connection → `127.0.0.1:25565` |
| Java 26.3 on another device | The server PC's local IPv4 address followed by `:25565` |
| Bedrock 1.26.63 on another device with Add Server available | The server PC's local IPv4 address; port `19132` |

For example, if the server PC is `192.168.1.20`, another Java client uses `192.168.1.20:25565`. A Bedrock client uses address `192.168.1.20` and port `19132`. Replace that example address with your own. If you changed either port, use the configured value.

`0.0.0.0` in the server output is a listening address, not an address to enter in Minecraft. If a firewall prompt appears, allow the server on the local network you are using. Bedrock uses its configured port for **TCP and UDP**; Java uses **TCP**. Internet hosting needs separate network configuration after this local test works.

Use normal startup for other devices. `--offline` is a same-PC test mode: it binds to loopback and disables authentication and LAN discovery. It does not enable a disabled Java listener.

To keep your inventory and position when switching editions, see [Link a Bedrock and Java save](player-links.md).

## Try a short play test

Run `/tps true` in game to display your world's TPS and the server's tick time (MSPT) on the action bar. Use `/tps false` to hide it. If the screen stutters, record the client's frame rate too.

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

See the [server handbook](README.md) for backup, update and recovery steps. To enable more entities, items or trading on a compatible build, follow the [Sculith Vanilla guide](../packs/sculith-vanilla/README.md). Windows Alpha 4 predates this feature.

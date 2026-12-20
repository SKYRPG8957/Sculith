# Sculith server handbook

[Start on Windows](getting-started.md) · [한국어 시작 가이드](getting-started.ko.md) · [Version support](compatibility.md)

## Choose a server setup

Use one Sculith installation for either setup. An existing installation keeps its server directory, worlds and plugin configuration.

| Goal | Start here |
| --- | --- |
| Build a custom server | Run the base engine and add [plugins](../examples/README.md) for commands, forms and game rules. |
| Choose mobs, items and trading | Install [Sculith Vanilla](../packs/sculith-vanilla/README.md) and select modules in `server.properties`. |
| Share or encrypt resource packs | [Java ZIP, Bedrock encryption and player animations](resources.md) · [한국어](resources.ko.md) |

## Install and connect

1. Check [which editions can join](compatibility.md). Older Windows packages have their own version limits.
2. [Install the Windows package](distribution.md#windows-x64) or [build from source](../README.md#build-from-source).
3. Set the listeners in `server.properties`. Run `sculith.exe --check` on Windows or `./sculith --check` on Linux.
4. Follow [the Java proxy guide](java-version-compatibility.md) if a client needs protocol translation. Test from a client before opening the server to other players.

## Operate the server

| Task | Guide |
| --- | --- |
| Update or roll back | [Back up the stopped server and verify the new package](distribution.md#updates) |
| Delegate monitoring or building at spawn | [Server roles](roles.md) · [한국어](roles.md#한국어) |
| Test a world backup before switching | [Offline snapshot, verification and restore](world-snapshot.md) |
| Add a world or import a Bedrock save | [World configuration and storage](worlds.md) |
| Share one save across editions | [Link Bedrock and Java profiles, keep the originals and recover a save](player-links.md) |
| Enable or remove optional gameplay | [Pack installation and rollback](../packs/sculith-vanilla/README.md) |
| Investigate terrain gaps | [Terrain diagnostics](compatibility.md#terrain-diagnostics) |
| Measure server ticks | [Tick diagnostics](compatibility.md#tick-diagnostics) |
| Review 100-player tests | [Results, failed trials and reproduction steps](benchmarks/README.md) · [한국어](performance.ko.md) |
| Verify a release candidate | [Cross-edition test procedure (한국어)](release-checks.ko.md) |

Use `tps` in the console, or `/tps true` and `/tps false` in game to toggle the action bar. Record client FPS in the game app separately. When reporting a problem, include `/sculith`, edition, client version, enabled packs and the shortest reproduction you have.

## Develop

Start with the [repository layout](../CONTRIBUTING.md#repository-layout), [plugin examples](../examples/README.md), [한국어 플러그인 가이드](plugins.ko.md) and [packet and inventory events](packets.md). Review [the licensing notices](../UPSTREAM.md) before distributing a modified server.

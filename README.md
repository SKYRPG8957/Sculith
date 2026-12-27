<div align="center">

<img src="docs/assets/sculith-logo.gif" alt="Sculith Logo" width="200" />

# Sculith

**Bedrock-first Minecraft server software written in Rust, with native Java Edition crossplay.**

[![CI](https://img.shields.io/github/actions/workflow/status/SKYRPG8957/Sculith/rust.yml?branch=main&style=flat-square&label=CI)](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml)
[![Bedrock](https://img.shields.io/badge/Bedrock-1.26.71_(v2259)-2ea44f?style=flat-square)](docs/compatibility.md)
[![Java](https://img.shields.io/badge/Java-26.4.1%20%7C%2026.4%20%7C%2026.3-orange?style=flat-square)](docs/compatibility.md)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-dea584?style=flat-square&logo=rust&logoColor=white)](rust-toolchain.toml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](LICENSE)
[![Plugin SDK](https://img.shields.io/badge/Plugin_SDK-MIT_%2F_Apache--2.0-lightgrey?style=flat-square)](UPSTREAM.md)

[Quick start](#quick-start) · [Vanilla pack](packs/sculith-vanilla/README.md) · [Documentation](docs/README.md) · [Contributing](#contributing)

**[Windows x64](https://github.com/SKYRPG8957/Sculith/releases/latest) · [Getting started](docs/getting-started.md) · [한국어 시작 가이드](docs/getting-started.ko.md) · [Share your first run](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)**

</div>

---

Players on **Bedrock 1.26.71, 1.26.70 and 1.26.63** can share a world with players on **Java 26.4.1, 26.4 and 26.3**. Each edition uses one port. See [compatible clients and gameplay limits](docs/compatibility.md) or [older Java versions](docs/java-version-compatibility.md).

The base engine runs on its own. Add [Rust or Wasm plugins](examples/README.md) in `plugins/` for custom commands, forms and packet hooks. To enable more mobs, items or trading, install [Sculith Vanilla](packs/sculith-vanilla/README.md) as `packs/sculith-vanilla.scpack`. Both can run together.

## Features

- Bedrock and Java share blocks, entities, combat rules and server-side inventory logic. Each profile has its own save.
- Independent world clocks and region scheduling handle eligible work in parallel. Active worlds share terrain workers.
- [Shared resources](docs/resources.md) support Bedrock pack encryption and Java ZIPs. The optional [Companion](companion/README.md) plays converted player animations on Java. [한국어 리소스팩 안내](docs/resources.ko.md)
- [World storage](docs/worlds.md) supports Anvil, Linear and Pump, with import tools for Bedrock LevelDB and `.mcworld` files.

## Quick Start

### Windows Package

Already running Sculith? Follow the [backup and update guide](docs/distribution.md#updates).

1. For a new server, choose a release that supports your game version. Download the Windows x64 `.zip` and matching `.zip.sha256` under [release **Assets**](https://github.com/SKYRPG8957/Sculith/releases/latest).
2. [Verify the checksum](docs/getting-started.md#1-download-and-extract), extract the ZIP into an empty writable folder and double-click `sculith.exe`. If prompted, press Enter to keep your version or type `Y` and press Enter to update the executable. The server creates `server.properties` and the world on first start.
3. To enable Java crossplay, run `stop` in the console, wait for the server to exit, set `java-enabled=true` in `server.properties` and reopen `sculith.exe`.
4. Join with a supported game version. Use port `19132` for Bedrock and `localhost:25565` for Java on the server PC. For another device, use the server PC's local network address.

Follow the [English guide](docs/getting-started.md) or [한국어 시작 가이드](docs/getting-started.ko.md) for connection tests and troubleshooting.

### Build from Source

Requires the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`, workspace MSRV `1.97`).

```sh
git clone https://github.com/SKYRPG8957/Sculith.git
cd Sculith
cargo build --release --locked -p sculith
```

Copy `target/release/sculith` (Linux) or `target/release/sculith.exe` (Windows) into a separate writable server folder. Open a terminal in that folder and start the server.

```sh
./sculith
```

On Windows from PowerShell, run `.\sculith.exe`. Keep this server folder for its settings, worlds, and plugins.

## Configuration

Sculith creates `server.properties` on first launch for listener, world, and administration settings. Add advanced options in the same file as dotted `engine.*` keys.

| Setting / Command | Purpose |
| --- | --- |
| **Bedrock listener** | `server-port` listens on TCP and UDP by default. For [domains behind NAT](docs/getting-started.md#bedrock-behind-a-router), set `server-public-ip` and, for port translation, `server-udp-ports`. |
| **Java listener** | Enable crossplay with `java-enabled=true` and `java-port` (defaults to TCP `25565`). |
| **Dry-run inspection** | Run `--check` from the server folder to inspect configured listeners, world settings, player links and Vanilla modules without binding ports or opening the world. |
| **Build revision** | Run `--version` for the version and `--build-revision` for the full commit ID. In game, `/sculith` shows the version and short ID. |
| **Server TPS** | Run `tps` in the console for TPS and MSPT. With [permission](docs/roles.md), use `/tps true` or `/tps false` in game. Use `/tps detail` to see the worst P95 across recent 100-tick windows. |
| **Server roles** | [Delegate monitoring and spawn building](docs/roles.md) without granting OP. Run `--list-permissions` to see default access. |
| **World recovery** | [Create and verify a snapshot](docs/world-snapshot.md) with the server stopped. Restore to a separate folder for testing. |
| **Server list icon** | Place a 64×64 `server-icon.png` in the server directory for Java multiplayer lists. |
| **Console & shutdown** | Type `stop` in the console and wait for the save to finish. |

## Documentation

The [server handbook](docs/README.md) covers installation, configuration, packs, updates, recovery and diagnostics.

On 21 December 2026 (UTC), **9 of 27** mixed-edition 100-player trials met both tick targets on [candidate `a86ae8d4e`](https://github.com/SKYRPG8957/Sculith/actions/runs/50828741883/job/156870152593). All nine sustained trials missed at least one target. A separate Bedrock 2225 tracking check timed out while connecting. See [results for both tested builds](docs/benchmarks/README.md) or [한국어 결과](docs/performance.ko.md). These tests do not establish a player limit or measure game FPS.

## Project Structure

| Directory | Contents |
| --- | --- |
| [crates](crates/) | Server, simulation, storage, codecs and plugin SDK |
| [packs](packs/README.md) | Optional gameplay packs for an existing installation |
| [examples](examples/README.md) | Plugin and resource pack projects |
| [companion](companion/) | Optional client companion |
| [tools](tools/) and [tests/interop](tests/interop/) | Code generation, packaging and cross-edition tests |

See the [crate guide](CONTRIBUTING.md#repository-layout) for module ownership and test entry points.

## Contributing

- Try the [first-run checks](docs/getting-started.md#try-a-short-play-test) and [share the result](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml), including successful runs. No coding is needed.
- Read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md) before opening pull requests.
- Report bugs or feature requests on [GitHub Issues](https://github.com/SKYRPG8957/Sculith/issues).
- Please do **not** open public issues for security vulnerabilities — follow our [Security Policy](SECURITY.md) instead.

## License & Attribution

Sculith is licensed under the **GNU General Public License v3.0** ([LICENSE](LICENSE)). Commercial hosting and distribution are permitted under GPL-3.0; distributed modified binaries must provide corresponding source code.

Plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) are separately licensed under **MIT OR Apache-2.0**. See [UPSTREAM.md](UPSTREAM.md) for upstream attributions and third-party notices.

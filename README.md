<div align="center">

<img src="docs/assets/sculith-logo.gif" alt="Sculith Logo" width="200" />

# Sculith

**Bedrock-first Minecraft server software written in Rust, with native Java Edition crossplay.**

[![CI](https://img.shields.io/github/actions/workflow/status/SKYRPG8957/Sculith/rust.yml?branch=main&style=flat-square&label=CI)](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml)
[![Bedrock](https://img.shields.io/badge/Bedrock-1.26.70_(v2259)-2ea44f?style=flat-square)](docs/compatibility.md)
[![Java](https://img.shields.io/badge/Java-26.3-orange?style=flat-square)](docs/compatibility.md)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-dea584?style=flat-square&logo=rust&logoColor=white)](rust-toolchain.toml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](LICENSE)
[![Plugin SDK](https://img.shields.io/badge/Plugin_SDK-MIT_%2F_Apache--2.0-lightgrey?style=flat-square)](UPSTREAM.md)

[Quick start](#quick-start) · [Vanilla pack](packs/sculith-vanilla/README.md) · [Documentation](docs/README.md) · [Contributing](#contributing)

**[Download Windows alpha](https://github.com/SKYRPG8957/Sculith/releases) · [Getting started](docs/getting-started.md) · [한국어 시작 가이드](docs/getting-started.ko.md) · [Share your first run](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)**

</div>

---

Sculith runs Bedrock and Java players in one world. Server authors can build on the Rust engine with native plugins, Wasm components and shared resource packs. Install [Sculith Vanilla](packs/sculith-vanilla/README.md) on the same server to add optional survival rules. The first pack covers snowball knockback and three mob immunities.

| Build | Direct Bedrock | Direct Java | Optional gameplay |
| --- | --- | --- | --- |
| Windows Alpha 4 | 1.26.63 | 26.3 | Predates Sculith Vanilla |
| This source tree | 1.26.70 and 1.26.63 | 26.3 | [Sculith Vanilla](packs/sculith-vanilla/README.md) |

Java 26.4 clients can connect through [Velocity and ViaVersion](docs/java-version-compatibility.md). See [compatibility](docs/compatibility.md) for the available gameplay, client versions and remaining limitations.

## Features

- Bedrock and Java share blocks, entities, combat rules and server-side inventory logic. Each profile has its own save.
- Independent world clocks and region scheduling handle eligible work in parallel. Active worlds share terrain workers.
- [Rust and Wasm plugins](examples/README.md) can add commands, forms and packet hooks. [Shared resources](docs/resources.md) supply textures, fonts, sounds and models to both editions.
- [World storage](docs/worlds.md) supports Anvil, Linear and Pump, with import tools for Bedrock LevelDB and `.mcworld` files.

## Quick Start

### Windows Package

1. Download the Windows x64 `.zip` archive and its matching `.zip.sha256` checksum from [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases). Choose the server package under **Assets**.
2. Verify the checksum, extract the ZIP into an empty folder and double-click `sculith.exe`. On first start Sculith creates `server.properties` and the world. If a newer version is available at startup, enter `Y` to update or press Enter to keep your version.
3. To enable Java crossplay, run `stop` in the console, wait for the server to exit, set `java-enabled=true` in `server.properties` and reopen `sculith.exe`.
4. Join with a supported game version. Use port `19132` for Bedrock and `localhost:25565` for Java on the server PC. For another device, use the server PC's local network address.

The **[English first-run guide](docs/getting-started.md)** and **[한국어 시작 가이드](docs/getting-started.ko.md)** walk through verification, connecting each edition, and a short play test. Tell us what worked or where you got stuck using the **[first-run form](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)**. Korean and English reports are welcome.

See [Installation and Updates](docs/distribution.md) for updater prompts, headless startup, and rollback instructions.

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
| **Bedrock listener** | Configured via `server-name` and `server-port` (NetherNet over TCP/UDP). |
| **Java listener** | Enable crossplay with `java-enabled=true` and `java-port` (defaults to TCP `25565`). |
| **Dry-run inspection** | Run `--check` to print active listeners and world settings without mutating world state. |
| **Build revision** | Run `--build-revision` (CLI) or `/sculith` (in-game) to inspect the exact server version and commit. |
| **Server TPS** | Run `tps` in the console for TPS and MSPT metrics, or `/tps true` / `/tps false` for operators. |
| **Server list icon** | Place a 64×64 `server-icon.png` in the server directory for Java multiplayer lists. |
| **Console & shutdown** | Type `stop` in the console and wait for the save to finish. |

## Documentation

The [server handbook](docs/README.md) covers installation, configuration, packs, updates, recovery and diagnostics. Start with the [Windows guide](docs/getting-started.md) or [한국어 시작 가이드](docs/getting-started.ko.md).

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

<div align="center">

<img src="docs/assets/sculith-logo.gif" alt="Sculith Logo" width="200" />

# Sculith

**Bedrock-first Minecraft server software written in Rust, with native Java Edition crossplay.**

[![CI](https://img.shields.io/github/actions/workflow/status/SKYRPG8957/Sculith/rust.yml?branch=main&style=flat-square&label=CI)](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml)
[![Bedrock](https://img.shields.io/badge/Bedrock-1.26.63_(v2225)-2ea44f?style=flat-square)](docs/compatibility.md)
[![Java](https://img.shields.io/badge/Java-26.3-orange?style=flat-square)](docs/compatibility.md)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-dea584?style=flat-square&logo=rust&logoColor=white)](rust-toolchain.toml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue?style=flat-square)](LICENSE)
[![Plugin SDK](https://img.shields.io/badge/Plugin_SDK-MIT_%2F_Apache--2.0-lightgrey?style=flat-square)](UPSTREAM.md)

[Features](#features) · [Quick Start](#quick-start) · [Configuration](#configuration) · [Project Structure](#project-structure) · [Documentation](#documentation) · [Contributing](#contributing)

**[Download Windows alpha](https://github.com/SKYRPG8957/Sculith/releases) · [Getting started](docs/getting-started.md) · [한국어 시작 가이드](docs/getting-started.ko.md) · [Share your first run](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)**

</div>

---

Sculith is a custom Minecraft server engine built around a single **Bedrock-first simulation** shared by **Bedrock Edition `1.26.63` (protocol `2225`)** and **unmodified Java Edition `26.3`** clients. Designed for multiplayer reliability and extensibility, it pairs region-aware execution with native Rust and sandboxed WebAssembly plugins plus cross-edition shared resource packs—no client mods required.

**Current Windows releases are alpha builds.** Start with a fresh test world and check the [compatibility matrix](docs/compatibility.md) for supported features and limitations. Sculith builds on [Pumpkin and other attributed projects](UPSTREAM.md).

## Features

| Area | Details |
| --- | --- |
| **Bedrock-First Shared Simulation** | One authoritative world, entity set, inventory state, and game-rule model for Bedrock `1.26.63` and vanilla Java `26.3` clients ([earlier Java versions](docs/java-version-compatibility.md) supported via Velocity + ViaVersion/ViaBackwards). |
| **Region-Aware Rust Architecture** | Synchronous world and region tick execution backed by Tokio async I/O and Rayon parallel chunk generation and lighting. |
| **Native Rust & Wasm Plugins** | Extend commands, forms, sounds, static models, and typed/raw packet pipelines via native Rust (`cdylib`) or sandboxed `wasm32-wasip2` components. |
| **Shared Cross-Edition Resources** | Author one Bedrock resource pack with an explicit mapping to automatically project textures, fonts, sounds, forms, and static models to vanilla Java clients. |
| **Flexible Worlds & Storage** | Supports **Anvil**, **Linear**, and **Pump** storage formats, plus direct import of Bedrock LevelDB worlds and `.mcworld` archives. |
| **Clean Plugin-Driven Core** | Server-specific RPG systems, kits, and welcome flows live in external plugins and [`examples/`](examples/README.md) rather than hardcoded core defaults. |

## Quick Start

### Windows Package

1. Download the Windows x64 `.zip` archive and its matching `.zip.sha256` checksum from [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases). Use the release **Assets**, not the source-code archives.
2. Verify the checksum and extract the ZIP into an empty server folder. Open PowerShell in that folder and run `.\sculith.exe --init-server-properties`.
3. For Java crossplay, open `server.properties`, change `java-enabled=false` to `java-enabled=true`, and save it. Bedrock is enabled by default; Java must be enabled explicitly.
4. Run `.\sculith.exe --check` to inspect the settings, then `.\sculith.exe` to start the server.
5. Join with a supported game version. The default Bedrock port is `19132`; the default Java address on the server PC is `localhost:25565`. For another device, use the server PC's local network address.

The **[English first-run guide](docs/getting-started.md)** and **[한국어 시작 가이드](docs/getting-started.ko.md)** walk through verification, connecting each edition, and a short play test. Tell us what worked or where you got stuck using the **[first-run form](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml)**. Korean and English reports are welcome.

See [Installation and Updates](docs/distribution.md) for updater prompts, headless startup, and rollback instructions.

### Build from Source

Requires the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml) (`1.100.0`; workspace MSRV `1.97`):

```sh
git clone https://github.com/SKYRPG8957/Sculith.git
cd Sculith
cargo build --release --locked -p sculith
```

Copy `target/release/sculith` (Linux) or `target/release/sculith.exe` (Windows) into a separate writable server folder. Open a terminal in that folder and start the server:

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
| **Console & shutdown** | Interactive console with command autocomplete; type `stop` to shut down cleanly. |

## Project Structure

| Path | Responsibility |
| --- | --- |
| [`crates/sculith`](crates/sculith) | Server executable, CLI flags, `server.properties` loader, and Windows self-updater |
| [`crates/sculith-core`](crates/sculith-core) | Shared Bedrock-first simulation, commands, networking, entities, and plugin runtime glue |
| [`crates/sculith-world`](crates/sculith-world) | Region chunk engine, lighting, Anvil / Linear / Pump storage, and Bedrock LevelDB import |
| [`crates/sculith-protocol`](crates/sculith-protocol) | Bedrock (`2225`) and Java (`777`) wire codecs and packet definitions |
| `crates/sculith-plugin-*` | Dual-licensed plugin SDK (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) and runtime |
| `crates/sculith-wasm-host*` | Versioned WebAssembly component host implementations |
| [`tools/`](tools) | Data codegen (`sculith-codegen`), fuzzer, tester, and Windows packaging/updater scripts |
| [`examples/`](examples/README.md) | Example native plugins and cross-edition resource packs |
| [`companion/`](companion) | Optional Java 26.3 Fabric companion mod sources |
| [`tests/interop`](tests/interop) | Cross-edition protocol probes, interop tests, and test plugins |

## Documentation

| Document | Description |
| --- | --- |
| [Getting Started](docs/getting-started.md) / [한국어 시작 가이드](docs/getting-started.ko.md) | First Windows install, enabling Java, joining, and reporting the result |
| [Compatibility Matrix](docs/compatibility.md) | Supported Bedrock/Java protocol versions, shared features, and coverage |
| [Java Version Compatibility](docs/java-version-compatibility.md) | Connecting earlier Java versions via Velocity, ViaVersion, and ViaBackwards |
| [Worlds & Storage](docs/worlds.md) | World generators, Anvil/Linear/Pump formats, and `.mcworld` / LevelDB import |
| [Shared Resources & UI](docs/resources.md) | Cross-edition resource packs, custom sounds, shared forms, and static models |
| [Packet & Inventory Events](docs/packets.md) | Native and Wasm packet interception, inventory pipelines, and protocol hooks |
| [Installation and Updates](docs/distribution.md) | Windows ZIP verification, direct launcher updates, backups, and rollbacks |
| [Examples Index](examples/README.md) | Overview of `sculith-rpg`, `bedrock-intro`, `bedrock-guild`, and `distant-terrain` |

## Contributing

- Try the [first-run checks](docs/getting-started.md#try-a-short-play-test) and [share the result](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml), including successful runs. No coding is needed.
- Read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md) before opening pull requests.
- Report bugs or feature requests on [GitHub Issues](https://github.com/SKYRPG8957/Sculith/issues).
- Please do **not** open public issues for security vulnerabilities — follow our [Security Policy](SECURITY.md) instead.

## License & Attribution

Sculith is licensed under the **GNU General Public License v3.0** ([LICENSE](LICENSE)). Commercial hosting and distribution are permitted under GPL-3.0; distributed modified binaries must provide corresponding source code.

Plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) are separately licensed under **MIT OR Apache-2.0**. See [UPSTREAM.md](UPSTREAM.md) for upstream attributions and third-party notices.

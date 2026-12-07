<div align="center">

# Sculith

**High-performance Minecraft: Bedrock Edition server software written in Rust, with native Java Edition crossplay**

[![CI](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml/badge.svg)](https://github.com/SKYRPG8957/Sculith/actions/workflows/rust.yml)
[![Bedrock](https://img.shields.io/badge/Bedrock-1.26.63_(v2225)-2ea44f)](docs/compatibility.md)
[![Java](https://img.shields.io/badge/Java-26.3-orange)](docs/compatibility.md)
[![Rust](https://img.shields.io/badge/Rust-1.97%2B-dea584?logo=rust&logoColor=white)](rust-toolchain.toml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue)](LICENSE)

</div>

## Overview

Sculith is a customizable Rust Minecraft server built around a single **Bedrock-first simulation** shared by Bedrock Edition and unmodified Java Edition clients. It is designed for custom multiplayer servers with region-aware parallel execution, Rust native and WebAssembly plugins, and shared cross-edition resources without requiring client mods.

## Key Features

- **Bedrock-first shared simulation**: One authoritative world, entity, inventory, and game-rule state shared between Bedrock (`1.26.63`, protocol `2225`) and unmodified Java (`26.3`) clients.
- **Performance-focused Rust architecture**: Synchronous tick execution backed by Tokio async I/O, Rayon parallel chunk generation/lighting, and region-aware execution.
- **Native Rust & Wasm plugins**: Extend gameplay, commands, forms, sounds, models, and raw/typed packet pipelines using either native Rust plugins or sandboxed WebAssembly (`wasm32-wasip2`) components.
- **Shared cross-edition resources**: Author one Bedrock resource pack with an explicit mapping to automatically project textures, fonts, sounds, forms, and static models to vanilla Java clients.
- **Flexible world storage & Bedrock import**: Supports Anvil, Linear, and Pump storage formats plus importing Bedrock LevelDB worlds and `.mcworld` archives.

## Quick Start

### Run a Windows Package

Download the Windows x64 ZIP and its matching `.zip.sha256` file. Verify the ZIP, extract it into a server directory, and double-click `sculith.exe`. When an update is offered on startup, you can install it from that prompt. [GitHub Releases](https://github.com/SKYRPG8957/Sculith/releases) · [Installation and updates](docs/distribution.md)

### Build from Source

Install the toolchain pinned by `rust-toolchain.toml`.

```sh
git clone https://github.com/SKYRPG8957/Sculith.git
cd Sculith
cargo build --release --locked -p sculith
```

### Run the Server

Start `sculith.exe` from the Windows server directory. From a Linux source checkout, run the release build with the following command.

```sh
./target/release/sculith
```

Sculith creates `server.properties` on first launch. The file contains the Bedrock and Java listeners, world settings, and administration options. Add advanced options as `engine.*` properties in the same file.

- **Bedrock listener**: Configured via `server-name` and `server-port` (NetherNet over TCP/UDP).
- **Java listener**: Enable with `java-enabled=true` on `java-port` (defaults to TCP `25565`).
- Pass `--check` to the executable to print the active listeners and world settings.
- **Server TPS**: Use `tps` to see the current world's completed simulation ticks per second and the server's processing time per tick. Operators can toggle the display with `/tps true` and `/tps false`.
- **Server icon**: Place a 64×64 `server-icon.png` in the server directory for the Java server list.
- **Shutdown**: Type `stop` in the interactive console (with command autocomplete).

## Documentation

| Document | Description |
| --- | --- |
| [Compatibility Matrix](docs/compatibility.md) | Supported Bedrock/Java protocol versions, shared features, and current coverage |
| [Worlds & Storage](docs/worlds.md) | World generators, Anvil/Linear/Pump formats, and Bedrock `.mcworld` / LevelDB import |
| [Shared Resources & UI](docs/resources.md) | Cross-edition resource packs, custom sounds, shared forms, and static models |
| [Packet & Inventory Events](docs/packets.md) | Native and Wasm packet interception, inventory pipelines, and protocol hooks |
| [Installation and Updates](docs/distribution.md) | Windows packages, configuration, backup, and binary replacement |
| [Examples](examples/) | Reference plugins and packs (`sculith-rpg`, `bedrock-guild`, `bedrock-intro`, `distant-terrain`) |

## Contributing

Contributions, bug reports, and feature discussions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) before submitting changes.

## License

Sculith is licensed under the **GNU General Public License v3.0** ([LICENSE](LICENSE)). Commercial hosting and distribution are permitted under GPL-3.0; distributed modified binaries must provide corresponding source code.

Plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) remain permissively licensed under **MIT OR Apache-2.0**. See [UPSTREAM.md](UPSTREAM.md) for upstream attribution and third-party notices.

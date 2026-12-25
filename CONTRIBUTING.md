# Contributing to Sculith

Thank you for your interest in contributing to Sculith. This guide covers how to build, test, and submit changes cleanly.

## Try Sculith and Share Feedback

You can help without writing code. Follow the [English first-run guide](docs/getting-started.md) or [한국어 시작 가이드](docs/getting-started.ko.md), then use the [first-run form](https://github.com/SKYRPG8957/Sculith/issues/new?template=first_run.yml) to tell us whether installation and joining worked. Successful runs, unclear instructions, and the exact point where you stopped are all useful. Korean and English reports are welcome.

For a reproducible gameplay problem after setup, use the [bug report form](https://github.com/SKYRPG8957/Sculith/issues/new?template=bug_report.yml). Include the server revision and affected game version. Remove private information from console output or screenshots before sharing them.

## Project Direction

- **Bedrock-first shared rules**: Bedrock Edition defines baseline gameplay rules while unmodified Java clients share the same world and state.
- **Custom server focus**: Prioritize reliability, extensibility (Rust native and Wasm plugins), shared cross-edition systems, and performance over full vanilla parity.
- **Keep core clean**: Keep server-specific RPG mechanics, kits, and custom content in plugins or `examples/`, not hardcoded into the core engine.

## Getting Started

1. Install the Rust toolchain specified in `rust-toolchain.toml`.
2. Build and run checks locally:

```sh
cargo fmt --all --check
cargo clippy --locked -p sculith-core -p sculith-protocol -p sculith-world --all-targets -- -D warnings
cargo test --locked -p sculith-protocol -p sculith-core --lib
```

## Repository Layout

| Path | Responsibility |
| --- | --- |
| `crates/sculith` | Server executable and command-line entry points |
| `crates/sculith-core` and `crates/sculith-world` | Shared gameplay, world execution, and storage |
| `crates/sculith-protocol` | Java and Bedrock packet formats and codec tests |
| `crates/sculith-plugin-api` and `crates/sculith-plugin-wit` | Public plugin APIs and Wasm interfaces |
| `crates/sculith-wasm-host*` | Versioned Wasm host implementations |
| `tools/sculith-codegen` and `tools/windows` | Data generators and Windows packaging |
| [`packs`](packs/README.md) | Installable gameplay rules, loaded separately from server and SDK code |
| `examples` and `tests/interop` | Example plugins, protocol clients, and cross-edition fixtures |

The separate API and runtime modules make it possible to test plugin-facing changes without moving server implementation into the SDK. Paper separates the same responsibilities and includes a test plugin alongside its server modules. [Paper module layout](https://github.com/PaperMC/Paper/blob/d03ab77e914d61aa060b81646b40ac4221391ba9/settings.gradle.kts#L32-L42)

### Gameplay changes

Keep protocol negotiation, scheduling and persistence in the engine. Put optional survival rules and content definitions in [packs](packs/README.md). Use the existing datapack manager for data that can be reloaded. Keep server-specific plugin projects under [examples](examples/README.md).

For a pack change, check a fresh server, enable the pack, test both editions, restart, and disable it. Verify the default behavior returns. Include a migration and removal strategy before persisting new block or item identifiers.

## Adapting Existing Implementations

Identify the feature and the Java and Bedrock behavior it needs. Find the relevant upstream implementation, record its repository, commit, and file, and verify its license. Record reused code and its notices in [UPSTREAM.md](UPSTREAM.md). Land a working implementation with a focused regression fixture, then measure the affected path and simplify or optimize it as needed. Purpur records the version of its Paper dependency in the repository. [Purpur upstream pin](https://github.com/PurpurMC/Purpur/blob/86a804a61427a8a194a52971a4bdcf78f908450a/gradle.properties#L3-L6)

## Code Standards

- **Formatting & Lints**: Code must pass `cargo fmt --all --check` and strict workspace Clippy rules (`-D warnings`). `unwrap()`, `expect()`, `panic!()`, `todo!()`, and `println!()` are denied in workspace lints; handle errors explicitly and log with `tracing`.
- **Async / Threading**: Game simulation runs synchronously on world/region ticks. Keep disk/network I/O on Tokio and heavy CPU work on Rayon. Never hold synchronous mutexes or `ShardMap` guards across `.await`.
- **Native Plugins**: A native plugin links its own copy of the engine, with its own copy of every `static` and thread-local. Wrap process-wide state that plugins can reach in a `HostStatic` and list it in the [native loader](crates/sculith-core/src/plugin/loader/native.rs). Do not share values that rely on statics themselves, such as `ArcSwap`, `DashMap` and the `AtomicCell` of `crossbeam`. Use `ArcCell`, `ShardMap` and `AtomicCell` from `sculith-util` instead. The library of a native plugin stays in memory after the plugin is unloaded, because the server can still hold objects, callbacks and `'static` references from it.
- **Generated Data**: Never hand-edit files under `crates/sculith-data/src/generated/`. Update `tools/sculith-codegen` and regenerate with `cargo run --locked -p sculith-codegen`.
- **License Separation**: The server is GPL-3.0, while plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) are dual-licensed `MIT OR Apache-2.0`. Do not move GPL server code into permissive SDK crates.

## Testing

- Add focused regression tests for protocol codecs, wire framing, NBT round-trips, scheduling/ordering edge cases, and bug fixes.
- Verify that a regression test fails before your fix and passes afterward.
- When verifying Bedrock behavior, cross-check against Dragonfly, Allay, Endstone, LeviLamina, or official Bedrock Dedicated Server (BDS).

## Commit Messages

Use [Conventional Commits](https://www.conventionalcommits.org/) with a scope and concise subject line:

- `fix(bedrock): correct status effect IDs for 1.21+ effects`
- `feat(world): support Bedrock LevelDB entity import`
- `perf(network): avoid per-tick allocation in actor metadata sync`

## Submitting Changes

- Keep commits focused on one bug fix or feature.
- Describe what changed, why, and how it was verified in your issue or pull request.
- Report bugs and feature requests at [GitHub Issues](https://github.com/SKYRPG8957/Sculith/issues).

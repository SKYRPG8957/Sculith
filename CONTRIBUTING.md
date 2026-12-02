# Contributing to Sculith

Thank you for your interest in contributing to Sculith. This guide covers how to build, test, and submit changes cleanly.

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

## Code Standards

- **Formatting & Lints**: Code must pass `cargo fmt --all --check` and strict workspace Clippy rules (`-D warnings`). `unwrap()`, `expect()`, `panic!()`, `todo!()`, and `println!()` are denied in workspace lints; handle errors explicitly and log with `tracing`.
- **Async / Threading**: Game simulation runs synchronously on world/region ticks. Keep disk/network I/O on Tokio and heavy CPU work on Rayon. Never hold synchronous mutexes or `DashMap` guards across `.await`.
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

# Engineering Guidelines

Canonical repository: `SKYRPG8957/Sculith` (upstream attribution in [UPSTREAM.md](UPSTREAM.md)).

## Architecture & Scope

- **Bedrock-first shared simulation**: One authoritative world, entity, inventory, and rule model shared by Bedrock `1.26.71` and `1.26.70` (protocol `2259`), Bedrock `1.26.63` (protocol `2225`), and unmodified Java `26.4.1`, `26.4` and `26.3` clients.
- **Custom server engine**: Target reliable multiplayer mechanics, region-aware concurrency, Rust native / Wasm plugins, and cross-edition shared resources. Keep server-specific kits, welcome messages, and RPG content in plugins rather than core engine defaults.
- **Selective modernization**: Improve engine modules incrementally for clearer design, lower overhead, and Bedrock-first behavior, without breaking existing features (console autocomplete, server config, world saves, plugins).

## Repository & Release Rules

- Develop on `main`. Announce source pushes before pushing.
- Do not open pull requests or publish releases, preview tags, container images, or cloud credentials unless explicitly requested.
- Preserve GPL-3.0 notices, `LICENSE`, `UPSTREAM.md`, and the separate `MIT OR Apache-2.0` licensing of plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`).

## Code Quality

- Follow workspace Clippy lints (`-D warnings`). Never use `unwrap`, `expect`, `panic!`, `todo!`, or `println!`; log via `tracing`.
- Keep Tokio workers non-blocking; move heavy CPU work to Rayon and never hold sync locks or `ShardMap` guards across `.await`.
- Bound all allocations and lengths when parsing network or disk input.
- Update `tools/sculith-codegen` and regenerate rather than hand-editing `crates/sculith-data/src/generated/`.
- Comment non-obvious invariants, protocol quirks, or ordering constraints; avoid narrating code.
- Use Conventional Commits with a scope (`fix(bedrock): ...`, `perf(world): ...`), subject line only, with no tool trailers.

## Verification

- Cross-check ambiguous Bedrock protocol or gameplay behavior against Dragonfly, Allay, Endstone, LeviLamina, and official BDS.
- Benchmark performance changes comparatively against active Bedrock server software listed on Bedrock Wiki (https://wiki.bedrock.dev/servers/server-software), including official BDS, Dragonfly, Allay, PowerNukkitX, Cloudburst, Endstone, LeviLamina, Chorus, and PumpkinMC.
- Write focused regression tests that fail without the fix and verify real wire bytes or state transitions.
- Check formatting (`cargo fmt --all --check`), lints (`cargo clippy ... -D warnings`), and affected test suites (via CI or target build environment).
- Test world changes only on copies of worlds; fail before writing on unsupported formats.

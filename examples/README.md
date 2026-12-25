# Examples

For a command or join dialog shared by both editions, start with a Rust plugin compiled to a Wasm component. [한국어 플러그인 가이드](../docs/plugins.ko.md)

| Example | What it shows | Entry point |
| --- | --- | --- |
| [`sculith-rpg`](sculith-rpg/src/lib.rs) | Rust/Wasm command, permission, experience event and player data. | `/rpg`, `/rpg heal` |
| [`bedrock-intro`](bedrock-intro/plugin/src/lib.rs) | Rust/Wasm join dialog with custom font glyphs and click actions. | `/sculithintro` |
| [`bedrock-guild`](bedrock-guild) | Guild quest UI with a Bedrock server form and a Java resource pack driven by one plugin (`/guild`). | [README.ko.md](bedrock-guild/README.ko.md) |
| [`distant-terrain`](distant-terrain) | Shared resource pack plus model mapping for Bedrock distant terrain rendering. | [README.ko.md](distant-terrain/README.ko.md) |
| [`typescript-wasm`](typescript-wasm) | Typed WIT guest and a private player-join greeting. | [Build and test](typescript-wasm/README.md) |
| [`python-welcome`](python-welcome) | Componentized WIT guest with standalone smoke testing. | [Build and test](python-welcome/README.md) |

## Install a Wasm plugin

From the repository root, using the toolchain pinned in [rust-toolchain.toml](../rust-toolchain.toml), run the following commands.

```sh
rustup target add wasm32-wasip2
cargo build --locked --release --target wasm32-wasip2 --manifest-path examples/sculith-rpg/Cargo.toml
```

With the server stopped, copy `examples/sculith-rpg/target/wasm32-wasip2/release/sculith_rpg.wasm` to `plugins/sculith-rpg.wasm` under the server directory. Start the server, review any requested permissions, and run `/rpg` in game. A player with the default `sculith-rpg:play` permission can see their status. The example uses player data, so try it on a test world first.

For the join dialog use `examples/bedrock-intro/plugin/Cargo.toml` and copy `sculith_intro.wasm` from that project's target directory. If you set `CARGO_TARGET_DIR`, look under that directory instead. Supply matching [font assets and mappings](../docs/resources.md#explicit-mappings) for the custom glyphs. Each Rust example has its own lockfile. The SDK's `register_plugin!` exports a Wasm entry point.

## Native Rust plugins

Native plugins run with the server process's privileges. Build trusted code with the server's exact Rust toolchain, target, dependencies and revision. See the [native loader](../crates/sculith-core/src/plugin/loader/native.rs) and the [connection test fixture](../tests/interop/connections/src/lib.rs) for the version, metadata and entry point exports. Keep the fixture on a test server. It changes gameplay to check event handlers.

Stop the server before you replace a native plugin file. The library can stay in memory after `plugin unload`. `plugin load` then runs the old code again, and overwriting the file in place can crash the server.

The plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) are
licensed `MIT OR Apache-2.0`, separately from the GPL-3.0 server.

## Shared action-bar HUD

For plugin features that need to share a player's action bar, use
`sculith_plugin_utils::hud::ActionBarHud`. Keep one instance per connected
player, update sources whenever their text changes, and call `render` once
after the relevant tick callbacks. The same call uses Sculith's Java and
Bedrock action-bar packets, with no client mod, extra resource pack, or WIT
interface change.

```rust,ignore
use std::num::NonZeroU64;
use sculith_plugin_api::Player;
use sculith_plugin_utils::hud::{ActionBarHud, HudError};

const STATUS: u32 = 1;
const ALERT: u32 = 2;

fn new_player_hud() -> ActionBarHud {
    ActionBarHud::new(NonZeroU64::new(20).unwrap_or(NonZeroU64::MIN))
}

fn show_alert(hud: &mut ActionBarHud, tick: u64) -> Result<(), HudError> {
    hud.set(STATUS, 0, "Rest area nearby", None)?;
    hud.set(ALERT, 10, "Welcome!", Some(tick.saturating_add(40)))?;
    Ok(())
}

fn on_plugin_tick(hud: &mut ActionBarHud, player: &Player, tick: u64) {
    hud.render(player, tick);
}
```

Higher priority takes precedence; the lower source ID wins equal priorities.
When an alert expires, the lower-priority status resumes automatically.
Removing the last visible source clears the bar on the next render. Drop the
per-player HUD when that player disconnects. The compositor does not arbitrate
between separate plugins or features sending packets directly to the action bar,
and does not replace forms, titles, or scoreboards.

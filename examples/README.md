# Examples

Server-specific content belongs in plugins, not in the engine core. These examples show how
to ship that content with the plugin SDK (`sculith-plugin-api`) and the shared resource-pack
pipeline so Bedrock and Java players see the same thing.

| Example | What it shows | Entry point |
| --- | --- | --- |
| [`sculith-rpg`](sculith-rpg) | Minimal native plugin: registers `/rpg` (status and `heal`) with a permission node. | `cargo build --release` in `examples/sculith-rpg` |
| [`bedrock-intro`](bedrock-intro) | Native plugin that renders a paged intro dialog with custom font glyphs and click actions (`/sculithintro`). | `examples/bedrock-intro/plugin` |
| [`bedrock-guild`](bedrock-guild) | Cross-edition guild quest UI: a Bedrock server form and its Java resource-pack counterpart driven by one plugin (`/guild`). | [README.ko.md](bedrock-guild/README.ko.md) |
| [`distant-terrain`](distant-terrain) | Shared resource pack plus model mapping for Bedrock distant terrain rendering. | [README.ko.md](distant-terrain/README.ko.md) |
| [`typescript-wasm`](typescript-wasm) | Typed WIT guest and a private player-join greeting. | [Build and test](typescript-wasm/README.md) |
| [`python-welcome`](python-welcome) | Componentized WIT guest with standalone smoke testing. | [Build and test](python-welcome/README.md) |

Rust plugin crates are standalone Cargo workspaces (each has its own `Cargo.lock`) and build as
`cdylib`. Copy the resulting library into the server's `plugins/` folder and restart.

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

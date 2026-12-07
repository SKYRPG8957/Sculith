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

Plugin crates are standalone Cargo workspaces (each has its own `Cargo.lock`) and build as
`cdylib`. Copy the resulting library into the server's `plugins/` folder and restart.

The plugin SDK crates (`sculith-plugin-api`, `sculith-plugin-wit`, `sculith-plugin-utils`) are
licensed `MIT OR Apache-2.0`, separately from the GPL-3.0 server.

# Upstream

This server is a fork of [Pumpkin-MC/Pumpkin](https://github.com/Pumpkin-MC/Pumpkin),
based on commit `87f8822ac36da62102350977be2f62f155a303dc` (2026-11-17).
The upstream history, GPL-3.0 license, copyright notices and individual plugin
SDK licenses are retained.

Sculith changes start after that commit. The initial changes repair Bedrock
input-carried block use and Java 26.3 world serialization, set the executable and discovery name to Sculith, and
disable upstream telemetry, update notifications and distribution workflows by
default. Sculith uses its own engine crate names and server settings. The
configuration loader can migrate existing Pumpkin settings.

This branch is independently maintained. Report Sculith issues to
https://github.com/SKYRPG8957/Sculith/issues.

Bedrock terrain import uses the MIT-licensed pure Rust LevelDB implementation
from bedrock-crustaceans, also used by bedrock-rs.
[Pinned source](https://github.com/bedrock-crustaceans/leveldb/tree/d55e7aa10e74a7e81340812f63608dd2066aef45),
[license](crates/sculith-world/LICENSE-LEVELDB).

Dragonfly saves paired chests using reciprocal coordinates and omits the lead
flag. New imports check the coordinates and facing before mapping each physical
chest's inventory. Exports interpret existing imports using their recorded
storage version. [Dragonfly chest serialization](https://github.com/df-mc/dragonfly/blob/0f9a3a573626/server/block/chest.go#L328-L347).

Sculith's Bedrock plugin particle mapping follows the simple particle events
used by Dragonfly and the legacy particle event mask defined by Gophertunnel.
Both projects use the MIT license. [Dragonfly mapping](https://github.com/df-mc/dragonfly/blob/0f9a3a5736267db60bf46e92d408f81be1de9a64/server/session/world.go#L437-L512) · [Dragonfly license](https://github.com/df-mc/dragonfly/blob/0f9a3a5736267db60bf46e92d408f81be1de9a64/LICENSE) · [Gophertunnel event mask](https://github.com/Sandertv/gophertunnel/blob/e2251a60f71d/minecraft/protocol/packet/level_event.go#L247) · [Gophertunnel license](https://github.com/Sandertv/gophertunnel/blob/e2251a60f71d/LICENSE)

Bedrock template export follows Dragonfly's representation of source water in
the second storage layer when a waterloggable block occupies the foreground.
[Dragonfly liquid placement](https://github.com/df-mc/dragonfly/blob/0f9a3a5736267db60bf46e92d408f81be1de9a64/server/world/world.go#L599-L635) · [Subchunk disk encoding](https://github.com/df-mc/dragonfly/blob/0f9a3a5736267db60bf46e92d408f81be1de9a64/server/world/chunk/encode.go#L57-L73) · [MIT license](https://github.com/df-mc/dragonfly/blob/0f9a3a5736267db60bf46e92d408f81be1de9a64/LICENSE)

Bedrock command block editing uses the same editor container type and window
as Allay's command block screen. Cow appearance follows the property order in
the BDS protocol 2225 property definition and Mojang's model selection.
[Allay source](https://github.com/AllayMC/Allay/tree/426e401417d3c7a79dd02f15861c6d8d4311ae3d) · [Bedrock cow model definition](https://github.com/Mojang/bedrock-samples/blob/v1.26.60.5/resource_pack/entity/cow.entity.json#L39-L47)

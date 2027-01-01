# Shared resources

[한국어 설정 안내](resources.ko.md)

Put a Bedrock resource pack in `resource_packs/bedrock` and set these keys in
`server.properties`. Paths are relative to the server directory. The source
may also be a `.mcpack` or ZIP. Leave `engine.resource_pack.bedrock.enabled`
off so the server can prepare the Bedrock offer from the shared source.

```properties
engine.resource_pack.shared.source="resource_packs/bedrock"
engine.resource_pack.shared.required=true
engine.resource_pack.shared.encrypt=true
```

Both editions can join with unmodified clients. Bedrock gets the native assets.
Java gets a standard ZIP assembled from the same snapshot. The [optional
Companion](../companion/README.md) plays converted player bone animations.
Without it, Java keeps its normal player animations.

For Java 26.4 and 26.4.1, install `sculith-companion-26.4.jar`. For Java 26.3,
install `sculith-companion-26.3.jar`. Use the [file from your server's release](distribution.md#optional-files)
and verify its SHA-256. Install Fabric Loader 0.20.1 or later and Fabric API for
your game version, then place one Companion JAR in the client's `mods/` folder.

## Encryption

`encrypt` defaults to `false`. When enabled, Sculith encrypts the generated
Bedrock pack using AES-256-CFB8. The manifest and pack icon stay readable.
The server supplies the content key during pack negotiation. A player who can
load the pack can also recover its assets. Encryption protects against casual
extraction, with no guarantee against copying.

Keep `data/bedrock-pack.key` private and outside the source directory. Back it
up with the server. An unchanged source and key reproduce the same Bedrock
archive after a restart. Changing the key invalidates the cached pack.
The Java client expects an ordinary ZIP. For encrypted transport to Java,
use HTTPS with the external URL or the reverse proxy below.

## Choosing the Java pack

Choose **one** of the following sources.

| Java source | Setting | Result |
| --- | --- | --- |
| Automatic conversion | Omit `shared.java_pack` and leave `java.enabled=false` | The compiler converts the Bedrock source at startup and reload. |
| Local ZIP | `engine.resource_pack.shared.java_pack="resource_packs/java.zip"` | Sculith checks the ZIP, computes SHA-1 and serves the exact bytes on the Java port. |
| Hosted ZIP | Enable the external URL below | Java downloads directly from your host. The Bedrock offer stays local. |

To serve only the Java ZIP, enable the Java listener with `java-enabled=true`
and set `engine.resource_pack.shared.java_pack="resource_packs/java.zip"`.
Omit `source`, `mapping` and `encrypt`. This leaves manual Bedrock offers
unchanged. Set `engine.resource_pack.shared.required=false` to let Java
players decline the ZIP and still join.

To keep a Bedrock pack alongside the local Java ZIP, set both `source`
and `java_pack`.

Keep the local ZIP outside the Bedrock directory with `pack.mcmeta` at the
archive root. Use a compatible pack version for all Java clients you admit.
External URLs have their own prompt and acceptance policy. Set
`engine.resource_pack.java.sha1` to the 40-digit SHA-1 of the hosted ZIP
and update it whenever that file changes.

```properties
engine.resource_pack.java.enabled=true
engine.resource_pack.java.url="https://packs.example.org/java.zip"
engine.resource_pack.java.force=true
```

Restart after changing settings. Run `reload resourcepack` after replacing
local assets. It updates future joins and preserves ongoing downloads.
If validation fails the previous revision stays available. A successful
reload replaces in-memory edits. Restart to change registered sound, model
or form icon bindings.

## Automatic migration

With no mapping, `textures/blocks/` and `textures/items/` PNGs use the Java
block and item paths. Known aliases include `grass_top` and `planks_oak`.
A compatible vertical strip listed in `textures/flipbook_textures.json`
gets a Java `.png.mcmeta` with its frame order, duration and blending.

The compiler looks for the player in `entity/player.entity.json`. If that
file does not define `minecraft:player`, it checks the other files under
`entity/` by identifier. With multiple matching alternatives it skips player
conversion and records the conflict. Bedrock JSON can contain `//` and
`/* … */` comments. Keep `mapping.json` and Java metadata in strict JSON.

Tracks come from `animations/` and `animation_controllers/`. The compiler
converts numeric rotation, position and scale tracks on the head, torso, arms and legs. Quoted numbers such as
`"1.25"` work too. A number or a one-element array applies to all
three axes. A discontinuous key interpolates towards `pre` and switches to
`post` at the given time. It can consume two of the 4,096 output keys.
Interpolation defaults to linear. Companion 0.2.1 and later also play
`"lerp_mode": "catmullrom"` curves without extra keyframes. Older clients
interpolate the same keys linearly.
Layers follow the order in `scripts.animate` and each controller, including
repeated references to a clip with different conditions. A check such as
`q.is_on_ground == 0` selects airborne players. The compiler skips a layer
when it cannot represent the full condition. Direct scripts can
select movement, sprinting, crouching, swimming, gliding, sleeping, item
use, riding and ground contact. Controllers may have one state or two
states with opposite single-query transitions.

Companion 0.2.2 supports conjunctions such as `q.is_moving && !q.is_sprinting`.
The layer plays only while the player moves without sprinting. A parent
controller's conditions also apply to its actions. Expressions can contain
up to ten terms. Earlier clients ignore layers that need the new conditions
and keep the original order of the other layers.

Sculith 0.2.3 supports grouped conditions up to eight levels
deep. For example, `q.is_moving && !(q.is_sprinting || q.is_swimming)`
requires movement and excludes both sprinting and swimming. The converter
keeps a single layer and playback clock. A positive `||`, a negated `&&`,
an unsupported term or a contradiction skips the whole layer. On Alpha 8,
write `q.is_moving && !q.is_sprinting && !q.is_swimming` instead.
When the pack has no player script, conventional names such as
`animation.player.walk` and `animation.player.idle` supply triggers.

Companion reads `assets/sculith/player_animations.json` from the generated
Java ZIP. It accepts up to 64 clips, 4,096 total keyframes and 600 seconds
per clip. Review `animations` in `sculith-conversion.json` for exported
and skipped tracks. Arbitrary Molang, nested controllers and custom skeletons remain available only on Bedrock.

## Explicit mappings

Set `engine.resource_pack.shared.mapping="resource_packs/mapping.json"`
for exact texture destinations, sound and model bindings or fonts. A pack can
also include `mapping.json` next to the manifest or at the root of a ZIP
containing `bedrock/manifest.json`. An explicit mapping replaces automatic
texture discovery. Its mapped textures can still use flipbooks.

```json
{
  "textures": [
    { "bedrock": "textures/blocks/stone.png", "java": "minecraft:block/stone" }
  ],
  "bitmap_fonts": [
    {
      "bedrock": "textures/ui/intro.png",
      "java": "sculith:intro/page",
      "ascent": 7,
      "chars": ["\uE100", "\uE101"]
    }
  ],
  "sounds": [
    { "bedrock": "example.bell", "java": "example:bell", "file": "sounds/bell.ogg" }
  ],
  "models": [
    {
      "bedrock": "example:statue",
      "java": "example:statue",
      "entity": "entity/statue.entity.json",
      "geometry": "models/entity/statue.geo.json",
      "texture": "textures/entity/statue.png",
      "controller": "render_controllers/statue.render_controllers.json"
    }
  ]
}
```

Java clients receive Minecraft's standard resource-pack download offer. With a
direct connection, downloads use the Java TCP port. The join host and port must
be reachable and any Java SRV record must resolve to that listener. Bedrock
receives chunks from the same immutable source snapshot. Content IDs and hashes
change when the corresponding archive changes.

## Bedrock distant terrain

The [terrain pack](../examples/distant-terrain) provides six surface
materials with separate top and side UVs. Its fixed render controller
dims distant tiles at night. Only the six Sculith terrain IDs on the
terrain geometry accept this expression. Existing static models keep
their original controller. See [terrain sampling](virtual-terrain.md)
for the limits of the survey. To regenerate the textures, run
`cargo run --locked -p sculith-packs --example terrain_atlas`.

The survey keeps at most 32 regions per world. When players spread out,
it prioritizes the nearest 24 and rotates the other eight. Busy ticks and
unfinished file scans can delay a turn. While a region waits, the client
keeps previously displayed tiles within its current horizon. A world
change or an overlap with a full column retires those tiles.

## Static model LOD on Bedrock

An explicit model may include a [simplified geometry and an impostor geometry
plus texture](#optional-bedrock-model-lod). Use a supported static model with explicit per-face UVs and an
opaque source PNG. The asset baker needs Python and Pillow:

```sh
python3 tools/entity_lod_assets.py --geometry statue.geo.json --texture statue.png \
  --actor example:statue --cubes 12 --out ./statue-lod
```

Merge the generated entity, geometry, texture and controller files into a
Bedrock resource pack with its own manifest. Put the object in
`model-mapping.json` into that pack's shared mapping `models` array; it is not
a complete pack on its own. Existing Java item IDs can be kept by changing
the mapping's `java` field. Reuse the identical shared controller file
when adding multiple models.

The Bedrock client selects its LOD relative to its own configured render range:
original until 25%, simplified until 50%, and an impostor from 50% onward.
At an 8-chunk client view, the transitions are 2 and 4 chunks; at a 16-chunk
client view, they are 4 and 8 chunks.
The original model/texture are preserved for the Java conversion. The
impostor uses four baked orthographic views on two thin crossed cards; it is
not a single camera-facing sprite and does not preserve animations or
materials beyond the static controller. The model's network identity,
simulation, and hitbox do not change across render tiers. Entity tracking
range remains separate and may prevent a tier from becoming visible.

The tool reduces detail by surface-size ranking within the original static
model, with a maximum of 32 cuboids in the simplified tier. Review silhouettes on Bedrock after baking any new model. Complex
transforms, transparent source textures, unrelated render scripts, and
Java-client LOD switching are intentionally outside this contract.

## Shared resources with Velocity

For a proxied Java listener, set the public HTTP(S) origin used for pack
downloads in `server.properties`. An origin contains the scheme, host, and
optional port.

```properties
engine.resource_pack.java.url="https://packs.example.org"
```

Configure a reverse proxy on that origin to forward GET and HEAD requests for
`/sculith/packs/` to the Sculith Java backend, for example
`http://127.0.0.1:25566`. Preserve the complete request path and use plain HTTP
on the backend hop, without a PROXY protocol header. Java gameplay uses
Velocity's address. Bedrock downloads still use Sculith's Bedrock listener.

The generated archive declares formats 97.1 (Java 26.3) through 104.0 (26.4 and 26.4.1). If older Java
clients need to join with text dialogs, set `engine.resource_pack.shared.required=false`
so they can decline the pack. [Velocity and client versions](java-version-compatibility.md)

## Pack conversion

The supported conversion is explicit PNG texture overrides, Ogg Vorbis sound
events and static cuboid entity geometry with a direct texture and render
controller. A mapped player-category sound
event can list clip paths and objects in Bedrock format 1.14.0 or 1.20.20.
Set its mapping's `file` to the first clip, including `.ogg`. Java receives
the same choices, with positive scalar `volume` and `pitch`, positive
integer `weight`, and `stream` when supplied. Repeated entries retain their
own settings and reuse the copied audio file. Numeric ranges and other clip
properties fail validation. [Bedrock sound schema](https://github.com/Mojang/bedrock-schemas/blob/main/schemas/rp/sounds/index.schema.json)
`bitmap_fonts` generates a Java font from a Bedrock PNG divided into the rows
and columns in `chars`. The tile height becomes the glyph height. A Java
dialog text component selects the font using the mapping's Java ID.
Shared form text passed through the Wasm API keeps its top-level font on
Java titles, messages, button captions and labeled inputs.
Explicit texture overrides can also target `minecraft:gui/sprites/dialog/`.
Unsupported mapped features fail validation. Unmapped native assets and custom UI JSON stay in the Bedrock archive. Behavior packs and script modules require a separate implementation.

Single-pack delivery currently limits the source to 32 MiB, 512 files, 16 levels
of directories and 16 MiB per file. Symlinks, dependencies and subpack selection
are rejected. Files under `crates/sculith-packs/tests/fixtures` are test inputs;
they are never loaded by the default server.

Build native plugins against the API version of the server you deploy. Rust
Wasm plugins can use the shared forms, sounds and models through the stable
v0.1 interface.

## Editing a pack from Rust

Pass a batch of Bedrock file replacements or removals to the native API. The
server checks pack limits and mapped assets, then compiles both packs before
offering the new revision. A missing mapped asset rejects the entire batch.

```rust
use sculith_core::{plugin::Context, resource_pack::PackEdit};

async fn replace_statue(context: &Context, geometry_json: Vec<u8>) -> Result<(), String> {
    context.server.edit_shared_resources(vec![PackEdit::Put {
        path: "models/entity/statue.geo.json".into(),
        bytes: geometry_json,
    }]).await.map_err(|error| error.to_string())?;
    Ok(())
}
```

Edits use paths relative to the Bedrock pack root and apply to the in-memory
source for this server process. Keep authored files or the plugin that produces
them to reproduce changes after restart. Resource identifiers follow the mapping
loaded at startup.

Players reconnect to receive updated assets. A connection already negotiating
its pack finishes with the revision it was offered. The server keeps at most
four revisions in memory for delivery. If active downloads occupy that limit,
retry the edit after one finishes. Use the form, sound and model APIs below for
changes during play with the assets the client has loaded.

## Shared models

`world.spawn-model` creates one tracked server entity with a native Bedrock actor
and a Java item display. The API uses the mapping's Java identifier; the native
identifier can differ. Bedrock receives the actor registry before any spawn.

```rust
use sculith_plugin_api::display::EntityDisplayExt;

let entity = player.get_world().spawn_model("example:statue", (0.0, 64.0, 0.0), 1.0)?;
let model = entity.as_model_display().ok_or("Shared model unavailable")?;
model.set_scale(2.0)?;
model.set_position((2.0, 64.0, 0.0))?;
entity.remove();
```

These are static decorative entities without collision or damage. Uniform scale
must be finite, greater than zero and at most 16. Positions must be finite and
within the current world's limits. Dimension transfer and runtime rotation are
not implemented. Spawns honor the cancellable entity spawn event. Removed handles
reject further model changes; Java-only display setters cannot bypass these
shared constraints.

### Optional Bedrock model LOD

A shared model mapping can carry a `lod` object:

```json
{
  "simplified_geometry": "models/entity/statue_simplified.geo.json",
  "impostor_geometry": "models/entity/statue_impostor.geo.json",
  "impostor_texture": "textures/entity/statue_impostor.png"
}
```

The Bedrock resource pack uses one actor and switches geometry based on the
**client camera's** distance divided by that client's render range. The thresholds
are 0.25 and 0.50 of render range, respectively; this is not an FPS-based adjustment.
Use manifest `header.min_engine_version` of at least `[1, 21, 50]` for
`query.client_max_render_distance`. The controller
is `controller.render.sculith_lod`; simplified geometry must have fewer
cuboids and faces and share the full texture. The far atlas can use alpha cutout.
The client entity's geometry references are `full`, `simplified` and `impostor`,
and its texture references are `full` and `impostor`. The two alternate geometry
IDs end in `.simplified` and `.impostor` on the full geometry ID.

This is a presentation option for authored **shared decorative models**, not a
change to vanilla mob rendering or server simulation. It does not extend
entity tracking, spawn radius, or client render distance. Java still uses the
full item model. No entity is removed or respawned on a tier transition;
different Bedrock views can show different tiers for the same actor.

Models persist as standard Java item displays. Their item carries the canonical
identifier in `minecraft:item_model` and `minecraft:custom_data.sculith.model`.
If a mapping is unavailable or the saved transformation is unsupported, Sculith
retains the display data without showing a fallback actor. Restore the mapping
and restart to load its shared representation again.

Model updates and entity removal release the Wasm host borrow while nested
packet events run. The v0.1 calls stay synchronous for plugin callers. The
experimental v0.2 model mutators and `entity.remove` are async; rebuild v0.2
components after updating the interface.

## Plugin sounds

Both Wasm hosts resolve typed sounds by registry entry. An underscore inside
an event name is significant, as in `entity.experience_orb.pickup`.
For Bedrock, an explicit pack mapping takes priority over the
[built-in mappings](../crates/sculith-core/src/resource_pack/sounds.rs).
A registered Java sound without a known Bedrock equivalent needs a pack
mapping. An unrecognized selector never becomes a stop-all request.

The existing `player.play-custom-sound` and `play-custom-sound-at` methods now
dispatch to both editions. Plugins use the Java identifier from the mapping
(for example `example:bell`); Bedrock receives the authored event name
(`example.bell`). World custom-sound broadcasts use the same mapping.

Named sound stops and stopping all sounds also work on Bedrock. Its wire format
has no category selector: a named stop stops every instance of that event, and a
category-only stop is not sent. Bedrock's authored sound definition determines
its mixer category. Java retains category selection.

Sound calls can produce nested packet events. Both host implementations release
their state borrow while running these calls through the plugin runtime, so a
packet observer can run while another handler from that plugin is active.
The stable Wasm v0.1 contract remains synchronous to plugin callers. The
experimental v0.2 player and world sound methods are now `async func`, consistent
with its other event-producing methods; v0.2 components must be rebuilt. That
host remains behind `plugin-v0_2` and is disabled in default builds.

The Rust fixture under `tests/interop/plugin` verifies dispatch, named stops and
join/packet callbacks on both editions. It is not default server content and
does not establish audible playback or arbitrary sound-definition compatibility.

## Particle commands

Use a Java particle name and its options for a shared effect. For example, these
commands send one particle at the execution position and a burst of red dust.

```mcfunction
particle minecraft:heart ~ ~1 ~
particle minecraft:dust{color:[1.0,0.0,0.0],scale:1.0} ~ ~1 ~ 0.1 0.1 0.1 0 12
```

For block or item textures, use the current Java syntax. A state uses lower-case
`id` and `properties`. Sculith chooses the palette for each connection.

```mcfunction
particle minecraft:block{block_state:{id:"minecraft:oak_log",properties:{axis:"x"}}} ~ ~1 ~
particle minecraft:item{item:{id:"minecraft:diamond",count:1}} ~ ~1 ~
```

Bedrock commands, the console and command blocks also accept the [194 native
effect names](../crates/sculith-command/src/argument_types/particle/bedrock.rs).
For example, `particle minecraft:basic_flame_particle ~ ~1 ~` uses Bedrock's
named emitter and a flame on Java. Java clients can reject Bedrock-only names
in their local command parser. For a name shared by both editions, adding
Java options chooses the typed effect. Without options, `falling_dust`,
`geyser_base`, `geyser_plume` and `geyser_poof` only reach Bedrock viewers.
The server skips a Java packet when its required data is missing.

## Plugin particles

A player call targets one viewer. A world call targets that world. The Wasm
v0.2 host schedules delivery after the call returns. Its particle enum keeps
the same ordinals. Use `Flame`, `Lava`, `DrippingWater`, `DrippingLava` or
`DustPlume` for a simple effect on both editions. Effects that require a
block, item or other options need a typed call or a particle command.

Bedrock gets a native effect or a level event when a mapping exists. With a
count of zero, one emission stays at the requested point. A positive count
can produce up to 64 emissions per viewer per call. Velocity, tint, scale
and appearance may differ between editions. Freezing falls back to snowflakes
on Bedrock 1.26.63 and Java 26.3.

## Shared forms

`player.open-form` opens the same simple, modal or custom form on either edition.
Rust plugins can use the builders in `sculith_plugin_api::forms` and subscribe
to `forms::FormResponseEvent`. This aliases the existing component event named
`bedrock-form-response-event`; its record is also used for Java shared forms.
`FormResponse::parse(event.response_data)` gives the selected index, modal boolean,
custom values or a closed result. The returned form ID identifies the request.

Only one shared form can be pending per player. Requests expire after five
minutes; unknown, malformed, expired and duplicate replies do not fire the
response event. Java actions include a per-request token. The `sculith:ui/`
action prefix and the upper half of Bedrock form IDs are reserved for this API.
The lower half remains available to the edition-specific Bedrock form API.
Closing a modal is distinct from choosing its second button.

On the current Bedrock protocol, a shared form opened from `PlayerJoinEvent`
waits for the client to acknowledge its first spawn. This uses the regular
pending form and its existing expiry. Later shared forms can open immediately.

## Native builds

The [native loader](../crates/sculith-core/src/plugin/loader/native.rs) checks
the API version and native build ID before sharing Rust objects. With ABI 96,
rebuild all native plugins with the server in **one Cargo invocation**.
Separate builds can select different Tokio features even at the same revision.

```sh
cargo build --release --locked -p sculith -p my-plugin
```

Replace `my-plugin` with the workspace package name. List every native plugin
in this command with its own `-p`. Stop the server and install the matching
binaries together. A plugin with a missing or mismatched build ID is skipped.
These IDs check compatibility only. Loading native code requires trust in its
publisher. The Wasm 0.1 and 0.2 interfaces are unchanged.

Explorer maps change map storage and loot modifiers. `MobEntity` now records
whether to exclude a monster from natural spawn counts. A
`MerchantScreenHandler::on_trade` callback takes the offer index and
`&mut TradeRewards`. Use `TradeRewards::defer` for rewards that access the player
or inventory. They run after the purchase is delivered and the screen lock is
released.

ABI 96 changed `ItemEntity` pickup delays from `u8` to `i16`. Set
`ItemEntity::INFINITE_PICKUP_DELAY` to keep players and mobs from taking an item.
Hoppers ignore the delay.

ABI 78 changed storage for overlapping player effects and the lifetime of
terrain used by portal transfers. ABI 77 changed world, entity and block entity
layouts. Native code using
`LivingEntity::fall_distance` now reads and writes an `f64` in blocks. ABI 76
changed recipe results, map storage, cartography and protocol version types.

Beacon payments use `InventoryClickEvent`. Taking back a payment does not fire
crafting events. If a click callback reopens the beacon, the previous click
cannot move an item into the replacement menu.

For natural biome and structure spawns, `CreatureSpawnEvent` has `spawn_reason`
`"natural"` and `player = None`. Add `Natural` to exhaustive matches on
`CreatureSpawnReason`. Cancelling this event prevents `EntitySpawnEvent` from
firing. Cancelling either event prevents tracking and leaves the mob cap unchanged.

In native recipes, replace result struct literals with `OwnedRecipeResult::new(item_id, count)`.
For a named item or other custom components, configure the stack first, then use
`OwnedRecipeResult::from(&stack)`. The recipe keeps a snapshot of the stack.

Use `Context::register_recipe` in native plugins. The server publishes the batch
after the load hook succeeds. A data pack reload keeps these recipes. Unloading
the plugin removes them, including results in open crafting grids. Registering
the same ID again within one plugin replaces that recipe. Direct calls to
`RecipeManager::add_recipe` modify the base list and do not track ownership.
The Wasm 0.1 and 0.2 bindings track ownership automatically.

The furnace, blast furnace and smoker accept dynamic recipes for enabled items.
Built-in recipes take precedence. The duration is 1 to 65,535 ticks, including
for the blast furnace and smoker. A result must fit in one stack, and any items
already in the output slot must match its components. For these dynamic recipes
the appliance pauses if the next result would exceed 32,767 unclaimed XP.
Collect the output before continuing.

Bedrock expands ingredient choices into recipe rows. Each protocol can publish
up to 16,384 dynamic rows, with up to 4,096 variants per recipe. If a recipe
would exceed a limit, the server skips it in the Bedrock book and logs a warning.
Read recipe IDs from the current book after a reload. Cached display and
network IDs can become invalid.

Use `/recipe take <player> <id>` to hide a recipe from that player's book and
`/recipe give <player> <id>` to show it again. Use `*` for the whole book.
The choice survives a data pack reload during the same session. Reconnecting
starts a new book. On Bedrock, `*` affects the crafting table and leaves the
other station and potion data in place. Book visibility does not restrict
manual crafting. To restrict ingredients or products, configure the content pack.

Bedrock operators receive updated `/recipe` suggestions when a plugin registers
or removes recipes. A shapeless recipe may accept overlapping ingredients.
For example, a tag and one of its members can both occur in the same recipe.
The grid matches all ingredients together. Java recipe placement keeps the
original grid and inventory intact if the displaced inputs cannot be returned.

Read entity tags with `get_scoreboard_tags` or
`has_scoreboard_tag` and update them with `add_scoreboard_tag` or
`remove_scoreboard_tag` so command suggestions reflect the changes.

Shared forms support at most 64 buttons or elements, 32 KiB per definition or
reply, and 1024 UTF-16 units per text input. A simple form button can use a
Bedrock texture path when that PNG is mapped under
`minecraft:gui/sprites/dialog/` in `textures`. For example, map the authored
`textures/ui/welcome.png` to `minecraft:gui/sprites/dialog/sculith/welcome`
and pass `path_image("textures/ui/welcome")` to the button builder. Bedrock
uses the authored path. Java 26.3 uses the converted GUI sprite alongside the
button label. Earlier Java versions that support shared forms show the label.
Button images use local pack paths. Shared dialogs require Java 1.21.6 or
later.
Java displays custom-form labels above its input controls, uses cycle buttons
for dropdowns and step sliders, and shows text placeholders as label tooltips.
The layouts differ; the response types and element indices are shared. This API
does not translate arbitrary Bedrock UI JSON or add content to the default server.

The v0.1 method is additive and synchronous to the guest; the host releases its
borrow while packet observers run. The experimental v0.2 method is async.

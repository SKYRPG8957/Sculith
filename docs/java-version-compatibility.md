# Java version compatibility

The current source accepts unmodified **Java 26.4.1 (779)**, **26.4 (778)** and **26.3 (777)** on the same TCP port. Enable `java-enabled=true` in `server.properties` and connect to the Java port, normally 25565. Bedrock uses its own port. Both listeners use the same world.

## Direct connections

Each client gets its own packet IDs, login sequence, synchronized registries, tags, chunks, commands, item IDs and entity metadata. The server keeps a stable inventory and world format. The Sculith Vanilla pack enables new content. A 26.3 client sees alternate items and block appearances when it lacks a 26.4 entry. Joining through a proxy pinned to 777 has the same limitation.

Java 26.4.1 uses the 26.4 content registries and packet IDs. The serverbound `set_game_rule` packet (`0x3A`) changed in protocol 779. Each entry now carries a VarInt registry ID for the rule and a value of up to 64 characters. The packet accepts up to 256 entries. Protocol 778 sends the rule name.

If a client disconnects, run `sculith --build-revision` in the server folder and check the release notes and the player's port. Direct support for Java 26.4 started in Alpha 6. The proxy setup below covers 26.4 on Alpha 5. Keep online authentication enabled on public servers.

## Dispenser actions

Place a dispenser facing a chest and give yourself an arrow with a different action.

```mcfunction
/give @s minecraft:arrow[dispense_behavior="minecraft:dropper"] 2
```

Put both arrows in the dispenser. A redstone pulse moves one arrow into the chest. A full chest leaves both items in place. Without a target container, the dispenser drops an arrow as an item. A regular arrow still fires as a projectile.

The server recognizes the 27 built-in preset names and up to 64 inline actions. Inline actions run in order until one handles the item. For instance, `[{type:"minecraft:insert_into_container"},{type:"minecraft:drop_item"}]` performs the same operations as the dropper preset. An empty list or `arrow[!dispense_behavior]` disables dispensing for that stack. Unknown names and unsupported inline parameters are rejected.

Java 26.4 and 26.4.1 receive additions and removals as component 45. Java 26.3 omits this field in both the slot and the expected click checksum. The action stays on the shared server stack when you save and reopen the world. A removed action stays removed, and an empty list stays empty. Item names use Java's UTF-16 code units when calculating this checksum, including both halves of a supplementary character.

Only the built-in projectile and block transformation presets carry parameters. A bed, a door, or a two-block plant needs space for both halves. If either cell is blocked, the dispenser keeps the item unless a subsequent action handles it. Custom data pack registries and arbitrary inline projectile physics or block transformers are unsupported.

## Java 26.4 through a 777 backend

For **26.4 (778)**, install Java 25, [Velocity 4.4.0 build 1](https://fill-data.papermc.io/v1/objects/4a0961a649e969fb900b34402d4433dc8dc6e76b17f3b0b8e6c6f984e421c7ea/velocity-4.4.0-1.jar) and [ViaVersion 5.13.0](https://github.com/ViaVersion/ViaVersion/releases/tag/5.13.0). Save the proxy as `velocity.jar` and put one ViaVersion JAR in its `plugins` folder. Follow the forwarding setup below and keep the backend protocol at **777**. Launch Sculith normally. The `--offline` launch option disables proxy forwarding.

Keep `online-mode = true` on Velocity. Build 45 of Velocity 4.3.1 rejects online-mode 26.4 logins before forwarding them. Both 26.3 and 26.4 received an authentication challenge on Velocity 4.4.0 build 1.

A separate local test used modern forwarding and two offline protocol clients, one per Java version. Both decoded the spawn location, 24 chunk sections, 46 inventory slots and a five-ingot update while Bedrock 2225 and 2259 were connected. Online account authentication and game rendering still need separate checks.

## Earlier Java clients

The earlier signed forwarding check used Velocity 4.3.1 build 45 and ViaVersion and ViaBackwards 5.12.3. Install Java 25, save the proxy JAR as `velocity.jar`, and put the translator JARs in Velocity's `plugins` directory. Add ViaRewind 4.2.0 for 1.7 and 1.8. [Velocity build 45](https://fill-data.papermc.io/v1/objects/0844bcabdcdb4f5b875906fd4c3365bc1bb76918e42bc595ed88ad195258dd75/velocity-4.3.1-45.jar) · [ViaVersion](https://github.com/ViaVersion/ViaVersion/releases/tag/5.12.3) · [ViaBackwards](https://github.com/ViaVersion/ViaBackwards/releases/tag/5.12.3) · [ViaRewind](https://github.com/ViaVersion/ViaRewind/releases/tag/4.2.0)

## Connect Velocity to Sculith

Run both processes on the same host. Put the Java address players use on Velocity, with Sculith's Java backend on a different loopback port. Choose a private, randomly generated forwarding secret. Save that secret as the only line in Velocity's `forwarding.secret` and use the same value in Sculith's `server.properties`.

Add or update these keys in `server.properties`.

```properties
java-enabled=true
java-ip=127.0.0.1
java-port=25566
engine.networking.proxy.enabled=true
engine.networking.proxy.velocity.enabled=true
engine.networking.proxy.velocity.secret="REPLACE_WITH_FORWARDING_SECRET"
```

Update the corresponding entries in the generated `velocity.toml`. This example binds the frontend to loopback for local testing. For a shared server, set `bind` to the Java address players will use and keep the Sculith backend on loopback.

```toml
bind = "127.0.0.1:25565"
online-mode = true
player-info-forwarding-mode = "MODERN"
forwarding-secret-file = "forwarding.secret"

[servers]
sculith = "127.0.0.1:25566"
try = ["sculith"]
```

Set the backend protocol in Velocity's `plugins/viaversion/config.yml`.

```yaml
velocity-servers:
  sculith: 777
```

Start Sculith from its server directory with `.\sculith.exe` in PowerShell or `./sculith` on Linux. Start Velocity with `java -jar velocity.jar`. Java connects to Velocity on port 25565. Bedrock uses the address and port in Sculith's Bedrock settings. [Velocity forwarding](https://docs.papermc.io/velocity/player-information-forwarding/)

## Shared form version floor

Use Java 1.21.6 or newer for native shared dialogs. To enforce that floor on a Velocity listener, add the following to `plugins/viaversion/config.yml`.

```yaml
block-versions: ["<1.21.6"]
```

Java 26.3 receives mapped dialog button sprites. The Bedrock client receives its authored UI layout through its own resource pack. [Shared forms and UI assets](resources.md#shared-forms)

## Java 1.7 connection settings

With ViaRewind 4.2.0, set `compression-threshold = -1` in the `[advanced]` section of `velocity.toml` for Java 1.7 clients. This disables packet compression on the Velocity listener. The ViaRewind development build `4.2.1-SNAPSHOT+395` includes a framing fix. Both 1.7 protocols also decoded spawn, terrain, and inventory with that build and Velocity's default compression settings. [ViaRewind framing issue](https://github.com/ViaVersion/ViaRewind/issues/616) · [Development build](https://hangar.papermc.io/ViaVersion/ViaRewind/versions/4.2.1-SNAPSHOT%2B395)

## Client capabilities

The signed forwarding checks on `0927c4fa6` decoded spawn, chunk data, and inventory on Java protocols 4 and 5 (1.7.2–1.7.10), 47 (1.8–1.8.9), 765 (1.20.3–1.20.4), 774 (1.21.11), 775 (26.1), 776 (26.2), and 777 (26.3). The tests also reached the world join packet on protocols 340 (1.12.2) and 393 (1.13). A direct Bedrock 2225 connection played alongside each Java version. The 1.7 and 1.8 checks used a platform at Y=65. Older clients with a fixed world height display terrain within their supported height range. [Sculith revision](https://github.com/SKYRPG8957/Sculith/tree/0927c4fa6ffead3244f7013ac41260fda86607fa)

Shared packs use a separate HTTP(S) origin for Java downloads through Velocity. Bedrock receives the native archive from Sculith. The generated Java archive covers 26.3, 26.4 and 26.4.1. [Configure shared pack delivery](resources.md#shared-resources-with-velocity)

## Rebuilding the protocol tables

Use Java 25 and separate local installations of the official 26.3 and 26.4 servers. Set `CP3` and `CP4` to each server's inner JAR and libraries, and `REPORTS4` to the 26.4 generator's `generated/reports` directory. Use empty output directories outside the repository. The collector loads vanilla registries and emits the network representations only.

```sh
java -cp "$CP3" tools/sculith-codegen/NetworkRegistries.java "$OUT3"
java -cp "$CP4" tools/sculith-codegen/NetworkRegistries.java "$OUT4"
python3 tools/sculith-codegen/java_reports.py "$REPORTS4"
python3 tools/sculith-codegen/java_network.py "$OUT3" "$OUT4"
java -cp "$CP4" tools/sculith-codegen/BlockMaterials.java assets "$OUT4/materials.json"
cp "$OUT4/materials.json" assets/blocks.json
(cd tools/sculith-codegen && cargo run --locked -- packet java_ids block tracked_data world_event)
cargo fmt --all
python3 tests/interop/java_native.py target/release/sculith
```

The material importer reads the 25 blocks appended for 26.4. It checks the wire IDs, state counts and default states before writing. It retains existing collision indices, the 26.3 sound fallbacks for new sound sets and local fluid flags. Repeat the import with 26.4.1 and compare the files with `cmp` before committing. The generator reads the metadata shifts in `assets/java/26_4_tracked_changes.json`. Run `tests/interop/java_item_wire.py` and `tests/interop/java_zombie_wire.py` with the same server binary to check item components, zombie conversion and villager metadata on all three protocols.

The loopback probe starts an isolated flat world, tests both responses to the known-pack offer and verifies the command tree and chunk delivery. It does not exercise an authenticated session or draw the game screen.

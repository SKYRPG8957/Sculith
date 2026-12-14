# Sculith Companion

Companion is an optional client-side Fabric mod for Sculith action forms and
[player animations](../docs/resources.md#automatic-migration). A player can
join without installing it. The server still offers textures, flipbooks,
sounds and standard dialogs to the unmodified Java client.

Download `sculith-companion-26.4.jar` or `sculith-companion-26.3.jar` and its
`.sha256` file from the server's [release](https://github.com/SKYRPG8957/Sculith/releases).
Verify the hash. Install Fabric Loader 0.20.1 or later and Fabric API for your exact game
version. Put only the matching Companion JAR in the client's `mods` folder.
Accept the server pack on join. When the pack unloads, the extra player
tracks are cleared. Use Companion 0.2.1 or later to play Catmull–Rom
curves from Bedrock packs. Earlier builds play those tracks linearly.
Use 0.2.2 or later for layers with multiple simultaneous conditions, such
as walking without sprinting. Older versions skip these layers.

## Build

For a complete build, install JDK 25, curl and Python 3.11 or newer. From
the repository root, choose an empty output directory and run

```sh
python3 tools/release/build_content.py . dist/content
```

This reads the pinned URLs and SHA-256 values in `tools/release/companion.lock`,
downloads dependencies to a temporary directory, checks Sculith Vanilla and
runs the animation tests against both game versions. Fabric Loader then loads
each built JAR and verifies the dialog accessor and player animation hook on
the corresponding client classes. This check runs without a game window.
The output contains Sculith Vanilla, the two Companion JARs and checksums.

To build a single version from local libraries, put the official client, its libraries, Fabric Loader, the Fabric
API module JARs and Mixin on the classpath for that version. The commands below
produce separate builds because the screen APIs differ.

```sh
python3 companion/build.py --minecraft 26.3 --classpath "$CLIENT_CP3"
python3 companion/build.py --minecraft 26.4 --classpath "$CLIENT_CP4"
```

For a headless animation check, compile `companion/src/test/java/dev/sculith/companion/PlayerAnimationsTest.java`
against the matching classpath and the built JAR. Pass the path to the exported
`player_animations.json` from `tests/interop/edition_packs.py --export` to use
the test pack received over TCP. Add `--export-layers layers.json` to that
command and pass `layers.json` as the second test argument to check layer
order, overrides and repeated clips after a pack reload. Use the game for
the final visual check.

# Sculith Companion

Companion is an optional client-side Fabric mod for Sculith action forms and
[player animations](../docs/resources.md#automatic-migration). A player can
join without installing it. The server still offers textures, flipbooks,
sounds and standard dialogs to the unmodified Java client.

Install Fabric Loader 0.20.1 or later and Fabric API for your exact game
version. Put only the matching Companion JAR in the client's `mods` folder.
Accept the server pack on join. When the pack unloads, the extra player
tracks are cleared.

## Build

Use JDK 25. Put the official client, its libraries, Fabric Loader, the Fabric
API module JARs and Mixin on the classpath for that version. The commands below
produce separate builds because the screen APIs differ.

```sh
python3 companion/build.py --minecraft 26.3 --classpath "$CLIENT_CP3"
python3 companion/build.py --minecraft 26.4 --classpath "$CLIENT_CP4"
```

For a headless animation check, compile `companion/src/test/java/dev/sculith/companion/PlayerAnimationsTest.java`
against the matching classpath and the built JAR. Pass the path to the exported
`player_animations.json` from `tests/interop/edition_packs.py --export` to use
the test pack received over TCP. This verifies interpolation and input
validation. Use the game for the final visual check.

# Gameplay packs

Sculith runs one server engine. Install optional game rules in the main world's `datapacks/` directory. Keep the engine, worlds and plugins in place when changing packs.

| Pack | What it adds | Installation |
| --- | --- | --- |
| [Sculith Vanilla](sculith-vanilla/README.md) | Snowball knockback, powder snow and status effect rules from Java 26.4 | [English](sculith-vanilla/README.md#installation) · [한국어](sculith-vanilla/README.md#한국어) |

A gameplay pack selects server behavior. For custom textures and sounds see [shared resources](../docs/resources.md). For server-specific commands and forms see [plugin examples](../examples/README.md).

## Adding a pack

Use one directory per pack. Keep the metadata, data files and operator instructions together. Document the required engine features, the effects of disabling the pack and the editions tested. Rules that add saved block or item IDs need a recovery path before operators can remove the pack safely.

Run the gameplay checks from the repository root.

```sh
cargo test --locked -p sculith-core --lib -- vanilla_pack_controls gameplay_tags --test-threads=1
```

The tests load the pack files from this directory, exercise both player types and check that disabling the pack restores the base rules. The [installation check](sculith-vanilla/README.md#verify-and-remove) covers server restarts.

[Server handbook](../docs/README.md) · [Compatibility](../docs/compatibility.md)

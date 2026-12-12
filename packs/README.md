# Sculith server packs

[Sculith Vanilla](sculith-vanilla/README.md) adds optional server content to the same Sculith installation. Copy the [pack file](sculith-vanilla/sculith-vanilla.scpack) to `packs/sculith-vanilla.scpack` beside the executable. Only the file at that exact path is loaded. Keeping the source tree here does not activate the pack.

| What you want to change | Where it belongs |
| --- | --- |
| Available entities, items and gameplay modules | [Server pack](sculith-vanilla/README.md) and `vanilla-modules` in `server.properties` |
| Textures, models, sounds and fonts | [Shared resources](../docs/resources.md) |
| World functions and data tags | `<level-name>/datapacks/` |
| Custom commands, events and forms | [Rust and Wasm plugins](../examples/README.md) |

## Pack development

Version 1 uses a UTF-8 text file with `SCULITH-PACK/1` on the first line followed by a JSON object. Sculith reads it before opening a world. It accepts the `sculith-vanilla` ID and the engine's `26.3` registry. The file is limited to 256 KiB and 256 modules. A module names its prerequisites, entity and item keys, optional gameplay features and immunity lists. The server resolves these to an immutable table per instance. A missing dependency, a cycle, an unknown key or a duplicate module stops startup.

The pack contains registry keys and selects engine handlers. A new item or mob still needs an engine implementation, client mappings and persistence tests. Add reusable rules to the engine and define their selection in [build.py](sculith-vanilla/build.py). The file has no scripts or client assets.

From the repository root, build the data crate once to populate its registry inputs. Rebuild and verify the pack after changing those inputs.

```sh
cargo build --locked -p sculith-data
python3 packs/sculith-vanilla/build.py
python3 packs/sculith-vanilla/build.py --check
cargo test --locked -p sculith-core --lib -- content::tests vanilla_pack_controls --test-threads=1
```

# Published plugin interface compatibility gate

Before trusting a release candidate with existing Wasm plugins, compare its host WIT
with the previous supported release. This standalone tool does not require a server
build, a running world, or live plugin code.

From the repository root (with the `v0.2.3` commit available locally):

```sh
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
git archive 8dd9a1fe67ca69fec8485e376e04f571edc89d02 crates/sculith-plugin-wit |
  tar -x -C "$fixture"
cargo test --locked --manifest-path tests/plugin-abi/Cargo.toml
cargo run --locked --manifest-path tests/plugin-abi/Cargo.toml -- \
  "$fixture/crates/sculith-plugin-wit" crates/sculith-plugin-wit
```

The gate builds a synthetic guest component from each published WIT world and uses
the WebAssembly component validator to check it against the candidate world. It
checks package identity, imports, exports, and their types for both v0.1 and v0.2.
Install-client testing, the host's actual Wasmtime linkers, and executing real
plugin lifecycle callbacks remain separate gates.

Native libraries are distinct from Wasm components. Native ABI 66 requires
rebuilding older native plugins against the candidate: the public `PluginLoader`
contract and the native `World` layout changed. The native loader already checks the numeric ABI
marker before reading typed plugin metadata or constructing a plugin.

The watcher preflights Wasm candidates while the old instance is active, but once
the old instance unloads, a failed replacement hook is not transactional. This gate
does not roll back arbitrary plugin data, commands, scheduled work, world edits,
or external side effects. Use a staging copy and preserve the previous release's
plugin files and configuration before upgrading.

# Resource dispatch plugin fixture

This Rust Wasm plugin registers join and packet events. On join it plays the same
canonical shared sound and stops that sound by name. It also broadcasts a sound
through the world API; the harness checks that an existing Java peer hears the
Bedrock join's broadcast. It tests nested packet callbacks while a plugin event
is active. It is never installed by default.

```sh
rustup target add wasm32-wasip2
cargo build --locked --release --target wasm32-wasip2 \
  --manifest-path tests/interop/plugin/Cargo.toml
python3 tests/interop/shared_resources.py /path/to/sculith /path/to/bedrock-probe \
  --world /path/to/stopped-flat-world --delayed --building \
  --dialog-replies --forms --models --packet-edits \
  --plugin tests/interop/plugin/target/wasm32-wasip2/release/sculith_wasm_audio_probe.wasm
```

The harness installs the fixture only into its scratch directory and explicitly
allows that unsigned plugin there. It checks real Java and NetherNet packet
transfers and preserves normal server plugin policies. Immediate play/stop is a
dispatch check, not an audible-playback test. Use an optimized Wasm build; this
fixture's debug build was rejected by the Wasmtime compiler and is not validated.

`--dialog-replies` sends three official Java codec fixtures through the real TCP
connection. The Rust handler checks the complete NBT bytes or absence of a
payload. This checks reply framing and plugin delivery; it does not display a UI.

`--forms` adds Java and Bedrock players whose names start with `Form`. The fixture
opens a simple form, a modal, a custom form containing every supported input, and
a final form to dismiss. It checks the same four responses in Rust, including
Unicode text, and opens each next form from inside the response callback. Each
open also checks the busy error. The protocol clients send wrong IDs, choices,
types and replays; those must not produce extra callbacks. These are packet and
runtime checks, not a claim about the rendered Windows Bedrock interface.

`--models` adds an owner and late watchers on both editions. The Rust fixture
checks rejected inputs, spawn cancellation and shared-resource casts, then
creates, scales, moves and removes a model while packet observers stay active.
The harness uses different native and Java model names, validates the native
actor registry, and checks the retained UUID and transformation after a normal
stop and restart. These fixture actions are not engine commands.

`--packet-edits` sends a sound and named stops from a join callback, then changes
the outgoing packet ID and payload, cancels a marked stop, and leaves a final
sentinel untouched. Independent Java and Bedrock decoders check the exact result
and order. The previous current-client observer path fails this check because
it discards returned edits.

## Unsigned Wasm policy

Run the policy test with the same unsigned component and a server built from the same revision.

```sh
python3 tests/interop/plugin_policy.py /path/to/sculith \
  tests/interop/plugin/target/wasm32-wasip2/release/sculith_wasm_audio_probe.wasm
```

The test starts an isolated flat world with both game listeners disabled. It checks eight combinations of signature verification, the server default and the plugin override. Each case checks the initial load, a console load and the list of active plugins. The test checks that the compiled component keeps the same file identity, size and modification time across all eight cases.

## Command suggestions during Wasm reload

Build the server and Wasm component first. From the repository root, run the following checks with the Go version in `tests/interop/bedrock/go.mod`.

```sh
out=$(mktemp -d)
(
  cd tests/interop/bedrock
  go build -mod=readonly -o "$out/catalog-2225" ./cmd/catalog
  cd protocol-2259
  go build -mod=readonly -o "$out/catalog-2259" ../cmd/catalog
)
wasm=tests/interop/plugin/target/wasm32-wasip2/release/sculith_wasm_audio_probe.wasm
for version in 777 778; do
  python3 tests/interop/plugin_catalog.py target/release/sculith "$wasm" --protocol "$version"
done
TOKIO_WORKER_THREADS=1 python3 tests/interop/plugin_catalog.py target/release/sculith \
  "$wasm" --protocol 777 --bedrock "$out/catalog-2225" --bedrock-protocol 2225 --check-idle
TOKIO_WORKER_THREADS=1 python3 tests/interop/plugin_catalog.py target/release/sculith \
  "$wasm" --protocol 778 --bedrock "$out/catalog-2259" --bedrock-protocol 2259 --check-idle
```

The Bedrock check connects an operator, a regular member and a Java observer to a fresh server. It checks both command enums as a pair during load and unload, rejects contradictory suggestions, then verifies permission revocation. Both Bedrock clients must still receive the final game mode change.

With `--check-idle`, both Bedrock clients answer the server's latency requests
and wait 11.25 seconds without sending commands before the final game mode
change. A silent observer would otherwise hit the server's ten-second timeout
during a slow Wasm load. The check requires a reply from each client and the
final packet on both connections.

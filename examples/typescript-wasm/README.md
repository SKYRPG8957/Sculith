# TypeScript Wasm plugin example

A small TypeScript plugin using the stable Sculith `sculith:plugin@0.1.0` WIT
world. Its one handler sends a private system welcome on a non-cancelled player
join. It does not change the server's join message, request permissions, register
commands, use the network or store player data.

Generate types from the repository's actual WIT rather than maintaining a
parallel TypeScript interface. Node 24+ is a **build** requirement, not an
in-server JavaScript runtime. The result is a Wasm component, not a .ts or .js
file the server can load directly.

```sh
cd examples/typescript-wasm
npm ci --ignore-scripts
npm run check
npm test
npm run build
```

Copy `dist/welcome.wasm` into a **test server's** `plugins/` directory and
start Sculith. Join with Java or Bedrock and look for the additional private
welcome; the normal announcement should still be intact. The example does not
require the experimental v0.2 host. Use only this component on a test server
before adding it to your normal plugin set.

`npm test` runs the real TypeScript entry point under Node with a narrow WIT
text/player fixture. Strict type checking uses generated WIT declarations,
including the full export contract. Neither check alone proves that the
component can load in a live Sculith instance. When building in a sandbox
with a read-only home, set `XDG_CACHE_HOME` to a writable directory before
running a StarlingMonkey/Wizer build. The example's default QuickJS backend does not use Wizer.

See the [Jco component guide](https://bytecodealliance.github.io/jco/creating-new-js-components.html).
This example is licensed MIT OR Apache-2.0, like the Sculith plugin SDK.

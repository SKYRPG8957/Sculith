# Sculith Python welcome plugin

A minimal Python component targeting Sculith's synchronous `sculith:plugin@0.1.0`
WIT world. It requests no permissions, subscribes to player joins, and shows
a private action-bar greeting without replacing the default join announcement.
Its generated binding types come directly from the repository's WIT, rather
than from a separate Python-only schema. Edits to `welcome.py` are guest code,
not server patches.

## Build and verify

Run from the repository root (Python 3.12 tested):

```sh
python3 -m venv examples/python-welcome/.venv
. examples/python-welcome/.venv/bin/activate
pip install -r examples/python-welcome/requirements-test.txt
componentize-py -d crates/sculith-plugin-wit/v0.1 -w plugin \
  bindings examples/python-welcome/bindings
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=examples/python-welcome/bindings \
  python -m unittest discover -s examples/python-welcome
componentize-py -d crates/sculith-plugin-wit/v0.1 -w plugin \
  componentize --target wasm32-wasip2 -p examples/python-welcome welcome \
  -o examples/python-welcome/python-welcome.wasm
python examples/python-welcome/check_component.py examples/python-welcome/python-welcome.wasm
```

The callback tests use generated Python bindings and substitute host resources.
The component smoke test runs the actual compiled guest and checks that it can
initialize and return its metadata in a standalone Wasmtime linker. The
smoke test stubs unbound imports and does not exercise Sculith's strict plugin
linker, authorization checks, or delivery to real clients. In particular,
componentize-py 0.26 can emit its own init type import and top-level resource
aliases. Do not assume a successful build is proof the unmodified server accepts
the resulting component. No v0.2 or WASI Preview 3 compatibility is asserted.

This example is licensed MIT OR Apache-2.0, like the upstream plugin SDK and WIT.

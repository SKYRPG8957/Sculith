# SPDX-License-Identifier: MIT OR Apache-2.0
"""Instantiate the built guest in a standalone Wasmtime ABI smoke test."""

import argparse
from pathlib import Path

import wasmtime
from wasmtime import component


def check(path: Path) -> None:
    config = wasmtime.Config()
    config.wasm_component_model = True
    config.wasm_exceptions = True
    engine = wasmtime.Engine(config)
    guest = component.Component.from_file(engine, path)
    metadata_name = "sculith:plugin/metadata@0.1.0"
    expected_exports = {"init-plugin", "on-load", "on-unload", "handle-event", metadata_name}
    if missing := expected_exports.difference(guest.type.exports(engine)):
        raise RuntimeError(f"Missing WIT exports: {sorted(missing)}")
    if any(
        name.startswith("wasi:") and "@0.3." in name for name in guest.type.imports(engine)
    ):
        raise RuntimeError("The v0.1 host does not support WASI Preview 3")

    linker = component.Linker(engine)
    linker.add_wasip2()
    # The metadata path does not call any Sculith host functions. Stubs make
    # accidental host calls fail; they are not server ABI verification.
    linker.define_unknown_imports_as_traps(guest)
    store = wasmtime.Store(engine)
    store.set_wasi(wasmtime.WasiConfig())
    instance = linker.instantiate(store, guest)

    init = instance.get_func(store, "init-plugin")
    metadata = instance.get_export_index(store, metadata_name)
    if init is None or metadata is None:
        raise RuntimeError("Guest initialization or metadata export missing")
    init(store)
    init.post_return(store)

    metadata_function = instance.get_export_index(store, "get-metadata", metadata)
    get_metadata = instance.get_func(store, metadata_function) if metadata_function else None
    if get_metadata is None:
        raise RuntimeError("Expected get-metadata")
    result = get_metadata(store)
    get_metadata.post_return(store)
    if (result.name, result.version, result.dependencies, result.permissions) != (
        "python-welcome", "0.1.0", [], [],
    ):
        raise RuntimeError(f"Unexpected guest metadata: {vars(result)}")
    print("Python component initialized; metadata returned without privileged host calls.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("component", type=Path)
    check(parser.parse_args().component)

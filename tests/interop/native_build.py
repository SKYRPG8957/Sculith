"""Check the native loader with a matching plugin and incompatible build markers."""

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile
from unittest.mock import patch

from prepare_flat import running, wait
from shared_resources import write_engine_settings


def fixture(folder, name, version, include_build):
    # An incompatible plugin must be rejected before any Rust binding is requested.
    source = f'#[unsafe(no_mangle)] pub static SCULITH_API_VERSION: u32 = {version};\n'
    if include_build:
        source += '#[unsafe(no_mangle)] pub extern "C" fn sculith_native_build_id() -> u64 { 0 }\n'
    subprocess.run(
        ["rustc", "--edition=2024", "--crate-type=cdylib", "--crate-name", name,
         "--out-dir", str(folder), "-"],
        input=source, text=True, check=True,
    )


def verify(server, plugin, root, version):
    plugins = root / "plugins"
    plugins.mkdir()
    (plugins / plugin.name).symlink_to(plugin.resolve(strict=True))
    fixture(plugins, "old_api", version - 1, True)
    fixture(plugins, "missing_build", version, False)
    fixture(plugins, "other_build", version, True)
    write_engine_settings(root / "server.properties", {
        ("", "allow_nether"): "false",
        ("", "allow_end"): "false",
        ("networking.java", "enabled"): "false",
        ("networking.bedrock", "enabled"): "false",
        ("world", "generator"): '"flat"',
        ("update_checker", "enabled"): "false",
        ("logging", "color"): "false",
        ("plugins.overrides.sculith-interop-connections", "allow_unsigned"): "true",
    })
    fence = root / "fence"
    fence.mkdir()
    log = root / "server.log"
    with patch.dict(os.environ, SCULITH_INTEROP_RECONNECT_FENCE=str(fence)):
        with running(server, root, log) as process:
            wait(process, log, "PROBE_RECONNECT_FENCE_READY")
    lines = [line for line in log.read_text().splitlines() if "Failed to load plugin" in line]
    reasons = {
        "old_api": "Plugin API version mismatch",
        "missing_build": "Native plugin has no build ID",
        "other_build": "Native plugin build mismatch",
    }
    if len(lines) != len(reasons) or any(
            not any(name in line and reason in line for line in lines)
            for name, reason in reasons.items()):
        raise AssertionError(lines)
    print(f"NATIVE_BUILD_PASS api={version} matched=1 incompatible={len(lines)} save_and_stop=true")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("plugin", type=Path)
    args = parser.parse_args()
    module = Path(__file__).resolve().parents[2] / "crates/sculith-core/src/plugin/mod.rs"
    api = re.search(r"pub const PLUGIN_API_VERSION: u32 = (\d+);", module.read_text())
    if not api:
        raise ValueError("cannot find current native plugin API version")
    with tempfile.TemporaryDirectory(prefix="sculith-native-build-") as folder:
        verify(args.server, args.plugin, Path(folder), int(api[1]))

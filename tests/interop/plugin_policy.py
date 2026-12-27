"""Check unsigned Wasm policy at startup and on a live reload of the same file."""

import argparse
from pathlib import Path
import tempfile

from prepare_flat import command, running, wait
from shared_resources import write_engine_settings

NAME = "sculith-wasm-audio-probe"
FILE = "Probe File.wasm"
DENIED = "is unsigned or invalid and allow_unsigned is disabled"


def check_case(server, wasm, root, verify, default, override):
    allowed = default if override is None else override
    settings = {
        ("", "allow_nether"): "false", ("", "allow_end"): "false",
        ("", "allow_chat_reports"): "false", ("world", "generator"): '"flat"',
        ("networking.java", "enabled"): "false", ("networking.bedrock", "enabled"): "false",
        ("networking.java", "online_mode"): "false", ("networking.bedrock", "online_mode"): "false",
        ("networking.java.authentication", "enabled"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.lan_broadcast", "enabled"): "false", ("update_checker", "enabled"): "false",
        ("commands", "log_console"): "true", ("logging", "color"): "false",
        ("plugins", "hot_reload"): "false", ("plugins", "verify_signatures"): str(verify).lower(),
        ("plugins", "allow_unsigned"): str(default).lower(),
    }
    if override is not None:
        settings[(f"plugins.overrides.{NAME}", "allow_unsigned")] = str(override).lower()
    write_engine_settings(root / "server.properties", settings)
    log = root / "server.log"
    with running(server, root, log) as process:
        def issue(line, marker):
            start = log.stat().st_size
            command(process, line)
            wait(process, log, marker, start)

        count = f"Plugins ({int(allowed)}):"
        issue("plugin list", count)
        if allowed:
            issue(f"plugin unload {NAME}", f"Plugin {NAME} unloaded successfully")
            issue("plugin list", "Plugins (0):")
        issue(f'plugin load "{FILE}"', f"Plugin {NAME} loaded successfully" if allowed else DENIED)
        issue("plugin list", count)

    text = log.read_text(encoding="utf-8", errors="replace")
    if text.count("PROBE_LOADED") != 2 * int(allowed) or text.count(DENIED) != 2 * int(not allowed):
        raise RuntimeError(f"unexpected policy decision\n{text[-2048:]}")
    if text.count("is unsigned. Unsigned plugins may come from untrusted sources.") != 2 * int(verify):
        raise RuntimeError(f"unexpected eager signature checks\n{text[-2048:]}")
    if (root / "plugins" / FILE).read_bytes() != wasm:
        raise RuntimeError("test plugin changed")
    print(f"PLUGIN_POLICY_PASS verify={verify} default={default} override={override} allowed={allowed}",
          flush=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("server", type=Path)
    cli.add_argument("wasm", type=Path, help="unsigned tests/interop/plugin release component")
    args = cli.parse_args()
    wasm = args.wasm.read_bytes()
    if NAME.encode() not in wasm or b"PROBE_LOADED" not in wasm:
        cli.error("expected tests/interop/plugin")
    with tempfile.TemporaryDirectory(prefix="plugin-policy-") as directory:
        root = Path(directory)
        (root / "plugins").mkdir()
        (root / "plugins" / FILE).write_bytes(wasm)
        # Deliberately reuse the compiled cache across opposite policies.
        compiled = None
        for verify in (True, False):
            for default, override in ((False, None), (True, None), (True, False), (False, True)):
                check_case(args.server, wasm, root, verify, default, override)
                artifacts = list((root / "plugins" / "cache").glob("*.cwasm"))
                if len(artifacts) != 1:
                    raise RuntimeError(f"expected one compiled component, found {len(artifacts)}")
                stat = artifacts[0].stat()
                current = (artifacts[0].name, stat.st_ino, stat.st_mtime_ns, stat.st_size)
                if not stat.st_size or (compiled is not None and current != compiled):
                    raise RuntimeError("compiled component was empty or replaced between policy checks")
                compiled = current
        print("PLUGIN_POLICY_CACHE_PASS cases=8", flush=True)


if __name__ == "__main__":
    main()

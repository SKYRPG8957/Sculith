"""Packet tables and edition-specific registry IDs used by the loopback Java clients."""
import json

from shared_resources import PACKETS, ROOT


VERSIONS = {777: "26.3", 778: "26.4", 779: "26.4.1"}
PACKETS_26_4 = json.loads((ROOT / "assets/java/26_4_packets.json").read_text(encoding="utf-8"))
PROFILES = {
    777: PACKETS,
    778: PACKETS_26_4,
    779: PACKETS_26_4,
}
REGISTRIES = json.loads((ROOT / "assets/java/26_4_registries.json").read_text(encoding="utf-8"))


def wire_id(protocol, registry, canonical):
    if protocol == 777:
        return canonical
    if protocol in (778, 779):
        for first, last, target in REGISTRIES[registry]:
            if first <= canonical <= last:
                return target + canonical - first
    raise ValueError(f"No {registry} mapping for ID {canonical} in protocol {protocol}")

"""Run two Bedrock viewers on a private flat world, optionally alongside Java."""
import json
import subprocess

from java_native import setup
from prepare_flat import wait
from shared_resources import edition_ports


def start_world(root, *, java=False):
    java_port, port = edition_ports()
    setup(root, java_port, {
        ("networking.java", "enabled"): json.dumps(java),
        ("networking.bedrock", "enabled"): "true",
        ("networking.bedrock", "online_mode"): "false",
        ("networking.bedrock.authentication", "enabled"): "false",
        ("networking.bedrock.nethernet", "address"): json.dumps(f"127.0.0.1:{port}"),
        ("networking.bedrock.nethernet", "external_ip"): '"127.0.0.1"',
        ("networking.lan_broadcast", "enabled"): "false",
        ("networking.bedrock", "view_distance"): "2",
        ("networking.bedrock", "simulation_distance"): "2",
    })
    return java_port, port


def connect_pair(root, port, probes, stack, stage, logs):
    clients = []
    for protocol, probe in probes:
        log = root / f"{stage}-{protocol}.log"
        output = stack.enter_context(log.open("w"))
        client = stack.enter_context(subprocess.Popen(
            [str(probe.resolve()), f"http://127.0.0.1:{port}", f"--{stage}"],
            cwd=root, stdout=output, stderr=subprocess.STDOUT,
        ))
        stack.callback(client.terminate)
        logs.append(log)
        clients.append((client, log, protocol))
    for client, log, _ in clients:
        wait(client, log, "SPAWN ", seconds=20)
    return clients

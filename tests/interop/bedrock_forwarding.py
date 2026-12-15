"""Complete a NetherNet join through a loopback UDP forward, without privileged networking."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import socket
import subprocess
import tempfile
from threading import Event

from prepare_flat import running
from shared_resources import free_port


def relay(sock, server, done):
    """Forward only the test client's datagrams and replies from the configured socket."""
    client = None
    sent = received = 0
    sock.settimeout(0.2)
    while not done.is_set():
        try:
            packet, source = sock.recvfrom(65535)
        except TimeoutError:
            continue
        if source == server:
            if client is not None:
                sock.sendto(packet, client)
                received += 1
        elif source[0] == "127.0.0.1" and (client is None or source == client):
            client = source
            sock.sendto(packet, server)
            sent += 1
    return sent, received


def check(server, probe, protocol):
    with tempfile.TemporaryDirectory() as temp, socket.socket(type=socket.SOCK_DGRAM) as public:
        root = Path(temp)
        # Use a different public IP in one run. Ignoring server-public-ip
        # must fail even when the forwarded port is correct.
        public_ip = "127.0.0.2" if protocol == 2225 else "127.0.0.1"
        advertised = public_ip if protocol == 2225 else "localhost"
        public.bind((public_ip, 0))
        with socket.socket(type=socket.SOCK_DGRAM) as private:
            private.bind(("127.0.0.1", 0))
            upstream = private.getsockname()
        tcp = free_port()
        (root / "server.properties").write_text(
            "config-version=1\nbedrock-enabled=true\nserver-ip=127.0.0.1\n"
            f"server-port={tcp}\nserver-public-ip={advertised}\n"
            f"server-udp-ports={public.getsockname()[1]}:{upstream[1]}\n"
            "online-mode=false\nengine.networking.bedrock.authentication.enabled=false\n"
            "java-enabled=false\nlevel-type=flat\nallow-nether=false\nallow-end=false\n"
            "view-distance=4\ntick-distance=3\n",
            encoding="utf-8",
        )
        with running(server, root, root / "server.log"), ThreadPoolExecutor(max_workers=1) as pool:
            done = Event()
            traffic = pool.submit(relay, public, upstream, done)
            try:
                result = subprocess.run(
                    [str(probe.resolve(strict=True)), f"http://localhost:{tcp}", "--no-pack"],
                    env=dict(os.environ, NO_PROXY="*", no_proxy="*"), cwd=root,
                    check=True, timeout=45, text=True, stdout=subprocess.PIPE,
                )
            finally:
                done.set()
            sent, received = traffic.result()
            if not sent or not received or f"PASS Bedrock {protocol} spawned without a pack" not in result.stdout:
                raise RuntimeError(f"Bedrock {protocol} did not spawn via forwarded UDP ({sent}/{received})")
        print(f"PASS Bedrock {protocol} joined by hostname via forwarded UDP ({sent}/{received})")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server", type=Path)
    parser.add_argument("probe_2225", type=Path)
    parser.add_argument("probe_2259", type=Path)
    args = parser.parse_args()
    check(args.server, args.probe_2225, 2225)
    check(args.server, args.probe_2259, 2259)

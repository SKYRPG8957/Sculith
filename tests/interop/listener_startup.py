"""Check startup on real loopback sockets when a Bedrock transport is unavailable."""
import errno
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile


def reserve_pair():
    # A free TCP port can still be excluded or occupied in the UDP port space.
    for _ in range(16):
        tcp = socket.socket()
        udp = socket.socket(type=socket.SOCK_DGRAM)
        try:
            if os.name == "nt":
                for sock in (tcp, udp):
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
            tcp.bind(("127.0.0.1", 0))
            tcp.listen()
            udp.bind(tcp.getsockname())
            return tcp, udp
        except OSError as exc:
            tcp.close()
            udp.close()
            if (exc.errno not in (errno.EADDRINUSE, errno.EACCES)
                    and getattr(exc, "winerror", None) not in (10048, 10013)):
                raise
    raise RuntimeError("could not reserve a loopback port for TCP and UDP")


def free_java_port():
    with socket.socket() as java:
        java.bind(("127.0.0.1", 0))
        return java.getsockname()[1]


def launch(server, root, port, java_port, bedrock=True, failure=None):
    (root / "server.properties").write_text(
        "level-type=FLAT\nupdate-checks=false\nonline-mode=false\njava-online-mode=false\n"
        f"java-enabled=true\njava-ip=127.0.0.1\njava-port={java_port}\n"
        f"bedrock-enabled={str(bedrock).lower()}\nserver-ip=127.0.0.1\nserver-port={port}\n",
        encoding="ascii",
    )
    process = subprocess.run(
        [server, "--offline"], cwd=root, input="stop\n", timeout=45,
        env=dict(os.environ, RUST_LOG="info", NO_COLOR="1", SCULITH_NO_UPDATE="1"),
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, encoding="utf-8", errors="replace",
    )
    log = process.stdout
    ready = ("Started server;", "Server is now running.")
    signals = ("Bedrock NetherNet signaling is listening", "Bedrock NetherNet ICE is listening")
    if failure:
        assert process.returncode == 1 and failure in log, log
        assert not any(text in log for text in ready + signals), log
        return
    assert process.returncode == 0 and "Completed save!" in log, log
    assert all(text in log for text in ready) and f"127.0.0.1:{java_port}" in log, log
    assert ("Bedrock Edition:" in log) == bedrock, log
    for text in signals:
        assert (f"{text} on 127.0.0.1:{port}" in log) == bedrock, log


def main():
    server = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sculith-listeners-") as directory:
        root = Path(directory)
        tcp, udp = reserve_pair()
        with tcp, udp:
            port = tcp.getsockname()[1]
            java = free_java_port()
            tcp.close()
            launch(server, root, port, java, failure="Failed to bind the Bedrock UDP socket")
        tcp, udp = reserve_pair()
        with tcp, udp:
            port = tcp.getsockname()[1]
            java = free_java_port()
            udp.close()
            launch(server, root, port, java, failure="Failed to start the Bedrock NetherNet endpoint")
            launch(server, root, port, java, bedrock=False)
        key = root / "nethernet-key.der"
        key.write_bytes(b"invalid test key")
        launch(server, root, port, java, failure="Failed to load or create the Bedrock NetherNet identity key")
        assert key.read_bytes() == b"invalid test key"
        key.unlink()
        launch(server, root, port, java)
    print("PASS Bedrock bind errors, Java-only startup, identity key rejection and recovery")


if __name__ == "__main__":
    main()

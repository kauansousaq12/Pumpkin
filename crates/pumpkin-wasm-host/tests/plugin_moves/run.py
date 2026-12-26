"""A plugin that blocks on a player event must be able to move that player itself.

Usage: python3 run.py <path to the pumpkin binary>

Builds the fixture, starts the server, joins with a minimal offline client and waits for every
move to return. A server that stops answering fails on the time limit instead of hanging.
"""

import hashlib
import queue
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
PORT = 25599
NAME = "Mover"
LIMIT = 30


def varint(n):
    n &= 0xFFFFFFFF
    out = bytearray()
    while n > 127:
        out.append(n & 127 | 128)
        n >>= 7
    return bytes(out + bytes([n]))


def string(s):
    return varint(len(s.encode())) + s.encode()


class Client:
    def __init__(self, protocol):
        self.socket = socket.create_connection(("127.0.0.1", PORT), 10)
        self.socket.settimeout(120)
        self.stream = self.socket.makefile("rb")
        self.lock = threading.Lock()
        self.state = "login"
        self.send(0, varint(protocol) + string("127.0.0.1") + struct.pack(">H", PORT) + varint(2))
        uuid = hashlib.md5(b"OfflinePlayer:" + NAME.encode()).digest()
        self.send(0, string(NAME) + uuid)
        threading.Thread(target=self.run, daemon=True).start()

    def send(self, packet, body=b""):
        body = varint(packet) + body
        with self.lock:
            self.socket.sendall(varint(len(body)) + body)

    def number(self, take):
        value = shift = 0
        while True:
            byte = take(1)
            if not byte:
                raise EOFError
            value |= (byte[0] & 127) << shift
            shift += 7
            if byte[0] < 128:
                return value

    def run(self):
        try:
            while True:
                data = self.stream.read(self.number(self.stream.read))
                view = memoryview(data)
                offset = [0]

                def take(n):
                    offset[0] += n
                    return view[offset[0] - n : offset[0]]

                packet = self.number(take)
                self.handle(packet, bytes(view[offset[0] :]))
        except (OSError, EOFError):
            pass

    def handle(self, packet, body):
        if self.state == "login" and packet == 2:
            self.send(3)
            self.state = "config"
            self.send(0, string("en_us") + b"\x08" + varint(0) + b"\1\x7f" + varint(1) + b"\0\1" + varint(0))
        elif self.state == "config":
            if packet == 15:
                self.send(7, varint(0))
            elif packet == 4:
                self.send(4, body)
            elif packet == 3:
                self.send(3)
                self.state = "play"
        elif self.state == "play":
            if packet == 46:  # keep alive
                self.send(28, body)
            elif packet == 74:  # position: confirm it and say the world is loaded
                end = next(i for i, b in enumerate(body) if b < 128) + 1
                self.send(0, body[:end] + body[end : end + 24] + body[end + 48 : end + 56])
                self.send(44)
            elif packet == 12:  # chunk batch finished
                self.send(11, struct.pack(">f", 9))

    def command(self, text):
        self.send(7, string(text))


def main(binary, protocol=779):
    target = HERE.parents[3] / "target"
    subprocess.run(
        ["cargo", "build", "--release", "--target", "wasm32-wasip3", "--target-dir", str(target / "plugin-moves")],
        cwd=HERE,
        check=True,
    )
    server = Path(tempfile.mkdtemp(prefix="plugin-moves-"))
    (server / "plugins").mkdir()
    shutil.copy(target / "plugin-moves/wasm32-wasip3/release/plugin_moves_fixture.wasm", server / "plugins")
    (server / "pumpkin.toml").write_text(
        f'[networking.java]\naddress="127.0.0.1:{PORT}"\nonline_mode=false\nencryption=false\n'
        "[networking.java.compression]\nenabled=false\n"
        "[networking.bedrock]\nenabled=false\n[telemetry]\nenabled=false\n"
    )
    log = server / "run.log"
    with log.open("w") as output:
        child = subprocess.Popen(
            [binary], cwd=server, stdin=subprocess.PIPE, stdout=output, stderr=subprocess.STDOUT
        )

    def wait(marker):
        end = time.time() + LIMIT
        while time.time() < end:
            if marker in log.read_text(errors="replace"):
                print("ok:", marker, flush=True)
                return
            assert child.poll() is None, f"server exited while waiting for {marker!r}"
            time.sleep(0.2)
        raise AssertionError(f"{marker!r} not seen in {LIMIT}s, see {log}")

    def console(line):
        child.stdin.write(line.encode() + b"\n")
        child.stdin.flush()

    try:
        wait("Server is now running")
        client = Client(protocol)
        wait("moves: done inside a blocking event")
        wait("moves: saw teleport")
        time.sleep(2)
        client.command("moves back")
        wait("moves: done from a command")
        client.command("moves again")
        wait("moves: saw respawn")
        wait("moves: done respawning")
        console("list")
        wait(f"players online: {NAME}")
    finally:
        child.kill()
        child.wait()
    shutil.rmtree(server, ignore_errors=True)
    print("passed")


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()))

#!/usr/bin/env python3
"""Check a worker executable's share submissions against Python SHA-256."""

import argparse
import base64
import hashlib
import json
import shlex
import socket
import struct
import subprocess
import tempfile
import time
import uuid
from collections import Counter
from contextlib import ExitStack
from pathlib import Path


SUBPROTOCOL = "mfc-work-v2"
WEBSOCKET_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_NONCE = (1 << 64) - 1
MAX_TARGET = (1 << 256) - 1


def digest(pre_hash, nonce):
    return int.from_bytes(hashlib.sha256(pre_hash + struct.pack("<Q", nonce)).digest(), "big")


def fixtures():
    pre_hash = hashlib.sha256(b"mfchain-worker-fixed-target").digest()
    yield "zero target", pre_hash, 19, 257, 0
    yield "all valid", pre_hash, 311, 32, MAX_TARGET
    yield "sparse across 32-bit nonce boundary", pre_hash, (1 << 32) - 65_537, 131_105, (1 << 246) - 1
    yield "sparse through maximum nonce", pre_hash, MAX_NONCE - 514, 515, (1 << 251) - 1

    # Construct targets with an equal prefix to exercise every digest word.
    for index, focus in enumerate((11, 0x102030405060708, (1 << 32) + 7, MAX_NONCE)):
        pre_hash = hashlib.sha256(f"mfchain-worker-boundary:{index}".encode()).digest()
        hash_value = digest(pre_hash, focus)
        first = max(0, focus - 11) if focus != MAX_NONCE else MAX_NONCE - 63
        yield f"vector {index}: equal", pre_hash, first, 64, hash_value
        for word in range(8):
            step = 1 << (32 * (7 - word))
            # Avoid carry or borrow into the preceding word.
            value = (hash_value // step) & 0xFFFFFFFF
            if value < 0xFFFFFFFF:
                yield f"vector {index}: below target at word {word + 1}", pre_hash, first, 64, hash_value + step
            if value > 0:
                yield f"vector {index}: above target at word {word + 1}", pre_hash, first, 64, hash_value - step


class TestSocket:
    """The loopback server only needs unfragmented text and ping/pong frames."""

    def __init__(self, conn, stream):
        self.conn = conn
        self.stream = stream
        if stream.readline(4096) != b"GET /v1/work HTTP/1.1\r\n":
            raise RuntimeError("Invalid WebSocket request line")
        headers = {}
        while (line := stream.readline(4096)) != b"\r\n":
            if not line or b":" not in line:
                raise RuntimeError("Incomplete WebSocket handshake")
            name, value = line.decode("ascii").split(":", 1)
            headers[name.lower()] = value.strip()
        if SUBPROTOCOL not in headers.get("sec-websocket-protocol", "").replace(" ", "").split(","):
            raise RuntimeError(f"Worker did not request {SUBPROTOCOL}")
        key = headers["sec-websocket-key"]
        accept = base64.b64encode(hashlib.sha1((key + WEBSOCKET_GUID).encode()).digest()).decode()
        conn.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                      "Connection: Upgrade\r\n"
                      f"Sec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Protocol: {SUBPROTOCOL}\r\n\r\n").encode())

    def frame(self, opcode, payload):
        length = len(payload)
        header = bytes((0x80 | opcode, length)) if length < 126 else struct.pack("!BBH", 0x80 | opcode, 126, length)
        self.conn.sendall(header + payload)

    def send(self, message):
        self.frame(1, json.dumps(message).encode())

    def read(self, size):
        value = self.stream.read(size)
        if len(value) != size:
            raise RuntimeError("Worker closed the WebSocket early")
        return value

    def receive(self, deadline):
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Worker did not finish the job")
            self.conn.settimeout(remaining)
            flags, length = self.read(2)
            if flags not in (0x81, 0x88, 0x89, 0x8A) or not length & 0x80:
                raise RuntimeError("Unsupported or unmasked worker frame")
            length &= 0x7F
            if length == 127:
                raise RuntimeError("Oversized worker frame")
            if length == 126:
                length = int.from_bytes(self.read(2), "big")
            mask = self.read(4)
            payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(self.read(length)))
            if flags == 0x81:
                return json.loads(payload)
            if flags == 0x88:
                raise RuntimeError("Worker sent a WebSocket close frame before completing the job")
            if flags == 0x89:
                self.frame(10, payload)


def check_fixtures(server):
    tested = hashes = valid = missed = false = duplicates = 0
    for job_id, (label, pre_hash, first, count, target) in enumerate(fixtures(), 1):
        last = first + count - 1
        expected = {nonce for nonce in range(first, last + 1) if digest(pre_hash, nonce) <= target}
        target_hex = f"0x{target:064x}"
        server.send({"type": "job", "jobId": job_id, "blockHeight": job_id,
                     "template": {"bestHash": "0x" + "00" * 32, "preHash": "0x" + pre_hash.hex(),
                                  "target": target_hex, "notBefore": 0},
                     "nonce": {"start": str(first), "endInclusive": str(last)}, "shareTarget": target_hex})
        deadline = time.monotonic() + 20
        actual = Counter()
        stats = None
        try:
            while True:
                message = server.receive(deadline)
                if message.get("jobId") != job_id:
                    raise RuntimeError(f"Message for unexpected job: {message}")
                if message["type"] == "submit_share":
                    nonce = int(message["nonce"])
                    actual[nonce] += 1
                elif message["type"] == "job_stats" and stats is None:
                    stats = message["hashes"]
                elif message["type"] == "next_range":
                    break
                else:
                    raise RuntimeError(f"Unexpected worker message: {message}")
        except (OSError, RuntimeError) as error:
            raise RuntimeError(f"{label}: {error}; completed {tested} jobs, received {len(actual)}/{len(expected)} expected shares in this job") from error
        if stats != count:
            raise RuntimeError(f"{label}: reported {stats} processed nonces, expected {count}")
        missing = expected - actual.keys()
        extra = actual.keys() - expected
        repeated = sum(repeats - 1 for repeats in actual.values())
        if missing or extra or repeated:
            print(f"FAIL {label}: missing={len(missing)}, false={len(extra)}, duplicate={repeated}")
        tested += 1
        hashes += count
        valid += len(expected)
        missed += len(missing)
        false += len(extra)
        duplicates += repeated
    print(f"{tested} jobs, {hashes:,} nonces, {valid:,} expected shares; "
          f"missed={missed}, false={false}, duplicate={duplicates}")
    return int(bool(missed or false or duplicates))


def launch_command(exe, args, port, stack):
    flags = ["-pool", f"ws://127.0.0.1:{port}/v1/work", "-name", "local-pow-test", "-wallet", "0x" + "11" * 32]
    flags += ["-threads", str(args.threads)] if args.backend == "cpu" else ["-device", str(args.device)]
    if getattr(args, "cpu_hash", None) is not None:
        flags.extend(["-cpu-hash", args.cpu_hash])
    if not args.adb:
        return [str(exe), *flags]

    adb = ["adb", "-s", args.adb]
    remote = "/data/local/tmp/mfc-pow-test-" + uuid.uuid4().hex
    port_spec = f"tcp:{port}"
    subprocess.run([*adb, "reverse", "--no-rebind", port_spec, port_spec], check=True)
    stack.callback(subprocess.run, [*adb, "reverse", "--remove", port_spec], timeout=10)
    # The PID is from this test's unique remote file. Clean up only our process and files.
    cleanup = f'test ! -s {remote}.pid || kill "$(cat {remote}.pid)" 2>/dev/null; rm -f {remote} {remote}.pid'
    stack.callback(subprocess.run, [*adb, "shell", cleanup], timeout=10)
    subprocess.run([*adb, "push", str(exe), remote], check=True)
    subprocess.run([*adb, "shell", "chmod", "700", remote], check=True)
    return [*adb, "shell", f"echo $$ > {remote}.pid && exec {shlex.join([remote, *flags])}"]


def wait_for_worker(listener, process):
    listener.settimeout(0.25)
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"Worker exited before connecting ({process.returncode})")
        try:
            return listener.accept()[0]
        except TimeoutError:
            pass
    raise TimeoutError("Worker did not connect to the local test server")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--backend", choices=("cpu", "amd", "nvidia", "metal"), default="cpu")
    parser.add_argument("--threads", type=int, default=2, help="CPU worker threads (default: 2)")
    parser.add_argument("--cpu-hash", choices=("auto", "sha2", "prefix8"), help="override the worker's CPU hash mode")
    parser.add_argument("--device", type=int, default=0, help="GPU index")
    parser.add_argument("--adb", metavar="SERIAL", help="run an Android executable on this ADB device")
    args = parser.parse_args()
    if args.cpu_hash is not None and args.backend != "cpu":
        parser.error("--cpu-hash requires the CPU backend")
    if not 1 <= args.threads <= 256:
        parser.error("threads must be 1..256")
    exe = args.executable.resolve(strict=True)
    with ExitStack() as stack:
        listener = stack.enter_context(socket.create_server(("127.0.0.1", 0)))
        log = stack.enter_context(tempfile.TemporaryFile(mode="w+b"))
        command = launch_command(exe, args, listener.getsockname()[1], stack)
        process = stack.enter_context(subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT))
        print(f"Testing {args.backend} worker: {exe}", flush=True)
        try:
            with wait_for_worker(listener, process) as conn:
                conn.settimeout(10)
                with conn.makefile("rb") as stream:
                    return check_fixtures(TestSocket(conn, stream))
        except (OSError, RuntimeError, ValueError, KeyError) as error:
            print(f"FAIL: {error}")
            log.seek(0)
            print(log.read().decode(errors="replace")[-4000:])
            return 1
        finally:
            if process.poll() is None:
                process.kill()


if __name__ == "__main__":
    raise SystemExit(main())

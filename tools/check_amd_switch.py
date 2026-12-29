#!/usr/bin/env python3
"""Exercise AMD job changes, idle, range tails and reconnects on loopback."""

import argparse
import math
import os
import queue
import re
import socket
import subprocess
import tempfile
import threading
import time
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path

from check_worker_pow import MAX_NONCE, MAX_TARGET, TestSocket, digest, wait_for_worker


SWITCHES = 60
RANGE = 1 << 40
PAUSE_TEST_BATCH = 1 << 22
TIMING = re.compile(r"AMD_TIMING job=(\d+) switch_us=(\d+) wait_us=(\d+)")


@dataclass(frozen=True)
class Job:
    number: int
    first: int
    count: int
    target: int

    @property
    def prefix(self):
        # Each pair of jobs changes the threshold without changing the template.
        return (self.number // 2).to_bytes(32, "big")

    def message(self):
        zero = "0x" + "00" * 32
        return {"type": "job", "jobId": self.number, "blockHeight": self.number // 2,
                "template": {"bestHash": zero, "preHash": "0x" + self.prefix.hex(),
                             "target": zero, "notBefore": 0},
                "nonce": {"start": str(self.first), "endInclusive": str(self.first + self.count - 1)},
                "shareTarget": f"0x{self.target:064x}"}


@contextmanager
def session(listener, process, read_timeout=15):
    # Timestamp deliveries independently of the thread issuing replacements.
    with wait_for_worker(listener, process) as conn, conn.makefile("rb") as stream:
        conn.settimeout(10)
        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        server = TestSocket(conn, stream)
        inbox = queue.Queue()

        def receive():
            try:
                while True:
                    message = server.receive(time.monotonic() + read_timeout)
                    inbox.put((time.perf_counter(), message))
            except Exception as exc:
                inbox.put((time.perf_counter(), exc))

        reader = threading.Thread(target=receive, daemon=True)
        reader.start()
        try:
            yield server, inbox
        finally:
            with suppress(OSError):
                conn.shutdown(socket.SHUT_RDWR)
            reader.join(timeout=2)


def finish(server, inbox, job, replacement=None, after=0, timeout=10, cancellation_times=None):
    """Require a single stats frame and a continuation only on exhaustion."""
    seen = set()
    late = 0
    # On Python 3.12 for Windows monotonic() can tick every 15.625 ms.
    # Keep the socket API's own monotonic deadline, use QPC for timings.
    change_at = time.perf_counter() + after
    replaced_at = None
    deadline = change_at + timeout
    while True:
        # Acknowledge shares while work is still active. Holding all replies
        # until replacement would measure TCP buffering on the test server.
        if replacement is not None and time.perf_counter() >= change_at:
            replaced_at = time.perf_counter()
            server.send(replacement)
            replacement = None
        wake = deadline if replacement is None else change_at
        try:
            received, msg = inbox.get(timeout=max(0, wake - time.perf_counter()))
        except queue.Empty:
            if replacement is not None:
                continue
            raise TimeoutError(f"Job {job.number} did not finish") from None
        if isinstance(msg, Exception):
            raise msg
        if msg["jobId"] != job.number:
            raise RuntimeError(f"Expected job {job.number}, got {msg}")
        if msg["type"] == "job_stats":
            hashes = msg["hashes"]
            minimum = 0 if cancellation_times is not None else 1
            if not minimum <= hashes <= job.count or msg["elapsedMs"] < 1:
                raise RuntimeError(f"Invalid statistics: {msg}")
            if any(nonce >= job.first + hashes for nonce in seen):
                raise RuntimeError(f"Job {job.number} reported a share beyond completed work")
            if replaced_at is not None:
                if cancellation_times is not None:
                    cancellation_times.append((received - replaced_at) * 1000)
                if hashes == job.count:
                    raise RuntimeError(f"Job {job.number} unexpectedly exhausted")
                return len(seen), late, hashes
            if hashes != job.count or (job.target == MAX_TARGET and len(seen) != hashes):
                raise RuntimeError(f"Incomplete job: {msg}, {len(seen)} shares")
            _, request = inbox.get(timeout=5)
            if request != {"type": "next_range", "jobId": job.number}:
                raise RuntimeError(f"Expected next_range for job {job.number}, got {request}")
            return len(seen), late, hashes
        if msg["type"] != "submit_share":
            raise RuntimeError(f"Unexpected message: {msg}")
        nonce = int(msg["nonce"])
        if not job.first <= nonce < job.first + job.count or nonce in seen or digest(job.prefix, nonce) > job.target:
            raise RuntimeError(f"Invalid or repeated share: {msg}")
        seen.add(nonce)
        stale = replaced_at is not None and received >= replaced_at
        late += int(stale)
        outcome = ({"status": "rejected", "reason": "stale_job"} if stale else
                   {"status": "accepted", "meetsNetworkTarget": False})
        server.send({"type": "share_result", "jobId": job.number, "nonce": str(nonce), "outcome": outcome})


def check_block_on_replacement(server, inbox, number):
    """Change difficulty with a known block still in the dense final batch."""
    old = Job(number, 0, 1 << 17, MAX_TARGET)
    block = min(range(old.count), key=lambda n: digest(old.prefix, n))
    target = digest(old.prefix, block)
    new = Job(number + 1, old.count, 17, target)
    assert old.prefix == new.prefix
    previous, replacement = old.message(), new.message()
    previous["template"]["target"] = replacement["template"]["target"] = f"0x{target:064x}"
    server.send(previous)
    seen = set()
    while True:
        _, msg = inbox.get(timeout=10)
        if isinstance(msg, Exception):
            raise msg
        if msg["jobId"] != old.number:
            raise RuntimeError(f"Old and new jobs mixed: {msg}")
        if msg["type"] == "job_stats":
            if msg["hashes"] != old.count or block not in seen:
                raise RuntimeError(f"Missing block or incorrect count during replacement: {msg}")
            break
        if msg["type"] != "submit_share":
            raise RuntimeError(f"Unexpected frame before old job stats: {msg}")
        nonce = int(msg["nonce"])
        if nonce in seen or not 0 <= nonce < old.count:
            raise RuntimeError(f"Duplicate or invalid share during replacement: {msg}")
        if not seen:
            server.send(replacement)
        seen.add(nonce)
    finish(server, inbox, new)
    print(f"Block solution delivered once under original job ID during difficulty change "
          f"({len(seen)} shares delivered from a dense batch of {old.count})")


def exercise(listener, process, pause_test):
    with session(listener, process, read_timeout=35 if pause_test else 15) as (server, inbox):
        previous = Job(1, 0, RANGE, 0)
        server.send(previous.message())
        shares = late = 0
        # At 1% allow the first ADL readings and several full work/pause cycles.
        warmup = 8 if pause_test else 2.5
        cancellations = [] if pause_test else None
        interrupted = []
        for number in range(2, SWITCHES + 2):
            job = Job(number, number * RANGE, RANGE, MAX_TARGET >> (20 + number % 2))
            delay = warmup if previous.number == 1 else (25 + (previous.number * 7) % 19) / 1000
            count, stale, hashes = finish(server, inbox, previous, job.message(), delay,
                                          cancellation_times=cancellations)
            if previous.number == 1:
                if pause_test and hashes < 3 * PAUSE_TEST_BATCH:
                    raise RuntimeError(f"Fewer than three full batches during warmup: {hashes} hashes")
            else:
                interrupted.append(hashes)
            shares += count
            late += stale
            previous = job

        count, stale, hashes = finish(server, inbox, previous, {"type": "idle"}, 0.035,
                                      cancellation_times=cancellations)
        interrupted.append(hashes)
        if pause_test:
            # One early launch can preempt the current pause. Later switches
            # must retire old jobs promptly without erasing the duty budget.
            singles = interrupted.count(PAUSE_TEST_BATCH)
            if not 0 < singles < SWITCHES // 2 or singles + interrupted.count(0) != SWITCHES:
                raise RuntimeError(f"Unexpected duty pacing during replacements: {interrupted}")
            p95 = sorted(cancellations)[math.ceil(len(cancellations) * .95) - 1]
            print(f"1% load: {singles} of {SWITCHES} short jobs dispatched, "
                  f"replacement to previous job stats p95={p95:.3f} ms")
            if p95 > 50:
                raise RuntimeError("Cancellation stalled on the long duty pause")
        shares += count
        late += stale
        if not shares:
            raise RuntimeError("No shares during threshold changes")
        print(f"Interrupted jobs: {shares} verified shares, {late} received after replacement/Idle "
              f"({late / shares:.2%} on loopback)", flush=True)
        time.sleep(0.1)

        # End one partial batch exactly at u64::MAX, then drain more than a full share channel.
        tail = Job(SWITCHES + 2, MAX_NONCE - (1 << 23) - 16, (1 << 23) + 17, 0)
        server.send(tail.message())
        # Two intentional pauses may precede the final 17 nonces at 1% load.
        finish(server, inbox, tail, timeout=30 if pause_test else 10)
        time.sleep(0.05)
        burst = Job(tail.number + 1, 0, 513, MAX_TARGET)
        server.send(burst.message())
        finish(server, inbox, burst)
        server.send(Job(burst.number + 1, 0, RANGE, 0).message())
        time.sleep(0.1)

    # Drop the connection during live work. The normal first retry delay is 10 seconds.
    with session(listener, process) as (server, inbox):
        final = Job(burst.number + 2, MAX_NONCE - 30, 31, MAX_TARGET)
        server.send(final.message())
        finish(server, inbox, final)
        check_block_on_replacement(server, inbox, final.number + 1)
        try:
            extra = inbox.get(timeout=0.1)
        except queue.Empty:
            return
        raise RuntimeError(f"Unexpected message after exhaustion: {extra}")


def report(log, pause_test):
    rows = {}
    for number, switch, wait in TIMING.findall(log):
        if int(number) in rows:
            raise RuntimeError(f"Repeated start of job {number}")
        rows[int(number)] = int(switch), int(wait)
    samples = sorted(rows[i][0] for i in range(2, SWITCHES + 2) if i in rows or not pause_test)
    wait = rows[SWITCHES + 3][1]
    if wait < 40_000:
        raise RuntimeError(f"Expected a range wait of about 50 ms, got {wait} us")
    p95 = samples[math.ceil(len(samples) * .95) - 1]
    print(f"{SWITCHES} replacements, {len(samples)} launches, receive to first dispatch (ms): "
          f"p50={samples[math.ceil(len(samples) * .50) - 1] / 1000:.3f}, "
          f"p95={p95 / 1000:.3f}, max={samples[-1] / 1000:.3f}")
    if pause_test:
        print(f"1% load: first replacement dispatched in {rows[2][0]/1000:.3f} ms")
        if rows[2][0] > 10_000:
            raise RuntimeError("The first replacement failed to interrupt the duty pause within 10 ms")
    print(f"NextRange wait={wait / 1000:.3f} ms (50 ms injected). Idle, tail, burst and reconnect passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--gpu-batch", help="auto or fixed nonce count; omit to test the default")
    parser.add_argument("--gpu-load", type=int, help="GPU duty percentage; use 1 with --gpu-batch 4194304 "
                                                     "for the RX 480 pause interruption check")
    parser.add_argument("--max-temp", help="GPU temperature limit in Celsius or off")
    args = parser.parse_args()
    pause_test = args.gpu_load == 1 and args.gpu_batch == str(PAUSE_TEST_BATCH)
    with socket.create_server(("127.0.0.1", 0)) as listener, tempfile.TemporaryFile() as log:
        command = [str(args.executable.resolve(strict=True)), "-device", "0",
                   "-pool", f"ws://127.0.0.1:{listener.getsockname()[1]}/v1/work",
                   "-name", "local-switch-test", "-wallet", "0x" + "11" * 32]
        for flag, value in [("-gpu-batch", args.gpu_batch), ("-gpu-load", args.gpu_load),
                            ("-max-temp", args.max_temp)]:
            if value is not None:
                command.extend([flag, str(value)])
        env = dict(os.environ, MFC_AMD_TIMINGS="1")
        try:
            with subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=log, env=env) as process:
                try:
                    exercise(listener, process, pause_test)
                finally:
                    if process.poll() is None:
                        process.kill()
            log.seek(0)
            report(log.read().decode(errors="replace"), pause_test)
        except (OSError, RuntimeError, KeyError, ValueError, queue.Empty) as error:
            log.seek(0)
            print(f"FAIL: {error!r}\n{log.read().decode(errors='replace')[-2500:]}")
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

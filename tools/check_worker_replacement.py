#!/usr/bin/env python3
"""Check delivery of a pending block on same-template difficulty changes (#032)."""

import argparse
import math
import queue
import socket
import subprocess
import tempfile
import time
from pathlib import Path

from check_amd_switch import Job, finish, session
from check_worker_pow import MAX_TARGET, digest


OLD = Job(8, 0, 128, MAX_TARGET)
BLOCK = 46
TARGET = digest(OLD.prefix, BLOCK)
NEW = Job(9, OLD.count, 17, TARGET)


def message(job):
    frame = job.message()
    frame["template"]["target"] = f"0x{TARGET:064x}"
    return frame


def switched(server, inbox, threads, mode):
    """Time both old JobStats and new range completion, excluding ambiguous races."""
    replacement = message(NEW)
    if mode == "template":
        # Keep the pre-hash, height and both network targets identical.
        replacement["template"]["bestHash"] = "0x" + "01" * 32
    seen = set()
    changed_at = None
    block_at = None
    last = None
    server.send(message(OLD))
    while True:
        received, msg = inbox.get(timeout=15)
        if isinstance(msg, Exception):
            raise msg
        if msg["jobId"] != OLD.number:
            raise RuntimeError(f"Message before original job stats: {msg}")
        if msg["type"] == "job_stats":
            hashes = msg["hashes"]
            if not seen or not len(seen) <= hashes <= OLD.count or msg["elapsedMs"] < 1:
                raise RuntimeError(f"Bad statistics for {len(seen)} submitted shares: {msg}")
            break
        if msg["type"] != "submit_share":
            raise RuntimeError(f"Unexpected message during replacement: {msg}")
        nonce = int(msg["nonce"])
        if nonce in seen or not 0 <= nonce < OLD.count:
            raise RuntimeError(f"Duplicate or out-of-range share: {msg}")
        if not seen:
            changed_at = time.perf_counter()
            server.send({"type": "idle"} if mode == "idle" else replacement)
        seen.add(nonce)
        last = nonce
        if nonce == BLOCK:
            block_at = received

    print(f"job {OLD.number}: computed={hashes}, submitted={len(seen)}, block={BLOCK in seen}", end=" ")
    if len(seen) == OLD.count:
        # An exhausted job may have already requested another range.
        print("inconclusive (all shares already sent)")
        return None
    if threads:
        # Each CPU lane walks a separate arithmetic progression. Total hashes
        # alone need not describe a contiguous prefix with multiple threads.
        minimum = {}
        for nonce in seen:
            lane = nonce % threads
            minimum[lane] = max(minimum.get(lane, 0), nonce // threads + 1)
        if sum(minimum.values()) > hashes:
            raise RuntimeError("CPU reported fewer hashes than required by its submitted shares")
        latest_without_block = OLD.count - len(range(BLOCK, OLD.count, threads))
        computed = (hashes > latest_without_block
                    or minimum.get(BLOCK % threads, 0) > BLOCK // threads)
    else:
        # The entire 128-nonce range fits into a single GPU launch.
        if hashes != OLD.count:
            raise RuntimeError(f"Incomplete GPU batch: {hashes} hashes")
        computed = True
    if mode == "difficulty" and computed and block_at is None:
        raise RuntimeError("Computed block 46 missing before job 8 stats")

    if mode == "idle":
        server.send(replacement)
    # finish also checks the new job ID, full accounting and one NextRange.
    count, _, _ = finish(server, inbox, NEW)
    completed_at = time.perf_counter()
    expected = sum(digest(NEW.prefix, n) <= TARGET for n in range(NEW.first, NEW.first + NEW.count))
    if count != expected:
        raise RuntimeError(f"Expected {expected} replacement shares, got {count}")
    try:
        _, extra = inbox.get(timeout=0.1)
    except queue.Empty:
        pass
    else:
        raise RuntimeError(f"Extra message after replacement range: {extra}")

    if not computed:
        print("inconclusive (CPU progress on the candidate lane unknown)")
        return None
    if mode != "difficulty":
        # A single CPU lane sends a contiguous prefix until hard cancellation.
        # A gap followed by 46 means the old solution was rescued incorrectly.
        if seen != set(range(len(seen))):
            raise RuntimeError(f"Unexpected old result after {mode}: {sorted(seen)}")
        if block_at is not None:
            print("inconclusive (solution had already left the queue)")
            return None
        print(f"PASS, {mode} discarded pending solution")
        return True
    if block_at < changed_at or last != BLOCK:
        print("inconclusive (block may have been submitted before the switch)")
        return None
    if block_at - changed_at >= 3:
        raise RuntimeError("Block arrived outside the pool's three-second grace period")
    delay = (received - changed_at) * 1000
    print(f"PASS, replacement to old JobStats={delay:.3f} ms")
    return delay, (completed_at - changed_at) * 1000


def run(args, mode):
    # Fresh sessions keep job IDs and the reference template identical across trials.
    with socket.create_server(("127.0.0.1", 0)) as listener, tempfile.TemporaryFile() as log:
        command = [str(args.executable.resolve(strict=True)),
                   "-pool", f"ws://127.0.0.1:{listener.getsockname()[1]}/v1/work",
                   "-name", "local-replacement-test", "-wallet", "0x" + "11" * 32]
        if args.backend == "cpu":
            command.extend(["-threads", str(args.threads)])
            if getattr(args, "cpu_hash", None) is not None:
                command.extend(["-cpu-hash", args.cpu_hash])
        else:
            command.extend(["-device", str(args.device)])
        if args.batch:
            command.extend(["-batch", args.batch])
        if args.load is not None:
            command.extend(["-load", str(args.load)])
        try:
            with subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT) as process:
                try:
                    with session(listener, process) as (server, inbox):
                        if mode == "control":
                            server.send(message(OLD))
                            finish(server, inbox, OLD)
                            print(f"Control: all {OLD.count} shares including block {BLOCK} received")
                            return
                        return switched(server, inbox, args.threads if args.backend == "cpu" else None, mode)
                finally:
                    if process.poll() is None:
                        process.kill()
        except (OSError, RuntimeError, KeyError, ValueError, queue.Empty) as error:
            log.seek(0)
            raise SystemExit(f"FAIL: {error!r}\n{log.read().decode(errors='replace')[-2000:]}") from error


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--backend", choices=("cpu", "amd", "nvidia", "metal"), default="cpu")
    parser.add_argument("--threads", type=int, default=1)
    parser.add_argument("--cpu-hash", choices=("auto", "sha2", "prefix8"), help="override the worker's CPU hash mode")
    parser.add_argument("--device", type=int, default=0)
    parser.add_argument("--batch", help="fixed nonce count, or auto for GPU backends")
    parser.add_argument("--load", type=int, help="active time percentage, 1 to 100")
    parser.add_argument("--rounds", type=int, default=3, help="required conclusive replacements")
    args = parser.parse_args()
    if args.cpu_hash is not None and args.backend != "cpu":
        parser.error("--cpu-hash requires the CPU backend")
    if args.rounds < 1 or not 1 <= args.threads <= 256:
        parser.error("rounds must be positive and threads must be between 1 and 256")
    if args.batch == "auto" and args.backend == "cpu":
        parser.error("--batch auto requires a GPU backend")
    if args.load is not None and not 1 <= args.load <= 100:
        parser.error("--load must be between 1 and 100")
    if OLD.prefix != NEW.prefix or [n for n in range(OLD.count) if digest(OLD.prefix, n) <= TARGET] != [BLOCK]:
        raise RuntimeError("Invalid single-block fixture")

    run(args, "control")
    if args.backend == "cpu" and args.threads == 1:
        for mode in ("template", "idle"):
            if not any(run(args, mode) for _ in range(5)):
                raise SystemExit(f"INCONCLUSIVE: could not interrupt the job on {mode}")
    times = []
    for attempt in range(1, args.rounds * 5 + 1):
        delay = run(args, "difficulty")
        if delay is not None:
            times.append(delay)
        if len(times) == args.rounds:
            break
    print(f"{args.backend}: {len(times)}/{attempt} conclusive replacements")
    if len(times) != args.rounds:
        raise SystemExit("INCONCLUSIVE: insufficient interrupted batches")
    index = math.ceil(len(times) * .95) - 1
    for label, values in zip(("old JobStats", "new NextRange"), zip(*times)):
        print(f"Replacement to {label} p95={sorted(values)[index]:.3f} ms")


if __name__ == "__main__":
    main()

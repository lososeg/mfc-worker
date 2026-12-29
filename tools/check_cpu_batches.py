#!/usr/bin/env python3
"""Compare CPU throughput and job replacement latency on a loopback pool."""

import argparse
import math
import os
import queue
import re
import socket
import statistics
import subprocess
import tempfile
import time
from pathlib import Path

from check_amd_switch import Job, RANGE, finish, session


THERMAL = re.compile(rb"CPU_THERMAL temp=(NA|[0-9.]+) duty=(\d+)")


def thermal_summary(log):
    samples = THERMAL.findall(log)
    if not samples:
        return "no thermal samples"
    temperatures = [float(temp) for temp, _ in samples if temp != b"NA"]
    peak = f"{max(temperatures):.1f}C" if temperatures else "NA"
    return (f"temp_peak={peak} missing={len(samples) - len(temperatures)} "
            f"duty_min={min(int(duty) for _, duty in samples)}%")


def measure(listener, process, args):
    # A zero share target keeps the socket quiet and the range exceeds each run.
    idle = {"type": "idle"}
    timeout = max(args.seconds, args.warmup) + 15
    with session(listener, process, read_timeout=timeout) as (server, inbox):
        warmup = Job(1, 0, RANGE, 0)
        server.send(warmup.message())
        finish(server, inbox, warmup, idle, args.warmup)

        # Measure one long assignment. Include startup and final batch drain
        # in wall time because the worker counts those hashes in job_stats.
        steady = Job(2, RANGE, RANGE, 0)
        start = time.perf_counter()
        server.send(steady.message())
        _, _, hashes = finish(server, inbox, steady, idle, args.seconds)
        elapsed = time.perf_counter() - start

        # Keep the same block template for every replacement. Vary the delay
        # to avoid sampling at the same point in every CPU batch.
        previous = Job(3, 2 * RANGE, RANGE, 0)
        template = previous.message()
        server.send(template)
        times = []
        for index in range(args.switches):
            job = Job(4 + index, (3 + index) * RANGE, RANGE, 0)
            frame = job.message()
            frame["blockHeight"] = template["blockHeight"]
            frame["template"] = template["template"]
            delay = (43 + index * 13 % 37) / 1000
            _, _, count = finish(server, inbox, previous, frame, delay, cancellation_times=times)
            if not count:
                # An inactive job cannot measure the cost of stopping a busy CPU.
                times.pop()
            previous = job
        finish(server, inbox, previous, idle, 0.1, cancellation_times=[])
        if not times:
            raise RuntimeError("No active jobs to time during replacements")
        return hashes, elapsed, times


def run(args, batch, trial):
    with socket.create_server(("127.0.0.1", 0)) as listener, tempfile.TemporaryFile() as log:
        command = [str(args.executable.resolve(strict=True)),
                   "-pool", f"ws://127.0.0.1:{listener.getsockname()[1]}/v1/work",
                   "-name", "local-cpu-test", "-wallet", "0x" + "11" * 32,
                   "-threads", str(args.threads), "-batch", str(batch), "-load", str(args.load)]
        if getattr(args, "cpu_hash", None) is not None:
            command.extend(["-cpu-hash", args.cpu_hash])
        try:
            env = dict(os.environ, MFC_CPU_TIMINGS="1")
            with subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT, env=env) as process:
                try:
                    hashes, elapsed, times = measure(listener, process, args)
                finally:
                    if process.poll() is None:
                        process.kill()
            log.seek(0)
            return hashes, elapsed, times, thermal_summary(log.read())
        except (OSError, RuntimeError, KeyError, ValueError, queue.Empty) as error:
            log.seek(0)
            raise SystemExit(f"FAIL batch={batch} trial={trial}: {error!r}\n"
                             f"{log.read().decode(errors='replace')[-2000:]}") from error
        finally:
            if args.log_dir:
                log.seek(0)
                with (args.log_dir / f"batch-{batch}-trial-{trial}.log").open("ab") as output:
                    output.write(log.read())


def p95(samples):
    return sorted(samples)[math.ceil(0.95 * len(samples)) - 1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--cpu-hash", choices=("auto", "sha2", "prefix8"), help="override the worker's CPU hash mode")
    parser.add_argument("--load", type=int, default=100)
    parser.add_argument("--batches", type=int, nargs="+", default=[1 << n for n in range(8, 15)])
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--warmup", type=float, default=2, help="warmup seconds per process")
    parser.add_argument("--seconds", type=float, default=4, help="throughput seconds per trial")
    parser.add_argument("--switches", type=int, default=20, help="timed replacements per trial")
    parser.add_argument("--log-dir", type=Path, help="append worker output, including periodic sensor snapshots")
    args = parser.parse_args()
    if not 1 <= args.threads <= 256 or not 1 <= args.load <= 100:
        parser.error("threads must be 1..256 and load must be 1..100")
    if len(set(args.batches)) != len(args.batches) or any(
            not 64 <= n <= 65536 or n & (n - 1) for n in args.batches):
        parser.error("use distinct powers of two from 64 to 65536")
    if args.trials < 1 or not 1 <= args.switches <= 100000:
        parser.error("trials must be positive and switches must be 1..100000")
    if not all(0 < n <= 3600 for n in (args.seconds, args.warmup)):
        parser.error("seconds and warmup must be positive and at most 3600")
    if args.log_dir:
        args.log_dir.mkdir(parents=True, exist_ok=True)

    print(f"CPU threads={args.threads} hash={args.cpu_hash or 'default'} load={args.load}% default temperature policy, "
          f"warmup={args.warmup}s speed={args.seconds}s switches={args.switches} trials={args.trials}")
    print("Latency measures replacement send to old job_stats on loopback.", flush=True)
    rates = {n: [] for n in args.batches}
    delays = {n: [] for n in args.batches}
    for trial in range(args.trials):
        # Rotate each size through early and late positions as the CPU warms up.
        offset = trial * len(args.batches) // args.trials
        for batch in args.batches[offset:] + args.batches[:offset]:
            hashes, elapsed, times, thermal = run(args, batch, trial + 1)
            speed = hashes / elapsed / 1e6
            rates[batch].append(speed)
            delays[batch].extend(times)
            print(f"trial={trial + 1} batch={batch} hashes={hashes} wall={elapsed:.4f}s "
                  f"rate={speed:.4f} MH/s active={len(times)}/{args.switches} "
                  f"p95={p95(times):.3f} ms {thermal}", flush=True)

    print("batch  median_MH/s  min_MH/s  max_MH/s  active  median_ms  p95_ms  max_ms")
    for batch in args.batches:
        speeds, times = rates[batch], delays[batch]
        print(f"{batch:5d}  {statistics.median(speeds):11.4f}  {min(speeds):8.4f}  {max(speeds):8.4f}  "
              f"{len(times):6d}  {statistics.median(times):9.3f}  {p95(times):6.3f}  {max(times):6.3f}")


if __name__ == "__main__":
    main()

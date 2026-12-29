#!/usr/bin/env python3
"""Compare the AMD worker's OpenCL kernel with CPU SHA-256 for 60 seconds."""

import argparse
import ctypes as c
import hashlib
import struct
import time
from dataclasses import dataclass
from pathlib import Path


BATCH_SIZE = 1 << 17  # Keep CPU reference checks fast even on a slow host.
JOB_WORDS = 24  # preHash, target, SHA-256 state after processing preHash
RUN_SECONDS = 60
KERNEL_PATH = Path(__file__).resolve().parents[1] / "src" / "sha256.cl"
P, U32, I32, SIZE, U64, STR = (
    c.c_void_p, c.c_uint32, c.c_int32, c.c_size_t, c.c_uint64, c.c_char_p
)
THRESHOLDS = {
    "1/256": (1 << 248) - 1,
    "1/4096": (1 << 244) - 1,
    "irregular (~1/824k)": int("00001457c5d1f3ae2280fd177b974ac04b89581b7ef6139164f3c52bc5550421", 16),
    "1/1048576 (pool default)": (1 << 236) - 1,
}
BOUNDARIES = {
    "hash = target": 0,
    "hash = target - 1": 1,
    "hash = target + 1": -1,
    "hash = target - 2^192": 1 << 192,
    "hash = target + 2^192": -(1 << 192),
}


def check(status):
    if status:
        raise RuntimeError(f"OpenCL call failed ({status})")


def prefix_state(words):
    """Prepare the OpenCL input independently of Rust. hashlib checks the final hashes."""
    mask = 0xffffffff

    def rotate(x, n):
        return (x >> n) | ((x << (32 - n)) & mask)

    state = (0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
             0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19)
    constants = (0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5,
                 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5)
    for word, k in zip(words, constants):
        a, b, c, d, e, f, g, h = state
        s1 = rotate(e, 6) ^ rotate(e, 11) ^ rotate(e, 25)
        s0 = rotate(a, 2) ^ rotate(a, 13) ^ rotate(a, 22)
        t1 = h + s1 + ((e & f) ^ (~e & g)) + k + word
        t2 = s0 + ((a & b) ^ (a & c) ^ (b & c))
        state = ((t1 + t2) & mask, a, b, c, (d + t1) & mask, e, f, g)
    return state


class OpenCL:
    def __init__(self, gpu_index):
        if hasattr(c, "WinDLL"):
            self.lib = c.WinDLL("OpenCL.dll")
        else:
            self.lib = c.CDLL("libOpenCL.so.1")
        platforms = self.bind("clGetPlatformIDs", I32, U32, P, P)
        devices = self.bind("clGetDeviceIDs", I32, P, U64, U32, P, P)
        info = self.bind("clGetDeviceInfo", I32, P, U32, SIZE, P, P)
        count = U32()
        check(platforms(0, None, c.byref(count)))
        platform_ids = (P * count.value)()
        check(platforms(count.value, platform_ids, None))
        cards = []
        for platform in platform_ids:
            status = devices(platform, 4, 0, None, c.byref(count))  # CL_DEVICE_TYPE_GPU
            if status == -1:  # CL_DEVICE_NOT_FOUND
                continue
            check(status)
            ids = (P * count.value)()
            check(devices(platform, 4, count.value, ids, None))
            for device in ids:
                vendor = U32()
                check(info(device, 0x1001, c.sizeof(vendor), c.byref(vendor), None))
                if vendor.value == 0x1002:
                    cards.append(device)
        if not 0 <= gpu_index < len(cards):
            raise RuntimeError(f"AMD GPU index {gpu_index} is unavailable ({len(cards)} found)")
        device = cards[gpu_index]
        self.device = (P * 1)(device)
        device_name, driver = (c.create_string_buffer(4096) for _ in range(2))
        check(info(device, 0x102B, len(device_name), device_name, None))
        check(info(device, 0x102D, len(driver), driver, None))
        print(f"AMD GPU {gpu_index}: {device_name.value.decode()}, driver {driver.value.decode()}", flush=True)

        context = self.bind("clCreateContext", P, P, U32, P, P, P, P)
        queue = self.bind("clCreateCommandQueue", P, P, P, U64, P)
        buffer = self.bind("clCreateBuffer", P, P, U64, SIZE, P, P)
        self.context = self.create(context, None, 1, self.device, None, None)
        self.queue = self.create(queue, self.context, device, 0)
        self.job = self.create(buffer, self.context, 4, JOB_WORDS * 4, None)  # CL_MEM_READ_ONLY
        self.found = self.create(buffer, self.context, 1, 4, None)  # CL_MEM_READ_WRITE
        self.offsets = self.create(buffer, self.context, 2, BATCH_SIZE * 4, None)  # CL_MEM_WRITE_ONLY
        self.results = (U32 * BATCH_SIZE)()
        self.set_arg = self.bind("clSetKernelArg", I32, P, U32, SIZE, P)
        self.write = self.bind("clEnqueueWriteBuffer", I32, P, P, U32, SIZE, SIZE, P, U32, P, P)
        self.read = self.bind("clEnqueueReadBuffer", I32, P, P, U32, SIZE, SIZE, P, U32, P, P)
        self.dispatch = self.bind("clEnqueueNDRangeKernel", I32, P, P, U32, P, P, P, U32, P, P)

    def bind(self, name, result, *args):
        function = getattr(self.lib, name)
        function.restype, function.argtypes = result, args
        return function

    @staticmethod
    def create(function, *args):
        status = I32()
        handle = function(*args, c.byref(status))
        check(status.value)
        if not handle:
            raise RuntimeError(f"{function.__name__} returned a null handle")
        return handle

    def compile(self, options):
        program = self.bind("clCreateProgramWithSource", P, P, U32, P, P, P)
        build = self.bind("clBuildProgram", I32, P, U32, P, STR, P, P)
        build_info = self.bind("clGetProgramBuildInfo", I32, P, P, U32, SIZE, P, P)
        create_kernel = self.bind("clCreateKernel", P, P, STR, P)
        source = (STR * 1)(KERNEL_PATH.read_bytes())
        handle = self.create(program, self.context, 1, source, None)
        status = build(handle, 1, self.device, options, None, None)
        if status:
            length = SIZE()
            check(build_info(handle, self.device[0], 0x1183, 0, None, c.byref(length)))
            log = c.create_string_buffer(length.value)
            check(build_info(handle, self.device[0], 0x1183, len(log), log, None))
            raise RuntimeError(f"OpenCL build failed ({status}): {log.value.decode(errors='replace')}")
        kernel = self.create(create_kernel, handle, b"search_nonces")
        for index, buffer in ((0, self.job), (2, self.found), (3, self.offsets)):
            value = P(buffer)
            check(self.set_arg(kernel, index, c.sizeof(value), c.byref(value)))
        return kernel

    def set_work(self, pre_hash, target):
        inputs = struct.unpack(">16I", pre_hash + target.to_bytes(32, "big"))
        words = (U32 * JOB_WORDS)(*inputs, *prefix_state(inputs[:8]))
        check(self.write(self.queue, self.job, 1, 0, c.sizeof(words), words, 0, None, None))

    def search(self, kernel, first, count):
        found, nonce, size = U32(), U64(first), SIZE(count)
        check(self.write(self.queue, self.found, 1, 0, 4, c.byref(found), 0, None, None))
        check(self.set_arg(kernel, 1, c.sizeof(nonce), c.byref(nonce)))
        check(self.dispatch(self.queue, kernel, 1, None, c.byref(size), None, 0, None, None))
        check(self.read(self.queue, self.found, 1, 0, 4, c.byref(found), 0, None, None))
        if found.value > count:
            raise RuntimeError("Kernel returned more candidates than work items")
        if found.value:
            check(self.read(self.queue, self.offsets, 1, 0, 4 * found.value, self.results, 0, None, None))
        offsets = set(self.results[:found.value])
        if len(offsets) != found.value or any(offset >= count for offset in offsets):
            raise RuntimeError("Kernel returned duplicate or out-of-range offsets")
        return offsets


@dataclass
class Counts:
    valid: int = 0
    missed: int = 0
    false: int = 0

    def add(self, expected, actual):
        self.valid += len(expected)
        self.missed += len(expected - actual)
        self.false += len(actual - expected)


def cpu_hash(pre_hash, nonce):
    return hashlib.sha256(pre_hash + struct.pack("<Q", nonce)).digest()


def print_counts(label, rows):
    print(f"\n{label}")
    for name, counts in rows.items():
        print(f"  {name}: valid={counts.valid:,}, missed={counts.missed:,}, false={counts.false:,}")


def check_worker_fixtures(gpu, kernel):
    from check_worker_pow import digest, fixtures

    counts = Counts()
    jobs = hashes = 0
    for label, pre_hash, first, count, target in fixtures():
        gpu.set_work(pre_hash, target)
        for base in range(0, count, BATCH_SIZE):
            size = min(BATCH_SIZE, count - base)
            start = first + base
            expected = {offset for offset in range(size) if digest(pre_hash, start + offset) <= target}
            actual = gpu.search(kernel, start, size)
            if expected != actual:
                print(f"FAIL {label}: missed={len(expected - actual)}, false={len(actual - expected)}")
            counts.add(expected, actual)
            hashes += size
        jobs += 1
    print(f"{jobs} jobs, {hashes:,} nonces, {counts.valid:,} expected shares; "
          f"missed={counts.missed}, false={counts.false}")
    return int(bool(counts.missed or counts.false))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gpu-index", type=int, default=0, help="zero-based AMD OpenCL GPU index")
    parser.add_argument("--worker-fixtures", action="store_true", help="run the worker test suite directly on the optimized kernel")
    args = parser.parse_args()
    gpu = OpenCL(args.gpu_index)
    optimized = gpu.compile(b"-cl-std=CL1.2")
    if args.worker_fixtures:
        return check_worker_fixtures(gpu, optimized)
    unoptimized = gpu.compile(b"-cl-std=CL1.2 -cl-opt-disable")
    ordinary = {name: Counts() for name in THRESHOLDS}
    boundary = {name: Counts() for name in BOUNDARIES}
    boundary_unoptimized = {name: Counts() for name in BOUNDARIES}
    boundary_focus = {name: Counts() for name in BOUNDARIES}
    boundary_focus_unoptimized = {name: Counts() for name in BOUNDARIES}
    target_bytes = {name: target.to_bytes(32, "big") for name, target in THRESHOLDS.items()}
    loosest = max(target_bytes.values())
    bases = (0, (1 << 32) - BATCH_SIZE // 2, (1 << 45) + 27, (1 << 64) - BATCH_SIZE)
    prefixes = [hashlib.sha256(f"amd-opencl-review:{i}".encode()).digest() for i in range(len(bases))]
    batches = 0
    print(f"Comparing GPU and CPU for {RUN_SECONDS} seconds (kernel compilation excluded)...", flush=True)
    start = time.monotonic()
    while time.monotonic() - start < RUN_SECONDS:
        group = batches % len(bases)
        advance = (batches // len(bases)) * BATCH_SIZE
        first = bases[group] - advance if group == len(bases) - 1 else bases[group] + advance
        pre_hash = prefixes[group]
        expected = {name: set() for name in THRESHOLDS}
        for offset in range(BATCH_SIZE):
            digest = cpu_hash(pre_hash, first + offset)
            if digest <= loosest:
                for name, limit in target_bytes.items():
                    if digest <= limit:
                        expected[name].add(offset)
        for name, target in THRESHOLDS.items():
            gpu.set_work(pre_hash, target)
            ordinary[name].add(expected[name], gpu.search(optimized, first, BATCH_SIZE))

        # Force the comparison to reach beyond the first SHA-256 word.
        size = 256
        boundary_first = first + (37 * batches) % (BATCH_SIZE - size)
        focus = (29 * batches + 11) % size
        digests = [int.from_bytes(cpu_hash(pre_hash, boundary_first + i), "big") for i in range(size)]
        for name, delta in BOUNDARIES.items():
            target = digests[focus] + delta
            if not 0 <= target < (1 << 256) or target >> 224 != digests[focus] >> 224:
                continue
            gpu.set_work(pre_hash, target)
            reference = {i for i, digest in enumerate(digests) if digest <= target}
            actual = gpu.search(optimized, boundary_first, size)
            actual_unoptimized = gpu.search(unoptimized, boundary_first, size)
            boundary[name].add(reference, actual)
            boundary_unoptimized[name].add(reference, actual_unoptimized)
            chosen = {focus}
            boundary_focus[name].add(reference & chosen, actual & chosen)
            boundary_focus_unoptimized[name].add(reference & chosen, actual_unoptimized & chosen)
        batches += 1

    print(f"Elapsed: {time.monotonic() - start:.2f} s; distinct fixed-target cases: {batches * BATCH_SIZE:,} nonces per threshold")
    print_counts("Fixed thresholds, optimized", ordinary)
    print_counts(f"Constructed boundaries, optimized ({batches:,} cases per condition before skips)", boundary_focus)
    print_counts("Same constructed boundaries, -cl-opt-disable", boundary_focus_unoptimized)
    print(f"Full boundary batches (missed / false): optimized {sum(c.missed for c in boundary.values()):,} / "
          f"{sum(c.false for c in boundary.values()):,}; -cl-opt-disable "
          f"{sum(c.missed for c in boundary_unoptimized.values()):,} / {sum(c.false for c in boundary_unoptimized.values()):,}")
    return int(any(row.missed or row.false for rows in (ordinary, boundary, boundary_unoptimized) for row in rows.values()))


if __name__ == "__main__":
    raise SystemExit(main())

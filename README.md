# mfc-worker

A Rust client for MFChain mining pools that support the `mfc-pool` protocol. The worker receives jobs over WebSocket, searches nonce ranges on the CPU or on an AMD, NVIDIA, or Metal-compatible GPU, and submits the shares it finds. When a new job arrives, the worker finishes its current batch before switching.

The repository contains the worker and the shared protocol. To connect, provide a pool URL, a worker name, and a public MFChain address for share accounting. The worker accepts `mfcx1…`, `tmfcx1…`, and 32-byte `AccountId` values in `0x…` format.

For public pools, use `wss://POOL_DOMAIN/v1/work`, replacing `POOL_DOMAIN` with the hostname from your pool’s instructions. The worker verifies the TLS certificate chain and hostname. Local pools, SSH tunnels, and private Docker networks can use `ws://`.

## Downloads

Each worker has its own version and release tag, such as `amd-windows-x64-v0.7.0`. Find the release for your hardware in [GitHub Releases](https://github.com/lososeg/mfc-worker/releases) and download both the ZIP and its matching `.sha256` file. Each ZIP contains one executable and its quick-start guide. Run the executable with `-version` or `--version` to check its build tag without connecting to a pool.

| Worker | ZIP | Executable |
|---|---|---|
| Windows x64, CPU | `mfc-worker-windows-x64.zip` | `mfc-worker.exe` |
| Windows x64, AMD GPU | `mfc-worker-amd-windows-x64.zip` | `mfc-worker-amd.exe` |
| Windows x64, NVIDIA GPU | `mfc-worker-nvidia-windows-x64.zip` | `mfc-worker-nvidia.exe` |
| Linux x64, CPU | `mfc-worker-linux-x64.zip` | `mfc-worker` |
| Linux x64, AMD GPU | `mfc-worker-amd-linux-x64.zip` | `mfc-worker-amd` |
| Linux x64, NVIDIA GPU | `mfc-worker-nvidia-linux-x64.zip` | `mfc-worker-nvidia` |
| macOS Apple Silicon, CPU | `mfc-worker-macos-arm64.zip` | `mfc-worker` |
| macOS Apple Silicon, Metal GPU | `mfc-worker-metal-macos-arm64.zip` | `mfc-worker-metal` |
| macOS Intel, CPU | `mfc-worker-macos-x64.zip` | `mfc-worker` |
| macOS Intel, Metal GPU | `mfc-worker-metal-macos-x64.zip` | `mfc-worker-metal` |
| Android ARM64, CPU | `mfc-worker-android-arm64.zip` | `mfc-worker` |

The last shared release is [v0.6.0](https://github.com/lososeg/mfc-worker/releases/tag/v0.6.0). Use a specific worker's tag for new downloads. Untagged builds identify themselves as `development`. See the [release log and publishing guide](docs/releases.md) and [GitHub Actions](https://github.com/lososeg/mfc-worker/actions/workflows/windows-x64.yml).

## Batch size and load

All workers accept `-batch` and `-load`. Update pre-release scripts to use these names. Both single and double dashes work. A batch is the number of nonces per CPU thread or per GPU command. The last batch stops at the end of the assigned range.

| Worker | Default batch | Accepted `-batch` values | Temperature control |
| --- | ---: | --- | --- |
| CPU | 4,096 | Powers of two from 64 to 65,536 | Windows |
| AMD OpenCL, NVIDIA CUDA, Metal | 8,388,608 | Powers of two from 131,072 to 1,073,741,824 or `auto` | AMD on Windows |

`-load N` requests 1 to 100% active time per selected device or CPU mining thread (default 100). The worker inserts interruptible waits between batches. The OS may report a different utilization. The load limit does not resize batches.

Each GPU tunes independently with `-batch auto`. The tuner looks for the smallest size reaching 98% of the best eligible rate with a p95 cycle time of at most 10 ms. A fixed batch needs four bytes per nonce for GPU result offsets (32 MiB at the default). Large sizes can exceed device memory or delay job changes.

## CPU hash selection

Every CPU worker includes both SHA-256 implementations. The worker chooses one at startup and shows the selection, automatic or manual mode, and hardware support in the CPU panel. All threads use the same implementation across job changes and reconnects.

| Option | Behavior |
|---|---|
| `-cpu-hash auto` (default) | Use `sha2` when SHA-NI on x64 or SHA2 on ARM64 is available. Otherwise use `prefix8`. |
| `-cpu-hash sha2` | Use the RustCrypto `sha2` library. It falls back to software on CPUs without hardware support. |
| `-cpu-hash prefix8` | Compute the first eight rounds once per job and share the state across CPU threads. |

All three modes produce the same full SHA-256 digest. GPU workers and the protocol continue to verify results with `sha2`. The former `experimental-cpu-prefix8` build feature has been replaced by the runtime option.

## Windows x64, CPU

To verify the archive, run this command in the download folder. Compare `Hash` with the first 64 characters in the `.sha256` file, ignoring letter case.

```powershell
Get-FileHash -Algorithm SHA256 .\mfc-worker-windows-x64.zip
```

Extract the ZIP and open PowerShell in the extracted folder. Run the worker with your pool URL and public wallet address.

```powershell
.\mfc-worker.exe -pool 'wss://POOL_DOMAIN/v1/work' -name worker-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -threads 2
```

`-name` and `-wallet` are required. `-pool` defaults to `ws://127.0.0.1:8080/v1/work` for a local pool or SSH tunnel. `-threads` accepts 1 to 256 CPU mining threads and defaults to `1`. Run `mfc-worker.exe -help` for usage.

`-wallet` accepts a public MFChain address (`mfcx1…` or `tmfcx1…`) or a 32-byte hex AccountId prefixed with `0x`. The worker validates it before connecting to the pool.

The CPU panel at the bottom of the terminal shows usage, clock speed, memory usage, and temperature. CPU temperature is available when Windows, LibreHardwareMonitor, or OpenHardwareMonitor reports it. The ACPI thermal zone appears separately. Unavailable readings are marked `N/A`.

On Windows, `-max-temp` accepts 40 to 90 °C (default 85) or `off`. All CPU threads share the temperature limit. Each fresh CPU reading above the target lowers duty by two percentage points, each reading below raises it by two up to `-load`, and at the target it holds steady. At 0% the threads pause until the processor cools below the target. A new job interrupts any pending wait.

The worker polls about once a second. A generic ACPI zone is displayed separately. If the CPU reading is missing or at least three seconds old, the lower panel shows a warning and the worker runs at the requested load until a fresh reading arrives. With `-max-temp off`, only the load limit applies and the warning is suppressed.

```powershell
.\mfc-worker.exe -pool 'wss://POOL_DOMAIN/v1/work' -name worker-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -threads 8 -batch 4096 -load 100 -max-temp 85
```

To compare CPU batch sizes on a local test pool, run `python -B tools/check_cpu_batches.py target/release/mfc-worker.exe --threads 8`. The script reports throughput and the delay from sending a replacement to receiving the old job's statistics. Use `--log-dir` to save individual worker logs.

### Compare CPU hash modes locally

Use a single release executable with a local test pool. Repeat the measurements in a different order to check how much warm-up or other CPU activity affects the results.

```powershell
cargo build --locked --release --bin mfc-worker
$worker = 'target/release/mfc-worker.exe'
foreach ($mode in 'sha2', 'prefix8', 'auto') {
    python -B tools/check_worker_pow.py $worker --threads 8 --cpu-hash $mode
    python -B tools/check_worker_replacement.py $worker --threads 8 --cpu-hash $mode --rounds 10
    python -B tools/check_cpu_batches.py $worker --threads 8 --cpu-hash $mode --batches 4096 --load 100 --seconds 60 --trials 1
}
```

## Linux x64

Choose the archive for your hardware. AMD GPUs require an OpenCL driver with OpenCL 1.2 support. NVIDIA GPUs require a driver compatible with CUDA 12.4. [Linux quick start](docs/linux-quick-start.md)

## macOS

Choose ARM64 for Apple Silicon or x64 for Intel. Each ZIP contains one executable and a quick-start guide. You can run the CPU and Metal workers separately with different names. GPU mining requires Metal support. Use `-list-devices` to list GPUs, `-self-test` to compare GPU 0 with the CPU without connecting to a pool, and `-device 0,1` or `-device all` to select multiple GPUs. [macOS quick start](docs/macos-quick-start.md)

To build on a Mac with Rust and Xcode Command Line Tools, run the following commands.

```sh
cargo build --release --bin mfc-worker
cargo build --release --features metal-gpu --bin mfc-worker-metal
./target/release/mfc-worker-metal -self-test
```

## Android ARM64

Extract `mfc-worker-android-arm64.zip` and run `mfc-worker` in Termux. [Build and run on Android](docs/android-quick-start.md)

<a name="amd-gpu-&#1085;&#1072;-windows-x64"></a>

## AMD GPU on Windows x64

`mfc-worker-amd.exe` requires an AMD GPU with a Windows driver that supports OpenCL 1.2 or later. Open PowerShell in the folder containing the executable to list devices, test the first GPU, and start mining.

```powershell
.\mfc-worker-amd.exe -list-devices
.\mfc-worker-amd.exe -self-test
.\mfc-worker-amd.exe -pool 'wss://POOL_DOMAIN/v1/work' -name amd-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -device all
```

`-self-test` compares the first GPU’s results with CPU SHA-256 results locally. The worker uses device `0` by default. Pass a comma-separated list such as `-device 0,1`, or use `-device all`. Each selected GPU opens its own connection and receives its own jobs using the same wallet address. With multiple GPUs, the pool sees names such as `amd-1-gpu0` and `amd-1-gpu1`.

The job line shows the block height, nonce range size, and counts of shares found and accepted. When the job changes, the previous line stays visible with the number of nonces processed and the average hashrate for that job. When several GPUs are in use, job lines show the GPU index.

The panel at the bottom shows the average hashrate over the last 10 seconds for each GPU and across all selected GPUs, along with status and sensor readings. AMD ADL reports available readings for GPU and hotspot temperature, utilization, clock speeds, VRAM usage, chip power, and fan speed. Unavailable readings are marked `N/A`. When output is redirected to a file, the worker writes each completed job on a separate line and logs a plain-text sensor summary roughly every 10 seconds.

To build from source on Windows, run `cargo build --release --features amd-opencl --bin mfc-worker-amd`. The worker loads OpenCL from the driver at runtime, so the build requires no OpenCL SDK.

### AMD load and temperature limits

The same load and temperature settings apply to mining and `-speed-test`. Each selected GPU has its own controller. The command below measures two minutes at 60% requested duty on Windows.

```powershell
.\mfc-worker-amd.exe -speed-test -device 0 -load 60 -max-temp 85 -seconds 120
```

`-load N` sets the target percentage of wall time spent processing OpenCL batches (1–100, default 100). On Windows and Linux, the worker waits between launches and accounts for timer oversleep. The first batch of a replacement job may start one slot early. Subsequent waits still account for that work. A new job, Idle or disconnect interrupts a pending wait. Batch timing excludes waits, while the overall hashrate includes them.

Set `-max-temp C` to a whole number from 40 to 90 °C (default 85). This is a temperature target. The GPU can exceed it while the worker gradually reduces duty. On Windows the worker polls AMD ADL about once a second. It uses the highest fresh temperature available for each GPU's core, hot spot or memory and makes at most one adjustment per fresh reading.

| Temperature | Action |
|---|---|
| Above the target | Reduce duty by 2 percentage points, down to 0%. |
| Exactly at the target | Keep the current duty, including a pause at 0%. |
| Below the target | Increase duty by 2 percentage points, up to `-load`. |

At 0% duty the card pauses, keeps its pool connection and follows job changes. The first fresh reading below the target resumes work at 2% duty or the requested duty, whichever is lower. The card continues with the first unprocessed nonce of the latest active job.

Use `-max-temp off` to apply only the requested duty (100% if omitted) and suppress temperature warnings. Available sensor readings remain visible. Driver protection and fan settings stay unchanged.

If no usable temperature is available, the worker runs at the requested duty, even if the card was paused. This includes a missing or ambiguous PCI match, failed reads and data at least three seconds old. A warning stays below the affected GPU's readings in the bottom panel until a fresh temperature restores control. It stays out of the job history. Redirected output includes the warning in the periodic panel snapshots. The standalone `-speed-test` prints it once per outage. Linux currently has no temperature source, so the default and numeric settings produce a warning.

```powershell
.\mfc-worker-amd.exe -speed-test -load 60 -max-temp off
```

The console shows the current duty target and thermal state. The driver's instantaneous `Load` reading can differ from `busy_pct`, the measured fraction of elapsed time in OpenCL cycles. For one-second speed-test samples, set `MFC_AMD_TIMINGS=1` for the test process. The diagnostic includes interval speed in MH/s and the raw GPU throttle flags where supported.

#### Earlier RX 480 measurements

Before percentage-based thresholds were introduced, one RX 480 8 GiB with driver 3444.0 held 48% duty for five minutes with a fixed batch of 8388608 nonces and a 90 °C stop limit. It averaged 574 MH/s at 79–84 °C. This driver had no readable hardware throttle flag. Repeat the test under the current policy to choose a duty target for your cooling and other workloads.

### AMD batch size and local speed test on Windows and Linux

Mining and `-speed-test` default to a fixed **8,388,608 nonces per OpenCL launch** on every selected AMD GPU. Omitting `-batch` is equivalent to `-batch 8388608`. Batch size is independent of `-load` and `-max-temp`, which still default to 100% and 85 °C.

Use `-batch N` to request another fixed size on every selected GPU. Supply a power of two from `131072` to `1073741824` in decimal. Large batches can require more memory and delay job changes. The last launch stops at the end of the assigned range.

Pass `-batch auto` to tune each GPU independently. By default, the worker considers batches with a 95th percentile (p95) cycle time of 10 ms or less. It chooses the smallest batch reaching at least 98% of the best eligible hashrate. A cycle includes resetting the counter and reading the results back to the CPU. Network waits are excluded.

In auto mode each GPU warms up at 131072 nonces for at least 250 ms of full batches. It doubles the size until the first p95 above the limit or the memory ceiling. The initial scan uses the median rate of three short windows and p95 across their completed batches. Each startup window ends after 20 full batches or 250 ms of GPU cycles, whichever comes first.

Once a size is selected, each window covers at least one second of full GPU cycles. Short range tails, idle time and duty pauses do not count. Tuning on live jobs advances through the assigned nonce range once.

- Three consecutive windows with p95 above the limit halve the batch. At the minimum size the worker warns once per sustained slowdown.
- After three consecutive windows within the limit, the worker compares adjacent sizes if the slowest rate is at least 95% of the fastest. The current size uses the median of those rates and the latest p95. Each neighbor gets about a second of GPU cycles, split into three equal time windows for the median rate. The worker calculates p95 over the whole probe. The same time limit and 98% selection rule apply.
- If the selected size stays the same, the next comparison waits at least 6, 12, 24 and then 30 active windows on successive checks. Three slow windows can still trigger a reduction at any time. Every size change resets the wait to three windows.

With `MFC_AMD_TIMINGS=1`, the speed test also logs comparisons that leave the batch unchanged. A latency-driven reduction reports the size that produced the slow sample next to the new size.

Run `-speed-test` without a pool, name, or wallet. These commands compare the fixed default, automatic selection and the older 131072-nonce batch with a blocking counter reset on the same GPU.

```powershell
.\mfc-worker-amd.exe -speed-test -device 0
.\mfc-worker-amd.exe -speed-test -device 0 -batch auto -batch-limit-ms 10
.\mfc-worker-amd.exe -speed-test -device 0 -batch 131072 -blocking-reset
```

On Linux, replace `.\mfc-worker-amd.exe` with `./mfc-worker-amd`. Both platforms accept `-device 0,1` or `-device all`. The following options apply only to `-speed-test`.

| Option | Effect |
|---|---|
| `-seconds N` | Measure for 1 to 3600 seconds after warm-up. The default is 60. |
| `-batch-limit-ms N` | Requires explicit `-batch auto`. Set the p95 limit to 1 to 1000 ms. The default is 10 ms. |
| `-blocking-reset` | Use the previous blocking counter write in place of the OpenCL buffer fill. |

The speed test runs selected cards sequentially. It uses a synthetic job with a zero target, excludes warm-up and any initial tuning, and counts completed nonces over wall time. The p95 limit applies only to automatic selection. The measured p95 can differ as clocks change or the worker tests a neighbor. Raising the limit can briefly delay display updates and increase memory use during tuning. Each GPU result buffer needs four bytes per nonce (32 MiB at the default size). The worker caps a buffer at half the card's memory or the driver's single-allocation limit, whichever is smaller.

#### Windows RX 480 measurements before automatic temperature control

On a Radeon RX 480 8 GiB with OpenCL driver 3444.0, the Windows x64 release build produced the following local results. Each row shows the median of three 60-second runs, excluding warm-up. The last column is the median of the three per-run p95 values.

| Batch settings | MH/s | Cycle p95, ms |
|---|---:|---:|
| 131072 with `-blocking-reset` | 357 | 0.48 |
| Auto, 8 ms, back-to-back load tests | 901 | 4.89 |
| Auto, 8 ms, 60 seconds idle before each run | 1200 | 7.39 |

The card reached 87 °C during the continuous test series. Raising the selection limit to 50–1000 ms yielded medians of 918–941 MH/s under continuous load. These measurements exclude pool communication. On a separate loopback test, p95 from receiving a new job to calling OpenCL was 6.65 ms across 60 job changes with automatic batch selection enabled. The new AMD modes still need build and hardware verification on Linux.

### Check GPU results against the CPU

The AMD, NVIDIA and Metal workers compute the first eight SHA-256 rounds once per job on the CPU. Each GPU resumes from that state for every nonce and checks the full 256-bit target. The worker verifies returned nonces on the CPU. Use `-self-test` to compare results on the first GPU with CPU SHA-256 across prefix changes, target changes and nonce boundaries.

Run `cargo test --release --features amd-opencl --lib -- --ignored --test-threads=1` on an AMD machine to check changes to each byte of `preHash`, target-only updates, large batches and partial ranges. Run `python tools/check_amd_switch.py target/release/mfc-worker-amd.exe` on Windows to exercise job replacements, idle, reconnects and range exhaustion on a loopback server. On Linux use `python3` and omit `.exe`. The script enables `MFC_AMD_TIMINGS=1` for the test process to measure the time from receiving a job to calling OpenCL for its first dispatch. It measures the wait for a new range separately.

From the repository root, run `python tools/check_amd_opencl.py` on Windows or `python3 tools/check_amd_opencl.py` on Linux to compare the OpenCL kernel against CPU SHA-256 for 60 seconds. The test requires Python 3 and an AMD OpenCL driver. Use `--gpu-index 1` to select the second AMD GPU. It runs locally and reports missed valid shares and false matches for fixed thresholds and constructed boundary cases. The boundary results include both compiler modes. An exit code of `1` flags a discrepancy.

## Verify worker share submissions

`tools/check_worker_pow.py` runs a worker executable against a loopback test server. It compares every submitted nonce with Python SHA-256 and checks the worker's count of processed nonces. The jobs include fixed thresholds, threshold boundaries in all eight digest words, and ranges that cross the 32-bit boundary or end at the largest 64-bit nonce. The test needs Python 3.10 or later and compatible hardware for the chosen executable.

```text
python tools/check_worker_pow.py PATH_TO_CPU_WORKER
python tools/check_worker_pow.py PATH_TO_AMD_WORKER --backend amd
python tools/check_worker_pow.py PATH_TO_NVIDIA_WORKER --backend nvidia
python3 tools/check_worker_pow.py PATH_TO_METAL_WORKER --backend metal
python tools/check_worker_pow.py PATH_TO_ANDROID_WORKER --adb DEVICE_SERIAL
```

Use an executable for the host OS and architecture, or an executable matching the Android device's ABI with `--adb`. The ADB mode uses `adb reverse` to reach the loopback server. Use `--device 1` to select GPU 1.

`tools/check_worker_replacement.py` checks a difficulty change while the worker is submitting results. It uses a local pool and a 128-nonce range with one known block solution. The worker must submit the solution once under the old job ID before reporting the old job's statistics. The test checks the next range separately. It repeats inconclusive attempts and fails if it cannot confirm enough replacements. Use `--rounds N` to change the default of three confirmed replacements.

```text
python tools/check_worker_replacement.py PATH_TO_CPU_WORKER --threads 1
python tools/check_worker_replacement.py PATH_TO_CPU_WORKER --threads 4
python tools/check_worker_replacement.py PATH_TO_AMD_WORKER --backend amd --batch auto
python tools/check_worker_replacement.py PATH_TO_NVIDIA_WORKER --backend nvidia
python3 tools/check_worker_replacement.py PATH_TO_METAL_WORKER --backend metal
```

The single-thread CPU test also checks cancellation by a different template and by `idle`. Timings run from the local server sending the replacement to receiving the old `job_stats` and then to completion of the new 17-nonce range.

On a machine with the matching GPU, run the hardware test for that backend. It forces a replacement after the GPU command is issued and before the host reads the results. It also checks a full result queue.

```text
cargo test --release --features amd-opencl --lib amd_shares_and_next_range_reach_the_pool -- --ignored
cargo test --release --features nvidia-cuda --lib nvidia_shares_and_next_range_reach_the_pool -- --ignored
cargo test --release --features metal-gpu --lib metal_shares_and_next_range_reach_the_pool -- --ignored
```

`python -B tools/check_amd_opencl.py --worker-fixtures` runs the same cases directly on the optimized AMD kernel in the checkout. It requires no worker executable.

<a name="nvidia-gpu-&#1085;&#1072;-windows-x64-&#1080;-linux-x64"></a>

## NVIDIA GPU on Windows x64 and Linux x64

For the Windows release, extract `mfc-worker-nvidia-windows-x64.zip` and follow the guide in the archive. [Windows NVIDIA quick start](docs/windows-nvidia-quick-start.txt)

`mfc-worker-nvidia` requires a GPU with CUDA Compute Capability 6.0 or later and a driver that supports PTX from CUDA 12.4. To build from source, install Rust and CUDA Toolkit 12.4. On Windows, add the toolkit’s `bin` directory to `PATH`. On Linux, add its `lib64` directory to the dynamic library search path. The prebuilt worker only requires the compatible NVIDIA driver. [NVIDIA Compute Capability list](https://developer.nvidia.com/cuda/gpus)

```powershell
cargo build --release --features nvidia-cuda --bin mfc-worker-nvidia
.\target\release\mfc-worker-nvidia.exe -list-devices
.\target\release\mfc-worker-nvidia.exe -self-test
.\target\release\mfc-worker-nvidia.exe -pool 'wss://POOL_DOMAIN/v1/work' -name worker-nvidia-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -device 0
```

On Linux, the executable is `./target/release/mfc-worker-nvidia`. It uses GPU `0` by default. Use `-device 0,1` or `-device all` for multiple GPUs. Each GPU opens its own connection to the pool. The panel shows each GPU’s hashrate, status, and accepted and rejected share counts.

`-self-test` compares the first GPU’s results with CPU SHA-256 results without connecting to the pool. The SHA-256 kernel comes from the original MFChain miner. [Original CUDA kernel](https://github.com/PavelMuntyan/mfcoin-2/blob/9f569b518d74235d94c9fe80334b359aa0008afd/mining/cuda-sha256.cu)

## Run in Docker

From the `mfc-worker` directory, run the container with your pool URL and wallet address.

```powershell
docker compose run --rm --build worker -pool 'wss://POOL_DOMAIN/v1/work' -name worker-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS'
```

The Docker build provides Rust. The container must be able to reach the pool URL. The worker opens an outbound WebSocket connection, so the container requires no inbound ports.

Worker names must be nonblank and fit in 64 printable ASCII bytes. Leave room for the `-gpu0` style suffix when using multiple GPUs. The worker checks the full name before connecting.

The terminal shows the block height and the assigned nonce range size, such as `4M` for four million. The share count updates in place. The completed job line shows the number of nonces processed in the same format and the average hashrate for that job across all threads. The bottom panel averages the last 10 seconds across all CPU threads. When output is redirected to a file, completed job lines are written separately.

If the connection drops, the worker stops its current job and shows when it will reconnect. The first five retries are 10 seconds apart. After that, the worker retries once a minute. When the connection returns, it waits for a fresh job and resets its retry counter. The same schedule applies when the pool is unavailable on startup.

If the pool runs on the same machine using Docker Compose with the project name `mfc-pool`, connect by service name on its private Docker network.

```powershell
docker build -t mfc-worker:local .
docker run --rm --network mfc-pool_default mfc-worker:local -pool 'ws://pool:8080/v1/work' -name worker-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS'
```

## Run on Windows with Cargo

Install stable Rust with Cargo and run this command in PowerShell from the repository root.

```powershell
cargo run --bin mfc-worker -- -pool 'ws://127.0.0.1:8080/v1/work' -name worker-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS'
```

This URL is for local testing. For a public pool, use its WSS URL.

## Protocol

The `protocol/` directory contains the `mfc-pool-protocol` Cargo package with message types shared by the pool and workers.

- The `/v1/work` connection requires the `mfc-work-v2` WebSocket subprotocol and sends `X-Worker-Name` and `X-Payout-Address` headers. The session uses that address for all shares.
- A `job` message includes `jobId`, a template with `preHash` and the network `target`, the share threshold `shareTarget`, the block height `blockHeight`, and an inclusive `nonce` range. The range boundaries are decimal strings. Each `jobId` identifies one assignment, including a new range for the same block.
- The worker computes `SHA-256(preHash || nonce_le64)`. If the hash is at or below `shareTarget`, the worker sends `submit_share` with `jobId` and `nonce` as a decimal string. The server returns `share_result`.
- When the pool changes share difficulty on the same block template, the worker stops starting new batches and checks queued and in-flight results for a pending block solution. It submits the first such solution under the old `jobId` before `job_stats` and discards remaining ordinary shares. A different template, `idle` or a disconnect cancels the old job without forwarding pending results.
- An `idle` message cancels the active job. After exhausting its range, the worker sends `next_range` with the current `jobId`.
- When the worker exhausts its range or the pool replaces or cancels the job, it sends `job_stats` with `jobId`, the number of hashes computed (`hashes`), and elapsed time (`elapsedMs`). The pool uses these measurements to size later nonce ranges.

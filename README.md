# mfc-worker

A Rust client for MFChain mining pools that support the `mfc-pool` protocol. The worker receives jobs over WebSocket, searches nonce ranges on the CPU or on an AMD, NVIDIA, or Metal-compatible GPU, and submits the shares it finds. When a new job arrives, the worker finishes its current batch before switching.

The repository contains the worker and the shared protocol. To connect, provide a pool URL, a worker name, and a public MFChain address for share accounting. The worker accepts `mfcx1…`, `tmfcx1…`, and 32-byte `AccountId` values in `0x…` format.

For public pools, use `wss://POOL_DOMAIN/v1/work`, replacing `POOL_DOMAIN` with the hostname from your pool’s instructions. The worker verifies the TLS certificate chain and hostname. Local pools, SSH tunnels, and private Docker networks can use `ws://`.

## Downloads

Download the ZIP and the matching `.sha256` file from the **Assets** section of the release. Each archive in newer releases contains one worker and its quick-start guide. [GitHub Releases](https://github.com/lososeg/mfc-worker/releases)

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

GitHub Actions publishes the archives and checksums when a version tag is pushed. Builds on `master` also upload artifacts to the workflow run page. [Build worker release archives](https://github.com/lososeg/mfc-worker/actions/workflows/windows-x64.yml)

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
- An `idle` message cancels the active job. After exhausting its range, the worker sends `next_range` with the current `jobId`.
- When the worker exhausts its range or the pool replaces or cancels the job, it sends `job_stats` with `jobId`, the number of hashes computed (`hashes`), and elapsed time (`elapsedMs`). The pool uses these measurements to size later nonce ranges.

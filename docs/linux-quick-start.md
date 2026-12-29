# mfc-worker for Linux x64

The release builds target Ubuntu 22.04 x64 (glibc 2.35). Run these commands from the directory containing the CPU archive and its checksum.

```sh
sha256sum --check mfc-worker-linux-x64.zip.sha256
unzip mfc-worker-linux-x64.zip
```

For AMD use `mfc-worker-amd-linux-x64.zip` and its checksum. You need an AMD GPU, an OpenCL loader, and an AMD OpenCL driver with OpenCL 1.2 and a working kernel compiler.

For NVIDIA use `mfc-worker-nvidia-linux-x64.zip` and its checksum. You need a GPU with compute capability 6.0 or higher and an NVIDIA driver that supports PTX from CUDA 12.4. The executable embeds the compiled CUDA kernel.

GPU workers offer `-list-devices` and `-self-test` to check the first card locally. These commands check the AMD worker.

```sh
./mfc-worker-amd -list-devices
./mfc-worker-amd -self-test
```

Replace `YOUR_PUBLIC_MFCHAIN_ADDRESS` with your public payout address. Replace `POOL_DOMAIN` with the pool DNS name and run the command for the type of worker you downloaded.

```sh
./mfc-worker -pool 'wss://POOL_DOMAIN/v1/work' -name cpu-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -threads 2
./mfc-worker-amd -pool 'wss://POOL_DOMAIN/v1/work' -name amd-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -device 0
./mfc-worker-nvidia -pool 'wss://POOL_DOMAIN/v1/work' -name nvidia-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -device 0
```

The CPU worker defaults to `-cpu-hash auto`. It uses `sha2` when SHA-NI is available and `prefix8` otherwise. The CPU panel shows the selection. Use `-cpu-hash sha2` or `-cpu-hash prefix8` to choose manually.

Use `-device 0,1` or `-device all` to run several GPUs in one process. Each selected GPU connects separately with the same wallet. The Linux GPU panel shows per-card status, hash rates, and share counts. Press Ctrl+C to stop a worker.

All three workers accept `-load N` to set the target active time per CPU mining thread or GPU from 1 to 100% (default 100%). A job change interrupts any wait between batches. Load and batch size are independent.

- **CPU** — each thread checks for a job change every `4096` nonces by default. To change the interval, set `-batch N` to a power of two from `64` to `65536`.
- **AMD and NVIDIA** — each GPU processes `8388608` nonces per launch by default. Set `-batch N` to a power of two from `131072` to `1073741824` or use `-batch auto` to tune each card independently. Auto selects the smallest batch reaching at least 98% of the best rate among batches with a p95 cycle time of 10 ms or less.

Only the AMD worker accepts `-max-temp 40` through `-max-temp 90` (default 85) and `-max-temp off` on Linux. It currently has no temperature source. With a numeric or default limit it runs at the requested load and shows a warning under each affected GPU in the bottom panel. The standalone speed test prints the warning once per card. Use `-max-temp off` to suppress the warning.

To measure AMD speed locally without a wallet or pool, choose the fixed default, automatic selection or the older batch size and blocking counter reset.

```sh
./mfc-worker-amd -speed-test -device 0
./mfc-worker-amd -speed-test -device 0 -batch auto -batch-limit-ms 10
./mfc-worker-amd -speed-test -device 0 -batch 131072 -blocking-reset
```

The AMD speed test uses the same `-batch` and `-load` settings as mining. Only `-speed-test` accepts `-seconds N` (1 to 3600, default 60), `-blocking-reset` and `-batch-limit-ms N` (1 to 1000, default 10). To use `-batch-limit-ms`, include `-batch auto` explicitly.

If extraction did not preserve the execute permission, use `chmod +x` with the binary name.

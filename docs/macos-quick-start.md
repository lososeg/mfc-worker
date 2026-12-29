# MFChain worker for macOS

Use the arm64 archive on Apple Silicon and x64 on Intel Macs running macOS 12 or newer. Each ZIP contains one executable. Download its matching .sha256 file and verify the archive in Terminal before extracting it, for example:

```sh
shasum -a 256 -c mfc-worker-metal-macos-arm64.zip.sha256
```

Open Terminal in the extracted folder. Set your pool hostname and public payout address. Never enter wallet recovery words or private keys.

```sh
POOL='wss://POOL_DOMAIN/v1/work'
WALLET='YOUR_PUBLIC_MFCHAIN_ADDRESS'
```

Both workers accept `-load N` to set the target active time per CPU mining thread or GPU from 1 to 100% (default 100%). For example, add `-load 75` to target three quarters of the time. The macOS workers do not adjust the load based on temperature.

## CPU archive

```sh
./mfc-worker -pool "$POOL" -name mac-cpu-1 -wallet "$WALLET" -threads 1
```

Each thread checks for a job change every `4096` nonces by default. To change the interval, set `-batch N` to a power of two from `64` to `65536`.

The CPU worker defaults to `-cpu-hash auto`. It selects `sha2` with hardware SHA support and `prefix8` otherwise. Check the CPU panel for the selection. To compare performance, try `-cpu-hash sha2` and `-cpu-hash prefix8` with the same thread count and load.

## Metal archive

A Metal-capable GPU is required. The first two commands run offline. The self-test compares GPU 0 with CPU SHA-256.

```sh
./mfc-worker-metal -list-devices
./mfc-worker-metal -self-test
./mfc-worker-metal -pool "$POOL" -name mac-metal-1 -wallet "$WALLET" -device 0
```

Use `-device 0,1` or `-device all` for multiple GPUs. Each selected GPU opens its own pool session. Use different names for CPU and GPU workers. Press Ctrl+C to stop.

Metal processes `8388608` nonces per launch by default. Set `-batch N` to a power of two from `131072` to `1073741824` or use `-batch auto` to tune each GPU independently. Auto selects the smallest batch reaching at least 98% of the best rate among batches with a p95 cycle time of 10 ms or less.

These builds are not Apple-notarized. Verify the source and checksum before approving any macOS security prompt. If extraction lost executable permissions, use `chmod +x ./mfc-worker` or `chmod +x ./mfc-worker-metal`.

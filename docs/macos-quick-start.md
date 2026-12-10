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

## CPU archive

```sh
./mfc-worker -pool "$POOL" -name mac-cpu-1 -wallet "$WALLET" -threads 1
```

## Metal archive

A Metal-capable GPU is required. The first two commands run offline. The self-test compares GPU 0 with CPU SHA-256.

```sh
./mfc-worker-metal -list-devices
./mfc-worker-metal -self-test
./mfc-worker-metal -pool "$POOL" -name mac-metal-1 -wallet "$WALLET" -device 0
```

Use `-device 0,1` or `-device all` for multiple GPUs. Each selected GPU opens its own pool session. Use different names for CPU and GPU workers. Press Ctrl+C to stop.

These builds are not Apple-notarized. Verify the source and checksum before approving any macOS security prompt. If extraction lost executable permissions, use `chmod +x ./mfc-worker` or `chmod +x ./mfc-worker-metal`.

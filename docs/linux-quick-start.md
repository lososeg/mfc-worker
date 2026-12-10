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

Use `-device 0,1` or `-device all` to run several GPUs in one process. Each selected GPU connects separately with the same wallet. The Linux GPU panel shows per-card status, hash rates, and share counts. Press Ctrl+C to stop a worker.

If extraction did not preserve the execute permission, use `chmod +x` with the binary name.

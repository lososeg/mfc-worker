# CPU worker on Android ARM64

## Run in Termux

Check your phone’s architecture with `getprop ro.product.cpu.abi`. This build targets `arm64-v8a`. Download `mfc-worker-android-arm64.zip`, extract it, and place `mfc-worker` in your phone’s Downloads folder. In Termux, grant access to Downloads and copy the executable into your home directory. [GitHub Releases](https://github.com/lososeg/mfc-worker/releases)

```sh
termux-setup-storage
cp "$HOME/storage/downloads/mfc-worker" "$HOME/mfc-worker"
chmod 700 "$HOME/mfc-worker"
"$HOME/mfc-worker" -help
```

Replace the test pool hostname and the public MFChain address. Use one thread for the first run.

```sh
"$HOME/mfc-worker" -pool 'wss://TEST_POOL_HOST/v1/work' -name android-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -threads 1
```

Use `-load N` to set the target active time per mining thread from 1 to 100% (default 100%). For example, add `-load 50` to target half the time on one thread. Each thread checks for a job change every `4096` nonces by default. Set `-batch N` to a power of two from `64` to `65536` to change that interval. The Android worker shows temperature readings for monitoring only.

After connecting, the worker shows the block height and job size. Each completed job line shows how many nonces were processed and the average hashrate for that job. On the test pool, check accepted shares and `job_stats` for `android-1`. Disable networking on the phone until the reconnect message appears, then enable it again and verify that a new job arrives. Press Ctrl+C to stop. Record the phone model, Android version, thread count, run duration, hashrate after warm-up, and any signs of heating.

The panel at the bottom of Termux shows available CPU temperature, clock speed, usage, and memory readings. Battery temperature and charge are displayed separately. `Thermal` shows the thermal status reported by Android. When a reading is unavailable or Termux lacks access to it, the worker displays `N/A` and keeps running. When output is redirected, the worker logs a plain-text summary roughly every 10 seconds.

The default `-cpu-hash auto` uses `sha2` when the device reports ARM SHA2 support and `prefix8` otherwise. The CPU panel shows the selection. Use `-cpu-hash sha2` or `-cpu-hash prefix8` to choose manually.

## Build on Windows

Install Android NDK r27d (`27.3.13750724`). If you installed it through the Android SDK, adjust the SDK path below as needed. Run the commands from the repository root. The build was tested with Rust `1.100.1`. It targets Android API level 21 and aligns ELF segments to 16 KiB. Verify compatibility on your phone. [Android NDK r27d](https://github.com/android/ndk/releases/tag/r27d) · [Build with the NDK](https://developer.android.com/ndk/guides/other_build_systems) · [ELF alignment](https://developer.android.com/guide/practices/page-sizes#compile-r27) · [Rust Android targets](https://doc.rust-lang.org/rustc/platform-support/android.html)

```powershell
rustup target add aarch64-linux-android
$ndk = "$env:LOCALAPPDATA\Android\Sdk\ndk\27.3.13750724"
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = "$ndk\toolchains\llvm\prebuilt\windows-x86_64\bin\clang.exe"
$env:CC_aarch64_linux_android = $env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER
$env:CFLAGS_aarch64_linux_android = '--target=aarch64-linux-android21'
$env:AR_aarch64_linux_android = "$ndk\toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-ar.exe"
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS = '-C link-arg=--target=aarch64-linux-android21'
cargo rustc --release --target aarch64-linux-android --bin mfc-worker -- -C 'link-arg=-Wl,-z,max-page-size=16384' -C 'link-arg=-Wl,-z,common-page-size=16384'
```

The executable is at `target/aarch64-linux-android/release/mfc-worker`. Follow the Termux instructions above to copy it to the phone and run it.

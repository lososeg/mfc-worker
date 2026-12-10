# CPU-воркер на Android ARM64

## Запуск в Termux

Проверь архитектуру командой `getprop ro.product.cpu.abi`. Для этой сборки ожидается `arm64-v8a`. Скачай `mfc-worker-android-arm64.zip`, распакуй его и помести файл `mfc-worker` в папку загрузок телефона. В Termux открой доступ к загрузкам и скопируй файл в домашнюю папку, откуда его можно запустить. [GitHub Releases](https://github.com/lososeg/mfc-worker/releases)

```sh
termux-setup-storage
cp "$HOME/storage/downloads/mfc-worker" "$HOME/mfc-worker"
chmod 700 "$HOME/mfc-worker"
"$HOME/mfc-worker" -help
```

Подставь адрес тестового пула и свой публичный адрес MFChain. Первый прогон проведи на одном потоке.

```sh
"$HOME/mfc-worker" -pool 'wss://TEST_POOL_HOST/v1/work' -name android-1 -wallet 'YOUR_PUBLIC_MFCHAIN_ADDRESS' -threads 1
```

После подключения воркер покажет номер блока и размер задания. В завершённой строке задания появятся число обработанных nonce и хешрейт. Сверь принятые шары и замеры `job_stats` по имени `android-1` на тестовом пуле. Выключи сеть на телефоне, дождись сообщения о переподключении, затем включи её и проверь получение нового задания. Для остановки нажми Ctrl+C. В журнале прогона укажи модель, версию Android, число потоков, длительность, хешрейт после прогрева и наблюдения по нагреву.

Панель внизу Termux показывает доступные температуру и частоту CPU, загрузку и память. Температура и заряд батареи выведены отдельно. Поле `Thermal` показывает уровень тепловой нагрузки, который сообщает Android. Когда какого-либо показания нет или оно закрыто для Termux, воркер показывает `N/A` и продолжает работать. При перенаправлении вывода сводка записывается обычным текстом примерно раз в 10 секунд.

## Сборка на Windows

Установи Android NDK r27d (`27.3.13750724`). Если он установлен через Android SDK, поправь путь ниже под свою папку SDK. Выполняй команды из корня репозитория. Для сборки использован Rust `1.100.1`. Цель сборки — Android API 21, а сегменты ELF выровнены на 16 КиБ. Фактическую совместимость нужно проверить на телефоне. [Android NDK r27d](https://github.com/android/ndk/releases/tag/r27d) · [Сборка с NDK](https://developer.android.com/ndk/guides/other_build_systems) · [Выравнивание ELF](https://developer.android.com/guide/practices/page-sizes#compile-r27) · [Цели Android в Rust](https://doc.rust-lang.org/rustc/platform-support/android.html)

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

Готовый файл находится в `target/aarch64-linux-android/release/mfc-worker`. Для первого прогона установи его на телефон по инструкции выше.

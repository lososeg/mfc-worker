# mfc-worker

Rust-клиент для майнинг-пулов MFChain, поддерживающих протокол `mfc-pool`. Воркер получает задания по WebSocket, перебирает `nonce` на CPU, AMD GPU, NVIDIA GPU или GPU с поддержкой Metal и отправляет найденные шары. При смене задания воркер прекращает старый поиск по завершении текущей пачки вычислений.

Репозиторий содержит исходники клиента и протокола. Для подключения нужны адрес работающего пула, имя воркера и публичный адрес MFChain для учёта шар. Поддерживаются `mfcx1…`, `tmfcx1…` и 32-байтовый `AccountId` в формате `0x…`.

Для подключения через интернет используй `wss://POOL_DOMAIN/v1/work`, где `POOL_DOMAIN` — DNS-имя из инструкции пула. Воркер проверяет цепочку TLS-сертификата и имя хоста. Для локального пула, SSH-туннеля и общей приватной сети Docker доступны адреса `ws://`.

## Готовые сборки

Выбери ZIP и одноимённый файл `.sha256` в разделе **Assets** нужной версии. В новых релизах каждый архив содержит один воркер и инструкцию. [GitHub Releases](https://github.com/lososeg/mfc-worker/releases)

| Воркер | ZIP | Бинарник |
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

GitHub Actions публикует архивы и их контрольные суммы после пуша тега версии. Сборки ветки `master` также выкладывают файлы на странице прогона. [Build worker release archives](https://github.com/lososeg/mfc-worker/actions/workflows/windows-x64.yml)

## Windows x64, CPU

Чтобы проверить архив, выполни команду в папке загрузки и сравни значение `Hash` с первыми 64 символами файла `.sha256` без учёта регистра.

```powershell
Get-FileHash -Algorithm SHA256 .\mfc-worker-windows-x64.zip
```

Распакуй ZIP, открой PowerShell в распакованной папке и запусти воркер с адресом своего пула и публичным адресом кошелька.

```powershell
.\mfc-worker.exe -pool 'wss://POOL_DOMAIN/v1/work' -name worker-1 -wallet '<публичный адрес MFChain>' -threads 2
```

`-name` и `-wallet` обязательны. По умолчанию `-pool` указывает на `ws://127.0.0.1:8080/v1/work`, а `-threads` равен `1`. Адрес по умолчанию подходит для локального пула или SSH-туннеля. Для справки запусти `mfc-worker.exe -help`.

Внизу консоли закреплена панель CPU с загрузкой, частотой, использованием памяти и температурой. Температура CPU доступна, когда её публикует Windows или запущенный LibreHardwareMonitor либо OpenHardwareMonitor. Общая зона ACPI показана отдельно. Недоступные показания отмечены `N/A`.

## Linux x64

Выбери архив для своего оборудования. Для AMD нужен OpenCL-драйвер с поддержкой OpenCL 1.2, для NVIDIA — драйвер с поддержкой CUDA 12.4. [Инструкция для Linux](docs/linux-quick-start.md)

## macOS

Для Apple Silicon выбирай ARM64, для Intel — x64. В каждом ZIP один бинарник и [инструкция](docs/macos-quick-start.md). CPU и Metal можно запускать отдельно с разными именами. Для GPU нужен доступный в macOS Metal-драйвер. Команда `-list-devices` выводит устройства, `-self-test` сверяет GPU №0 с CPU без подключения к пулу. Поддерживаются `-device 0,1` и `-device all`.

Локальная сборка на Mac с Rust и Xcode Command Line Tools:

```sh
cargo build --release --bin mfc-worker
cargo build --release --features metal-gpu --bin mfc-worker-metal
./target/release/mfc-worker-metal -self-test
```

## Android ARM64

Распакуй `mfc-worker-android-arm64.zip` и запусти бинарник `mfc-worker` в Termux. [Сборка и запуск на Android](docs/android-quick-start.md)

## AMD GPU на Windows x64

`mfc-worker-amd.exe` требует AMD GPU с драйвером Windows и поддержкой OpenCL 1.2 или новее. Для списка устройств, проверки первой карты и запуска используй PowerShell в папке с EXE.

```powershell
.\mfc-worker-amd.exe -list-devices
.\mfc-worker-amd.exe -self-test
.\mfc-worker-amd.exe -pool 'wss://POOL_DOMAIN/v1/work' -name amd-1 -wallet '<публичный адрес MFChain>' -device all
```

`-self-test` сравнивает результаты первой карты с SHA-256 на CPU локально. Без `-device` запускается карта `0`. Для нескольких карт укажи их индексы через запятую, например `-device 0,1`, или используй `-device all`. Каждая карта подключается к тому же пулу со своим заданием и тем же кошельком. При выборе нескольких карт пул видит их как `amd-1-gpu0`, `amd-1-gpu1` и так далее.

Строка задания показывает номер блока, размер диапазона nonce, найденные и принятые шары. При смене задания итоговая строка остаётся выше и показывает обработанные nonce и средний хешрейт задания. При работе с несколькими картами строки помечаются индексом GPU.

Внизу окна закреплена панель с общим хешрейтом, состоянием и показателями каждой карты. Драйвер AMD ADL передаёт доступные показания температуры GPU и горячей точки, загрузки GPU, частот, занятой VRAM, мощности чипа и оборотов вентилятора. Недоступные поля помечаются `N/A`. При перенаправлении в файл итоговые строки заданий записываются отдельно, а сводка датчиков выводится обычным текстом примерно раз в 10 секунд.

Для сборки из исходников на Windows выполни `cargo build --release --features amd-opencl --bin mfc-worker-amd`. OpenCL загружается из драйвера при запуске, поэтому SDK для сборки не требуется.

## NVIDIA GPU на Windows x64 и Linux x64

Для готовой сборки Windows распакуй `mfc-worker-nvidia-windows-x64.zip` и следуй инструкции из архива. [Запуск из ZIP](docs/windows-nvidia-quick-start.txt)

Для `mfc-worker-nvidia` нужна карта с CUDA Compute Capability 6.0 или выше и драйвер NVIDIA с поддержкой PTX из CUDA 12.4. Для сборки установи Rust, CUDA Toolkit 12.4 и добавь библиотеку NVRTC в путь поиска библиотек. На Windows добавь каталог `bin` CUDA Toolkit в `PATH`, на Linux добавь каталог `lib64` в путь загрузчика. Для запуска готового файла достаточно драйвера NVIDIA. [Список GPU и Compute Capability](https://developer.nvidia.com/cuda/gpus)

```powershell
cargo build --release --features nvidia-cuda --bin mfc-worker-nvidia
.\target\release\mfc-worker-nvidia.exe -list-devices
.\target\release\mfc-worker-nvidia.exe -self-test
.\target\release\mfc-worker-nvidia.exe -pool 'wss://POOL_DOMAIN/v1/work' -name worker-nvidia-1 -wallet '<публичный адрес MFChain>' -device 0
```

На Linux путь к файлу — `./target/release/mfc-worker-nvidia`. По умолчанию используется карта `0`. Передай `-device 0,1` или `-device all`, чтобы запустить несколько карт. Пул получает отдельное соединение от каждой карты. Панель показывает хешрейт, состояние и число принятых и отклонённых шар по каждой карте.

Команда `-self-test` проверяет результаты первой карты по CPU SHA-256 без подключения к пулу. Ядро SHA-256 адаптировано из оригинального майнера MFChain. [Исходное CUDA-ядро](https://github.com/PavelMuntyan/mfcoin-2/blob/9f569b518d74235d94c9fe80334b359aa0008afd/mining/cuda-sha256.cu)

## Запуск в Docker

В PowerShell из каталога `mfc-worker` задай параметры подключения и запусти контейнер:

```powershell
docker compose run --rm --build worker -pool 'wss://POOL_DOMAIN/v1/work' -name worker-1 -wallet '<публичный адрес MFChain>'
```

Rust на хосте для Docker-сборки не нужен. Адрес пула должен быть доступен из контейнера. Воркеры устанавливают исходящее WebSocket-соединение, поэтому открывать входящие порты для контейнера не нужно.

В терминале воркер выводит высоту блока и размер выданного диапазона nonce в компактном виде, например `4M` для четырёх миллионов. Счётчик найденных шар обновляется на месте. В итоговой строке воркер показывает число обработанных nonce в том же формате и средний хешрейт всех потоков. При перенаправлении вывода в файл записываются итоговые строки.

При потере соединения воркер завершает текущее задание и сообщает, через сколько секунд повторит подключение. Первые пять попыток идут с интервалом 10 секунд, затем воркер пробует раз в минуту. После восстановления связи воркер ждёт новое задание пула, а счётчик попыток сбрасывается. Если пул недоступен при запуске, действует тот же график.

Если пул уже запущен нашим `compose.yaml` на той же машине с именем проекта `mfc-pool`, воркер может подключиться к нему по имени сервиса во внутренней сети Docker:

```powershell
docker build -t mfc-worker:local .
docker run --rm --network mfc-pool_default mfc-worker:local -pool 'ws://pool:8080/v1/work' -name worker-1 -wallet '<публичный адрес MFChain>'
```

## Запуск на Windows через Cargo

Для сборки напрямую нужен актуальный стабильный Rust с Cargo.

Из каталога репозитория выполни в PowerShell:

```powershell
cargo run --bin mfc-worker -- -pool 'ws://127.0.0.1:8080/v1/work' -name worker-1 -wallet '<публичный адрес MFChain>'
```

Адрес в примере предназначен для локальной проверки. Для публичного пула укажи его WSS-адрес.

## Протокол

В `protocol/` находится отдельный Cargo-пакет `mfc-pool-protocol` с типами сообщений, общими для пула и воркеров.

- Подключение к `/v1/work` требует WebSocket-подпротокол `mfc-work-v2` и передаёт `X-Worker-Name` и `X-Payout-Address`. Сессия использует этот адрес для всех своих шар.
- В сообщении `job` сервер передаёт `jobId`, шаблон с `preHash` и сетевым порогом `target`, порог шар `shareTarget`, высоту блока `blockHeight` и включительный диапазон `nonce`. Границы диапазона передаются десятичными строками. `jobId` идентифицирует конкретное задание, включая выдачи новых диапазонов для того же блока.
- Воркер считает `SHA-256(preHash || nonce_le64)`. Для хеша не выше `shareTarget` он отправляет `submit_share` с `jobId` и десятичной строкой `nonce`. Сервер возвращает `share_result`.
- Сообщение `idle` отзывает текущее задание. После исчерпания диапазона воркер запрашивает следующий через `next_range` с текущим `jobId`.
- При полном переборе диапазона, смене шаблона или отзыве задания воркер передаёт `job_stats` с `jobId`, числом вычислений `hashes` и временем `elapsedMs`. Пул использует эти замеры для размера следующих диапазонов.

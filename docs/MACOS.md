# Сборка и запуск на macOS (Apple Silicon, M1)

Проект адаптирован для macOS arm64 поверх исходной Windows-версии.
Windows-сборка не затронута (все изменения за `#[cfg(not(windows))]` /
`#[cfg(target_os = "macos")]`).

## Требования

- macOS 13.4+ (Apple Silicon): практический минимум задаёт ONNX Runtime
  1.23.2 (minos 13.4); проверено на macOS 13.7.8 Ventura
- Rust 1.85+, Xcode Command Line Tools
- onnxruntime **macOS arm64 ≥ 1.23** (ORT_API_VERSION = 23):

```bash
mkdir -p deps
curl -sL https://github.com/microsoft/onnxruntime/releases/download/v1.23.2/onnxruntime-osx-arm64-1.23.2.tgz -o deps/ort.tgz
tar -xzf deps/ort.tgz -C deps
mv deps/onnxruntime-osx-arm64-1.23.2 deps/onnxruntime
```

Автопоиск dylib (без ручных настроек) проверяет `deps/onnxruntime/lib/libonnxruntime.dylib`
от корня проекта; иначе переменная `ORT_DYLIB_PATH` или путь в настройках GUI.

- Модели: `models/ru-v2-fast`, `models/ru-v2-slow` от корня проекта
  (симлинк на внешний диск допустим — см. ниже про симлинки).

## Сборка и тесты

```bash
cargo build --release -p pockettts-gui-rust   # GUI: target/release/PocketTTS-GUI-Rust
cargo test --workspace                        # 381 passed / 0 failed / 23 ignored (2026-11-29)
```

## Параллельная обработка (G6.8)

Диапазоны P/W/C/T определяются реальными характеристиками компьютера
(N = `available_parallelism`, без таблиц процессоров): P 1..=N,
W 1..=floor(N/P), C 1..=P×W, T 1..=16. Профили «Оптимальный»/
«Производительный» задают цель по N, модели и точности (G6.10).

**RAM — предупреждение, не запрет (PR №3).** До v1.2 включительно
эвристическая оценка доступной памяти была жёстким допуском запуска и
урезала профили; на 16-ГиБ Mac при обычной фоновой нагрузке это блокировало
даже один Pocket. Теперь оценка (нативный `host_statistics64`, формула v4:
`free` + file-backed inactive с учётом давления; см.
`docs/PARALLEL_LIMITS.md` §4) — только диагностический ориентир: перед
запуском GUI показывает предупреждение («Оценка потребности с запасом: …;
оценка доступной: …; возможна нехватка памяти, синтез будет запущен с
выбранными параметрами»), кнопка «Запустить синтез» остаётся доступной.
Жёстко проверяются только структурные ограничения P/W/C/T. Реальные
ошибки выделения памяти обрабатываются штатно; защита от OOM-kill самого
GUI не обещается. Отчёт — `docs/RAM_ADVISORY_HOTFIX.md`.
Real-тесты включают настоящие detect()/detect_fresh() через thread-local
`with_real_measurement()` (process-global env не нужен;
`SHTORM_GUI_RAM_ASSUME_MB` удалён).

Реальная приёмка RAM advisory на этой машине (single/batch, P1/P2,
FP32/INT8, отмена/перезапись, паритет):

```bash
ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
cargo test -p pockettts-gui-rust --release --lib real_ramh_acceptance \
  -- --ignored --nocapture --test-threads=1
```

Реальная матрица на этой машине (исследовательский harness; пропуск —
только по критическому давлению/занятому swap, не по оценке):

```bash
ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib \
SHTORM_TEST_VOICE="/Volumes/T7/Temp/models/Microsoft Brian.wav" \
cargo test -p pockettts-gui-rust --release --lib real_g68_m1_matrix \
  -- --ignored --nocapture --test-threads=1
```

## Ускорение на M1

Замеры MacBook Air M1 (модель ru-v2-fast, короткий чанк):

| Конфигурация | NeuralNetwork (дефолт CoreML) | MLProgram |
|---|---|---|
| CPU EP (NEON-сборка onnxruntime), по умолчанию | **0.47–0.49** | — |
| CoreML: mimi_encoder | падает | 1.95 |
| CoreML: text_conditioner | 0.54 | 0.49 |
| CoreML: flow_lm_flow | 0.71 | 0.83 |
| CoreML: flow_lm_main / mimi_decoder | падает | **крах процесса** (SIGABRT) |

Проверены оба формата компиляции CoreML: `SHTORM_MAC_COREML_FORMAT=
mlprogram|neuralnetwork` (по умолчанию neuralnetwork). MLProgram снимает
часть падений («Error computing NN outputs» у mimi_encoder), но на
stateful-графах `flow_lm_main`/`mimi_decoder` процесс АВАРИЙНО завершается
внутри Metal-компилятора Apple (MPSGraph `MLIR pass manager failed` на
`mps.matmul` с динамическим шейпом 1×1×1 — баг macOS 13, не перехватывается
Rust). Ни в одной конфигурации CoreML НЕ БЫСТРЕЕ CPU EP. Поэтому **по
умолчанию используется CPU EP** — он и есть эффективное ускорение M1.
CoreML остаётся опционально:

```bash
SHTORM_MAC_COREML=1                  # все графы (для экспериментов)
SHTORM_MAC_COREML=text_conditioner   # выборочные графы
SHTORM_MAC_COREML=flow_lm_flow
SHTORM_MAC_COREML_FORMAT=mlprogram   # формат компиляции (эксперименты)
```

## Отличия от Windows-реализации

- **IPC** (`crates/gui/src/ipc.rs`): Named Pipes → доменные сокеты AF_UNIX.
  Протокол и кадрирование (u32 LE + JSON/PCM) не изменились.
- **Проверка PID клиента**: `LOCAL_PEERPID` (getsockopt сразу после `accept()`,
  pid кэшируется — после закрытия сокета клиентом ядро отдаёт ENOTCONN);
  Linux — `SO_PEERCRED`. Подмена pid клиентом невозможна.
- **Job Object** (KILL_ON_JOB_CLOSE) на Unix отсутствует; защиту даёт сам
  протокол: гибель GUI рвёт сокет, воркер завершается по EOF + watchdog.
- **Малый буфер канала** (тесты зависшей записи E2E-M1): Windows-ёмкость пипа →
  `SO_SNDBUF` принятого сокета.
- **Защита путей**: симлинки системных каталогов macOS (`/var`, `/tmp` →
  `/private/...`) разрешаются канонизацией префикса; симлинки внутри
  пользовательского дерева по-прежнему дают отказ.
- **Автопоиск ORT**: `libonnxruntime.dylib` вместо `onnxruntime.dll`.
- **CUDA** остаётся только в Windows-сборке (`cfg(windows)` в Cargo.toml).

## Известные ограничения

- `--device cuda` на macOS недоступен (нет CUDA EP в macOS-сборке ort).
- dev-запуск из `target/release`: mp3/opus требуют `ffmpeg` в PATH
  (в готовом .app используется встроенный ffmpeg, см. ниже).

## Готовый .app bundle (автономная поставка)

Помимо dev-запуска из `target/release`, проект собирается в автономный
`PocketTTS-GUI-Rust.app` (модели + ONNX Runtime + статический FFmpeg
внутри, настройки в `~/Library/Application Support`, результаты по
умолчанию в `~/Documents/PocketTTS-GUI-Rust/Output`, ad-hoc подпись без
Developer ID):

```bash
./tools/fetch-ffmpeg-prebuilt.sh   # один раз: закреплённый статический ffmpeg
./tools/build-app-bundle.sh        # dist/PocketTTS-GUI-Rust.app + ZIP
```

Подробности: `docs/MACOS_APP_BUNDLE.md`, инструкция первого запуска —
`INSTALL_MACOS.md`.

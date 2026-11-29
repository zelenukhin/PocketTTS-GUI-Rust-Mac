# AGENTS.md — постоянные инструкции для агентов ZCode в этом проекте

Проект: приложение **PocketTTS-GUI-Rust** — нативный **macOS (Apple
Silicon)** GUI для Pocket-TTS на Rust. Корень репозитория —
`/Volumes/T7/Zcode/PocketTTS-GUI-Rust-Mac` (ветка `master`). Проект —
macOS-порт исходной Windows-версии; Windows/CUDA-история (этапы A*, G*,
CUDA-P*) — в `docs/HISTORY_WINDOWS.md` и upstream-репозитории
`zelenukhin/PocketTTS-GUI-Rust`; к текущей сборке она не относится, CUDA из
macOS-кода удалена (198ac30). Оперативное состояние — **HANDOFF.md**
(читать первым). Этот файл — только постоянные правила.

## Назначение проекта

- Нативный macOS GUI для Pocket-TTS (порт Python `pocket-tts_gui.py`;
  оригинал — исторический эталон паритета, на этой машине его нет).
- Модели: **Shtorm-PocketTTS-RU v2 fast/slow** (ONNX): рабочий каталог
  `models/ru-v2-fast|slow` от корня репозитория; исходники PyTorch-моделей —
  `/Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2` (READ-ONLY).
- ONNX Runtime (`ort` 2.0.0-rc.11, load-dynamic, `ORT_DYLIB_PATH` или
  автопоиск `deps/onnxruntime/lib/libonnxruntime.dylib`). Единственное
  устройство — CPU; CoreML EP — ОПЦИОНАЛЬНО, поузловый фолбэк на CPU,
  выключен по умолчанию (env `SHTORM_MAC_COREML` / `SHTORM_MAC_COREML_FORMAT`,
  эксперименты — docs/MACOS.md и research-отчёт).
- Исследовательские эксперименты CoreML/MLX (research/apple_acceleration/)
  требовали строгого FP32 — это ограничение ИССЛЕДОВАНИЯ, не приложения:
  основное приложение поддерживает FP32 (по умолчанию) и INT8 (см. ниже);
  MLX в приложении не используется, замена ORT на MLX — только по отдельному
  заданию (выводы — research/apple_acceleration/RESULTS.md).
- **Точность графов (G6.3).** FP32 — исходный режим и значение по умолчанию
  (все пять графов FP32). INT8 — только ЯВНЫЙ выбор (варианты списка
  «Модель» Fast/Slow INT8): динамически-квантованные
  `flow_lm_main_int8/flow_lm_flow_int8/mimi_decoder_int8` + всегда-FP32
  `mimi_encoder/text_conditioner` (INT8-версий нет); молчаливое
  переключение точностей запрещено (отсутствие файла — явная ошибка).
  FP16/BF16 запрещены. Подробности — `docs/G6_3_INT8.md`.
- **RAM — предупреждение, а не условие запуска (PR №3, RAM ADVISORY
  HOTFIX; регрессия v1.2).** Жёсткие — только структурные инварианты
  P/W/C/T (`is_within_cpu_limits`). Эвристическая оценка доступной RAM (v4)
  и ориентиры 1100/700 МиБ + резерв 1500 МиБ — приблизительная диагностика:
  при обычной фоновой нагрузке macOS оценка систематически занижена (на
  M1 16 ГиБ 1140–2900 МиБ при успешных прогонах 1–2 Pocket FP32 без swap).
  Не возвращать жёсткий допуск запуска, урезание профилей или подгонку
  оценки (кредит/резерв) без отдельного задания; цель профиля зависит
  только от N, модели и точности. `SHTORM_GUI_RAM_ASSUME_MB` удалён —
  не восстанавливать (synthetic caps — только thread-local инъекция в
  тестах). Профили не пересчитываются между кадрами и во время задания.
- Не менять семантику EOS, seed, чанкования, пауз и синтеза без явного
  задания. Исправленный приоритет «конец абзаца > soft_break» в паузах —
  согласованная семантика (расхождение с Python задокументировано в
  `docs/BENCHMARKS.md` / golden-тестах).
- Исходный Python PocketTTS-GUI — исторический эталон golden-паритета
  (машина Windows-эпохи; golden-файлы уже в `tests/golden/`, для прогона
  тестов Python не нужен).

## Архитектура (Cargo workspace)

- `crates/shtorm-engine` — ONNX-движок (порт teratts-android `pocket.rs`:
  BPE-токенизатор на чистом Rust, stateful-графы, EOS/анти-повторы,
  `Device::Cpu` (единственное устройство — CUDA удалена); `denoise.rs` —
  DPDFNet; `dsp.rs` — trim/fade). Файлы: `src/pocket.rs` (ядро),
  `src/denoise.rs`, `src/dsp.rs`.
- `crates/text-processing` — `chunking.rs` (порт `chunk_text`+
  `annotate_soft_breaks`+`terminate_bare_chunks`, golden 96 кейсов),
  `char_rules.rs` (порт `apply_char_rules`, golden 314), `pauses.rs`
  (`trailing_pause_s`, `chunk_pause_s` с исправленной приоритетностью;
  golden 20 кейсов), `android_chunking.rs` (G7: режим чанкования
  «TeraTTS Android» — дословный порт PocketTTS-пути teratts-android
  `ec0537f` c fastStart; `ChunkingMode` (JSON `standard`/`teratts_android`)
  + `android_chunk_pipeline`; golden 38 кейсов + эталон 99 чанков,
  исправления спецификации — `docs/G7_SPEC_CORRECTIONS.md`).
- `crates/audio-processing` — `lib.rs` (write_wav16 create_new),
  `stream.rs` (`StreamingWav`: потоковый WAV, уникальный `.partial`;
  G5.1 `finish()` закрывает контейнер БЕЗ публикации, отдельная
  необратимая `FinalizedWav::publish()` — без замены по умолчанию
  (`publish_no_replace`: Unix — `hard_link`, Windows — `MoveFileW`),
  G5 `overwrite=true` → атомарная замена (`publish_replace`: Unix —
  `rename`, Windows — `MoveFileExW REPLACE|WRITE_THROUGH`); RIFF-лимит).
- `crates/app-core` — оркестрация: `pipeline.rs` (`synthesize_stream`
  с фазами G5.1 `RunPhase::{Generating,Finalizing,Publishing}` и ЕДИНОЙ
  точкой решения о публикации — отмена до неё не публикует, после неё
  конвейер доходит до конца; RunStatus/StreamError (с `publish_failed`)/
  DiagMeta/write_diag_log, `write_chunk_log`/`log_path_for` — общий журнал
  чанков CLI и GUI (строка «защита от повторов: …» при перегенерации —
  формат Python GUI; при осознанной перезаписи аудио журнал заменяется
  атомарно); G6.1 `synthesize_stream_with_worker_factory` — файл
  целиком на внешнем Pocket; `build_file_tasks` — единая точка ветвления
  режимов чанкования Standard / TeraTTS Android), `pool.rs` (N воркеров, скользящее окно
  backpressure, catch_unwind, строгий порядок, отмена), `persistent.rs`
  (G6.1: постоянный пул для пакетов — слоты, одалживание `Loaned` с
  per-file seed, параллельный `spawn_workers`, динамическая очередь
  `run_dynamic_queue`, отравление слота при сбое движка; G6.7:
  `synthesize_stream_pooled` + `pooled_real_worker_factory`/`PoisonLoan`/
  `live_slots` — чанки файла на постоянном пуле, `build_file_tasks` —
  единый план чанков), `worker.rs`
  (RealWorker: Pocket+DSP на воркер, base_seed, G6.1 `set_seed`),
  `sink.rs` (AudioSink: `finish()` +
  `FinalizedSink::publish()`; WavSink/FfmpegSink — writer-поток stdin,
  wait_with_timeout, kill только своего child), `trace_dir.rs` (уникальные
  каталоги трасс, только создание), `diagnostics.rs` (память процесса;
  nvidia-smi/VRAM-диагностика удалена вместе с CUDA), `settings.rs`
  (SynthSettings — имена полей Python GUI), бинари `bin/{smoke,bench,
  synthesize}.rs` (CLI/диагностика; ep_probe/diag_p2b2/diag_p2b3 удалены
  вместе с CUDA; GUI не должен их запускать, а звать app-core напрямую).
- `crates/gui` — eframe/egui 0.31: `window.rs` (G6.4: стартовый размер по
  РАБОЧЕЙ области монитора запуска и DPI; 1080×900 с ограничениями
  560…1440×420…1050, миним не больше экрана; никаких resize-циклов.
  На macOS позиционирование НЕ выполняется — `place_on_launch_monitor`
  no-op, eframe сам центрирует окно; точная постановка окна одним
  `SetWindowPos` в физических пикселях — Windows-реализация), `settings.rs`
  (GuiSettings, round-trip
  unknown keys, атомарная запись tmp create_new + MoveFileExW; G5 — без
  импорта Python-настроек, EOS по умолчанию `Fixed(-4.0)`, флаг
  `overwrite_existing`; G6.8 — ParallelSettings клампятся по реальным
  характеристикам через `hwlimits`; G6.10 — профиль как намерение,
  единая `select_preset(profile, model, caps)` (цель по N/модели/точности;
  PR №3: от оценки RAM цель НЕ зависит, единственное ограничение цели —
  жёсткий CPU-предел W, иначе применялся бы Optimal; FirstRun применяет
  новый Optimal; сохранённый авто-профиль с параметрами ≠ цели не мигрирует
  молча — подсказка нажать кнопку; **PR №5: «Производительный» = максимум
  измеренной медианной throughput длительного синтеза, порог ≥10% отменён;
  N=8 — измеренные точки Fast FP32 W4/T2, Fast INT8 W4/T4, Slow FP32
  W4/T2, Slow INT8 W4/T2; N≠8 — пропорциональная экстраполяция W/T ∝ N
  с потолками W≤4/T≤4; RAM/TTFC не отклоняют более быстрый валидный
  вариант, близкие медианы → проще/провереннее; Custom = Optimal**),
  legacy-миграция без `profile`),
  `hwlimits.rs` (G6.8: ЕДИНАЯ модель аппаратных ограничений P/W/C/T —
  `HardwareCapabilities::detect`/`detect_fresh` (N = available_parallelism;
  macOS RAM — bounded-эвристика G6.8-FIX/B1: sysctl hw.memsize +
  host_statistics64/HOST_VM_INFO64; верхняя граница file-backed inactive
  `U=min(inactive, external)` (НЕ фактическое пересечение; есть и
  доказуемая нижняя L), кредит `U` (Normal, v4) / `U/4` (Warning) / 0
  (Critical/Unknown), swap НЕ кредитуется; purgeable/speculative не
  складываются; `free_at_measurement_mb` — только диагностика; Windows —\n  GlobalMemoryStatusEx),
  cap по physical total, кэш статики и RAM ~1.5 с, чистые клампы/
  инварианты P ≤ N, W ≤ floor(N/P),
  C ≤ P×W, T ≤ 16, протокольный MAX_IPC_WORKERS=256 входит в W-диапазоны,
  давление памяти ОС в caps; оценки RAM 1100/700 МиБ на Pocket + резерв
  1500 МиБ — ПРИБЛИЗИТЕЛЬНЫЕ диагностические ориентиры: `assess_ram` →
  `RamAssessment` (`fits_estimate` — только арифметика, НЕ условие
  запуска; неизвестная доступная — честное «неизвестно», без fallback) и
  `RamAdvisory` (None/Warning/Critical + сообщение, никогда не запрет);
  `SHTORM_GUI_RAM_ASSUME_MB` удалён; thread-local инъекция caps и
  with_real_measurement — только тесты; docs/PARALLEL_LIMITS.md §4a), `app.rs` (форма, валидация, прогресс/Стоп/статусы,
  G6.4 — верхняя панель + центральная прокручиваемая форма в жёстком
  слоте content_w (≤1160) + закреплённые кнопки/статус/прогресс и журнал
  с собственной прокруткой и регулируемой высотой; 2 колонки при ширине
  ≥two_columns_threshold() (~616 пт, из минимальных размеров содержимого),
  иначе 1; блок «Модель и устройство» — всегда вертикальный; строки путей
  LTR с фиксированной кнопкой «Обзор…»;
  мягкие переносы длинных путей; однократная подстройка под смену
  монитора, без ресайза каждый кадр),
  PR №3 (RAM advisory): предупреждение о риске нехватки памяти в
  закреплённой нижней панели у кнопки «Запустить синтез» (Critical — с
  акцентом), `run_enabled(errors, job_running)` от оценки RAM не зависит,
  на время задания предупреждение скрыто; подсказка для сохранённого
  авто-профиля с параметрами ≠ цели (журнал + блок);
  G5.1 фазы: на Finalizing/Publishing «Стоп» отключён и статус «Сохранение
  результата…», управляемые свёртки `.open(Some(field))`, G6.2.3 — машина
  закрытия `CloseFlow` (Idle/WaitingForJob/Saving/SaveFailed/Closing) с
  автосохранением настроек при штатном закрытии: при живом задании сначала
  отмена и завершение потока, затем сохранение; ошибка записи — окно
  удерживается с диалогом Повторить/Выйти без сохранения; непрочитанный
  при старте конфиг НЕ перезаписывается; `on_exit` — страховка, на Drop не
  полагаемся), `job.rs` (G2: резолв модели fast/slow, ORT env + init
  один раз на процесс, конвертация GuiSettings→PipelineOptions с паритетом
  CLI, execute_job в фоновом потоке — напрямую app-core, НЕ subprocess;
  G6.7: execute_batch — файлы каталога СТРОГО последовательно, чанки
  текущего файла параллельно на постоянном пуле (P=1 → InProcessChunkPool
  min(W,C) Pocket; P>1 → chunkpipe); topology/префлайты в decide_topology;
  G6.8/PR №3: `hardware_preflight` перед запуском одиночного/пакетного
  синтеза — жёсткий отказ ТОЛЬКО для конфигурации вне CPU-инвариантов
  (overflow/zero/P>N); RAM — строка оценки + предупреждение (advisory) в
  журнале, запуск не запрещается и настройки не подменяются; fake не
  отменяет проверку CPU; реальная матрица M1 — ignored-тест
  real_g68_m1_matrix, реальная приёмка advisory — ignored-тест
  real_ramh_acceptance;
  диагностика G6.6 — SHTORM_GUI_G66_FILE_POOL=1 / SHTORM_GUI_BATCH_POOL=0;
  G5.1: `ensure_output_path_safe` ДО создания каталогов,
  `create_dir_all_no_reparse`, повторная валидация, семантика
  «создан/обновлён/пропущен/отменён/ошибка публикации»),
  `resources.rs` (G4: единый exe-relative резолвер моделей/ORT/
  ffmpeg; портативный комплект не требует Cargo.toml/CWD; в .app bundle —
  ТОЛЬКО bundle-кандидаты `Contents/Resources/models` +
  `Contents/Frameworks/libonnxruntime.dylib`, dev-каталоги не участвуют),
  `platform.rs` (macOS: строгое определение `.app` bundle
  `<X>.app/Contents/MacOS/<exe>`; пользовательские каталоги через
  NSSearchPathForDirectoriesInDomains (Foundation/CoreFoundation FFI,
  вызов обёрнут собственным autorelease pool — возвращаемый массив
  autoreleased, CFRelease вручную НЕ звать); Documents/AppSupport;
  `default_output_dir` = Documents/PocketTTS-GUI-Rust/Output), `cli.rs`
  (G6.1.1: строгая диспетчеризация аргументов — неизвестный/повторный
  флаг или плохое значение опции завершает процесс кодом 2 с диагностикой
  ДО открытия окна и загрузки Pocket; `--help` без окна; G6.2: внутренняя
  команда `--internal-batch-worker <канал>` и `--portable-selftest-hybrid`),
  `ipc.rs` (G6.2: локальный IPC диспетчера с дочерними процессами —
  на macOS AF_UNIX доменные сокеты (duplex, кадры u32 LE+JSON, имена
  `pockettts-*` во временном каталоге, retry bind при EADDRINUSE/EEXIST);
  Named Pipes + OVERLAPPED I/O — Windows-реализация того же протокола),
  `hybrid.rs` (G6.2: гибридная IPC-инфраструктура — протокол Cmd/Ev,
  внутренний worker-режим `--internal-batch-worker` (Pocket на процесс),
  watchdog, контролируемый shutdown; на macOS гибель GUI рвёт доменный
  сокет — воркер завершается сам; Windows Job Object — историч.;
  кадр `ChunkDone` несёт необязательную заметку `repeat_note`:
  перегенерации видны в журнале чанков и при P>1), `chunkpipe.rs`
  (G6.7: мультипроцессный ЧАНК-конвейер — диспетчер владеет файлами
  строго последовательно, чанки текущего файла распределяются между
  Pocket дочерних процессов, PCM возвращается бинарными кадрами f32 LE
  за JSON-заголовком ChunkDone, упорядоченная сборка/публикация и
  ПОЛНЫЙ журнал чанков собираются у диспетчера, окно C+2; см.
  `docs/G6_7_UNIFIED_CHUNK_POOL.md`), `main.rs`
  (шрифты/кириллица + диагностические `--portable-*` режимы через cli.rs;
  на macOS — обычное приложение с консолью при запуске из терминала;
  `windows_subsystem`/скрытие консоли/MessageBox — Windows-специфика;
  внутренний worker-режим НИКОГДА не открывает окно; `--internal-batch-worker`
  на macOS РАБОТАЕТ (worker_main кроссплатформенный, IPC — AF_UNIX)).
- `tools/*.ps1` — ИСТОРИЧЕСКИЕ Windows-утилиты (smoke/g6*-прогоны,
  build-portable); на macOS не запускать, актуальная проверка — CLI
  `synthesize` (см. «Правила разработки»). Python-генераторы
  `tools/gen_*_golden.py` — исторические (нужен Python-эталон);
  `tests/golden/` уже содержит все кейсы.
- `tools/*.sh|*.py` (macOS, АКТУАЛЬНЫЕ): `build-app-bundle.sh` — автономный
  `dist/PocketTTS-GUI-Rust.app` (release + модели fast/slow FP32+INT8 +
  ORT dylib + статический ffmpeg + лицензии + Info.plist + ad-hoc codesign
  снизу вверх; НИЧЕГО не удаляет, существующий .app не перезаписывает —
  отказ с подсказкой); `build-dmg.sh` — ОСНОВНОЙ формат распространения:
  установочный `dist/PocketTTS-GUI-Rust-macOS-arm64.dmg` (UDZO zlib-9
  read-only, APFS-клон .app в staging + симсылк Applications + фон со
  стрелкой через Finder-AppleScript — best effort; hdiutil verify +
  контрольное монтирование с проверками + SHA256; существующий DMG не
  пересоздаётся); ZIP — легаси, только `SHTORM_MAKE_ZIP=1`;
  `fetch-ffmpeg-prebuilt.sh` —
  закреплённый статический ffmpeg 9.0.2 arm64 (martin-riedl.de, SHA256,
  проверки file/otool/minos≤13/энкодеры/кодирование всех пресетов GUI);
  `build-ffmpeg-static.sh` — резервная самостоятельная сборка из исходников;
  `make_app_icon.py` — AppIcon.icns; `make_dmg_background.py` — фон DMG.
  Устройство и приёмка — `docs/MACOS_APP_BUNDLE.md`; инструкция первого
  запуска (Gatekeeper, English) — `INSTALL_MACOS.md`.
- `docs/` — актуально для macOS: MACOS.md (сборка/запуск на Apple
  Silicon), MACOS_APP_BUNDLE.md (автономный .app: компоненты, подпись,
  приёмка), PARALLEL_LIMITS.md (G6.8: динамические аппаратные ограничения
  P/W/C/T — формулы, тесты, реальная матрица M1; §4a — действующая политика
  «RAM — предупреждение», §4b — исторический жёсткий допуск G6.8…v1.2),
  RAM_ADVISORY_HOTFIX.md (PR №3: диагноз регрессии v1.2, advisory-политика,
  цели профилей, RED/GREEN, реальная приёмка, повторное исследование
  Fast FP32; G610_PROFILES.md/G69_* — с уточняющими пометками),
  G6_7_UNIFIED_CHUNK_POOL.md, G7_SPEC_CORRECTIONS.md (режим
  TeraTTS Android), SAFETY_AUDIT, ARCHITECTURE, BENCHMARKS; в корне —
  INSTALL_MACOS.md (инструкция первого запуска .app, English). Остальные
  (CUDA_*, G6_*, PORTABLE_BUILD, …) — исторические Windows-этапы;
  сводная история — docs/HISTORY_WINDOWS.md.
- `tests/golden/` — chunking (96), char_rules (314), pauses (20),
  android_chunking (38 кейсов + эталон 99 чанков).
- `research/apple_acceleration/` — исследование CoreML/MLX (B1–B5):
  скрипты + RESULTS.md; к рантайму приложения не относится.

## Критически важная безопасность

**В проекте был серьёзный инцидент** (Windows-эпоха проекта): ошибочный
`remove_dir_all` по пользовательскому пути удалил часть домашнего профиля и
git-репозиторий (подробности и хронология — `docs/SAFETY_AUDIT.md`). Поэтому:

- **Категорически запрещено рекурсивное удаление** файлов/каталогов
  (`remove_dir_all`, `Remove-Item -Recurse`, `rd /s`, `git clean -fd`,
  `git reset --hard` и эквиваленты). В кодовой базе рекурсивных удалений нет —
  не возвращать их.
- Не проводить негативные файловые тесты на реальных пользовательских
  каталогах (дом, корень проекта, диск) — только уникальные песочницы во
  временном каталоге (`$TMPDIR`/`/tmp`).
- **Существующие выходные файлы по умолчанию не перезаписываются**: аудио —
  `create_new` + уникальный `.partial` (`{stem}.{нс}.{pid}.{счётчик}
  .partial.{ext}`) + публикация БЕЗ замены (`publish_no_replace`;
  macOS — `hard_link`, Windows — `MoveFileW`); ffmpeg `-n`.
- **G5 — единственное исключение для аудио**: при явном
  `overwrite_existing=true` (GUI-чекбокс) разрешена замена готового файла
  назначения. Старый файл НЕ удаляется заранее; замена — атомарная
  (`publish_replace`: macOS — `rename(2)`, Windows — `MoveFileExW
  REPLACE|WRITE_THROUGH`) только после успешной
  финализации sink (G5.1: решение принимается в ЕДИНОЙ точке после
  генерации; отмена после неё уже не отзывает замену — UI отключает
  «Стоп» и показывает «Сохранение результата…»). При ошибке/отмене старый
  файл остаётся, `.partial` сохраняется для диагностики. Каталоги,
  reparse-точки и пути вне каталога результата отвергаются ДО создания
  каталогов (`create_dir_all_no_reparse` — без следования по ссылкам).
  Входные тексты, WAV-голос, модели и настройки замене не подлежат.
- Другая разрешённая замена — собственный конфиг GUI
  `PocketTTS-GUI-Rust.json` (atomic: unique tmp + атомарная замена;
  автосохранение при штатном закрытии окна; непрочитанный при старте
  конфиг автоматически НЕ перезаписывается; повреждённый конфиг не
  подменяется). Расположение: .app bundle — `~/Library/Application
  Support/PocketTTS-GUI-Rust/` (внутрь .app НИЧЕГО не пишется; миграции —
  только чтение источников), dev-запуск — рядом с exe, как раньше.
  Результаты в bundle-режиме по умолчанию — `~/Documents/PocketTTS-GUI-
  Rust/Output` (явный выбор пользователя не перезаписывается).
- **Дочерние процессы**: GUI-процесс запускает ТОЛЬКО собственный exe
  (`--internal-batch-worker`) и завершает/kill'ит только свои дочерние
  PID; на macOS смерть родителя рвёт доменный сокет — воркер завершается
  сам (Windows Job Object — историч.). Дочерний процесс ПОВТОРНО
  проверяет безопасность пути результата перед записью. Таймаут постановки
  в очередь писателя ffmpeg — `STDIN_STALL_TIMEOUT` 5 с (зависший
  энкодер диагностируется).
- Не изменять: системные настройки/PATH/профиль/SSH/GPG/глобальные
  инструменты, модели Shtorm (включая `/Volumes/T7/Temp/models/…`).
- Перед значительными изменениями: `git status` чист + контрольная точка
  `git commit`; для рискованных правок — верифицированный zip-бэкап вне
  рабочего каталога (правило из инцидента; NAS-путь Windows-эпохи не
  актуален). Нет контрольной точки — сначала создать.
- Тесты не удаляют файлы (артефакты остаются во временном каталоге);
  юнит-тесты «на реальных путях» запрещены; зависающие сценарии — только
  в дочернем процессе с внешним таймаутом.

## Правила разработки

- Сначала изучать существующую реализацию и тесты; не переписывать
  работоспособное без необходимости; не начинать следующий этап без задания.
- Изменения — небольшими проверяемыми шагами; после каждого: `cargo fmt`,
  `cargo clippy --all-targets` (0 предупреждений — норма проекта),
  `cargo test` (все зелёные).
- Изменения, затрагивающие синтез → короткий CPU smoke через CLI:

  ```bash
  printf 'Съешь же ещё этих мягких французских булок, да выпей чаю.' > /tmp/pockettts_smoke.txt
  ORT_DYLIB_PATH=deps/onnxruntime/lib/libonnxruntime.dylib
  V="/Volumes/T7/Temp/models/Microsoft Brian.wav"
  ./target/release/synthesize --model-dir models/ru-v2-fast --voice "$V" \
    --text-file /tmp/pockettts_smoke.txt --out out/smoke_a.wav --threads 4
  ./target/release/synthesize --model-dir models/ru-v2-fast --voice "$V" \
    --text-file /tmp/pockettts_smoke.txt --out out/smoke_b.wav --threads 4
  shasum -a 256 out/smoke_a.wav out/smoke_b.wav   # хэши обязаны совпасть
  ```

  Два разных выходных файла (перезапись без overwrite запрещена); SHA256
  обязан совпасть побитово (seed 42 по умолчанию).
- Golden-паритет с Python — через фиксированные кейсы `tests/golden/`
  (регенерация генераторами — только по отдельному заданию, эталонная
  машина историческая). Детерминизм: seed+индекс чанка, 1w≡2w — побитово.
- Историю Git не переписывать; логические этапы — отдельными коммитами.
- Длительные бенчмарки/стрессы — только по явному заданию.
- Логи/трассы/большие исходники не вставлять в ответы целиком: писать в
  `out/` и сообщать краткие итоги и пути.

## Правила сопровождения документов

- После значимого этапа обновлять `HANDOFF.md` (оперативный снимок).
- `AGENTS.md` менять только при изменении постоянных правил/архитектуры.
- Основной источник контекста следующего чата — `HANDOFF.md`; не
  дублировать в документах многословные исторические отчёты (история — в
  git log и docs/SAFETY_AUDIT).

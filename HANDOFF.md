# HANDOFF.md — оперативный снимок macOS-проекта (читать первым вместе с AGENTS.md)

## START HERE (восстановление контекста за несколько минут)

**Что это.** macOS-версия (Apple Silicon) приложения **PocketTTS-GUI-Rust**:
нативный Rust GUI (eframe/egui) для синтеза аудиокниг моделями
**Shtorm-PocketTTS-RU v2 fast/slow** (ONNX, движок — порт teratts-android).
Портирована с Windows (та — отдельная история, см. ниже). CUDA в macOS-сборке
**удалена** (коммит 198ac30): единственное устройство — CPU; CoreML EP —
опциональный эксперимент через env.

**Где.** `/Volumes/T7/Zcode/PocketTTS-GUI-Rust-Mac`; `master` = merge
PR №4 (`6dc0450`, v1.2.1 опубликован). Текущая работа — **PR №5**
(`feature/productive-max-throughput`, этап 19 ниже):
«Производительный» = максимум измеренной throughput, порог ≥10% отменён.
До внешней приёмки PR не сливается, master/tag v1.2.1 не меняются,
DMG/релиз не создаются. Untracked-артефакты (в Git не добавлять):
`.zcode/`, `logs/`, `out/` (кроме `docs/PMT_MATCHED.tsv`),
`research/apple_acceleration/logs/`, `dist/`,
`deps/ffmpeg-prebuilt|ffmpeg-build|AppIcon.*`.

**Состояние (2026-11-29, PR №5 — Productive max throughput, READY).**
Ветка `feature/productive-max-throughput` от master `6dc0450`; ТЗ —
`docs/tasks/PRODUCTIVE_MAX_THROUGHPUT.md`. Смысл «Производительного»
изменён: максимум медианной throughput длительного синтеза, небольшой
выигрыш достаточен; RAM/TTFC не отклоняют более быстрый валидный
вариант; RAM — по-прежнему только предупреждение. «Оптимальный» не
менялся. Измеренные цели N=8 (M1): Fast FP32 **P1W4C4T2**, Fast INT8
**P1W4C4T4**, Slow FP32 **P1W4C4T2**, Slow INT8 **P1W4C4T2**; Custom =
Optimal. N≠8 — пропорциональная экстраполяция W/T ∝ N с потолками
W≤4/T≤4 (`docs/PRODUCTIVE_MAX_THROUGHPUT.md`, `docs/PMT_MATCHED.tsv`).
Ключевые медианы: Fast FP32 W4/T2 4.956 vs 3.940 (+18.0%, 3/3 в
discovery; подтверждение +6.9%), Fast INT8 W4/T4 10.217 vs 7.194
(+28.5%, 3/3), Slow FP32 W4/T2 3.614 vs 2.761 (+30.9%, 3/3), Slow INT8
W4/T2 6.696 vs 5.247 (+32.7%, 3/3). W3/T3 и W4/T4 Fast FP32, W3/T4
Slow FP32 — в пределах шума (зафиксированы в отчёте). Тесты 382/0/24
(debug+release), fmt/clippy чисты; реальные single/batch четырёх целей
Completed, single=batch, Fast FP32 T=2 SHA `bb2991fa…` (паритет),
отмена/reap/повтор, CLI W4/T2 и W4/T4 детерминированы; P1↔P>1 parity
INT8/FP32 7/7. PR №5 не слит; отчёт и `PRODUCTIVE MAX THROUGHPUT READY`
— в PR.

**Историческое состояние (v1.2.1, PR №4 — опубликован).** PR №3 принят и слит
(2762b5f); регрессия v1.2 исправлена в master. Регрессия
v1.2: жёсткий RAM-допуск по эвристической оценке отказывал даже одному
Pocket FP32 при обычной фоновой нагрузке (оценка 1140–2900 МиБ против
2600), а профили урезались по той же оценке («числа не меняются»).
Исправлено: RAM — предупреждение, не запрет (`assess_ram`/`RamAdvisory`,
давление ОС, честное «неизвестно»; `SHTORM_GUI_RAM_ASSUME_MB` и fallback
min(total/2, 4096) удалены); цель профилей — только N/модель/точность;
предупреждение у кнопки запуска; подсказка для урезанных конфигов v1.2.
Тесты 381/0/23 (debug и release), fmt/clippy чисты. Реальная приёмка
(обычная нагрузка, без подмен): single/batch, P1/P2, FP32/INT8 — все
Completed, паритет с историческими SHA (`bb2991fa…`/`ec371975…`/
`885a2ecf…`), отмена/повтор/пропуск/перезапись, без утечек. Повторное
исследование Fast FP32: 3P/4P измерены, устойчивого ≥10% нет →
Productive=Optimal (P1W2C2T2) — теперь измеренный факт. Отчёт —
`docs/RAM_ADVISORY_HOTFIX.md`. CLI smoke `49a8ad38…` (эталон).
В PR №4 версия поднята до 1.2.1 (APP_VERSION и bundle), практический
минимум macOS — 13.4 по minos ORT; компактные TSV приёмки сохранены в
`docs/RAMH_ACCEPTANCE.tsv` (26 сценариев) и
`docs/RAMH_FAST_FP32_MATCHED.tsv` (18 строк).

**Историческое состояние (2026-11-28, G6.8-FIX, контрольная точка B).** `cargo fmt`
чист; `cargo clippy --all-targets` — 0 предупреждений; `cargo test
--workspace` — **358 прошли / 0 упали** (debug и release; 21 ignored —
тяжёлые real/fake-батареи; 6 полных прогонов подряд без падений).
Исторический production-паритет INT8 (модель допуска v2) подтверждён
побайтово на 3 валидных конфигурациях (734 924 байта, SHA `ec371975…`);
R1 (char_rules) — GREEN (428 924 байта, SHA `885a2ecf…`). После recheck
B1 (модель v3, swap не кредитуется) реальные parity/R1/FP32-кейсы на
загруженной машине честно SKIP: покрытие 0/7, 0/5, 0/7 (оценка 0.7–1.0
ГиБ при требуемых 2.1–5.8); матрица M1 — все отказы. Подробности —
`docs/G68_FIX_REPORT.md`. CLI smoke — SHA `49a8ad38…`
(эталон, семантика синтеза не менялась). Все findings review закрыты,
R7 закрыт в G6.10. B-final (free-at-measurement, bounded shutdown)
выполнен; checkpoint B принят условно. **G6.10 — PROFILES READY
(checkpoint D recheck):** единая
`ParallelSettings::select_preset(profile, model, caps)`; профиль —
намерение, legacy JSON без `profile` мигрирует, ручная правка → Custom.
FirstRun применяет новый Optimal один раз (default Slow W1/T4, Fast FP32
W2/T2); сохранённые JSON не мигрируют молча; Productive при RAM/CPU-
урезании падает на effective Optimal (target/профиль сохраняются).
D3-блок W2/T2 vs W1/T4: throughput +22.7%, поэтому Fast FP32 W2/T2.
Matched N=8 (long 75 valid/27 SKIP; всего 82/31): Fast INT8 Optimal T3
(1P +13.5%), Fast INT8 Productive P1W4C4T2 (+14% к 2P/T3, 3/3 блока),
Fast FP32 Productive=Optimal (3P/4P SKIP), Slow FP32 W1/T4, Slow INT8
W2/T4; Productive Slow=Optimal. Отчёт — `docs/G610_PROFILES.md`,
matched TSV — `docs/G610_MATCHED.tsv`; N=10/15/18/32/64 — формулы-
экстраполяция, не замеры M5. Тесты 370/0/22 debug+release; D-final
parity P1W2C2T2↔P2W1C2T2 и R1 INT8 SHA совпали с G6.9.
**G6.9 — READY (checkpoint C):** согласованная калибровка **RAM v4**
(Normal free+U, Warning U/4, Critical/Unknown free, cap total) закрыла
usability blocker; на чистом стенде (pressure=1, swap=0) оценка 4.0–5.8
ГиБ, default P1W2 допускается. Реальные измерения: 1P T-sweep Fast
INT8/FP32 и Slow T1–T4; 2P Fast INT8/FP32; 3P INT8; 4P INT8
P1W4/P2W2/P4W1 (C=4, T=1/2/4; T=1 — n=1–2); finalists 3 повтора в перемешанном порядке
для 4 групп (медианы RTF: Fast FP32 Optimal 0.300 n=5, Fast INT8
P1W4C4T2 0.156 n=5, Slow FP32 T4 0.432 n=4, Slow INT8 T4 0.271 n=4);
parity после v4 INT8 7/7, FP32 7/7, R1 5/5 (P1↔P>1, до 4 Pocket) —
SHA `ec371975…`/`bb2991fa…`/`885a2ecf…`; phys_footprint_peak
0.37–0.43 ГиБ/Pocket (RSS 1.2–1.5), 4P INT8 1.23–1.26 ГиБ; 6P/8P
(все топологии P1W6/P2W3/P3W2/P6W1 и P1W8/P2W4/P4W2/P8W1, T=2) —
реальные попытки, SKIP_RAM (5.6/6.9 ГиБ против оценки 3.7 ГиБ; 8P
выше максимальной наблюдённой оценки v4). Denoise-модель отсутствует, FFmpeg MP3 измерен
отдельно. Отчёт — `docs/G69_M1_PARALLEL_RESEARCH.md`, raw TSV —
`docs/G69_RESULTS_RAW.tsv`; harness/runner — tools/g69_*.sh,
real_g69_matrix. **G6.8: фиксированные потолки P≤2, W≤2, P×W≤4 сняты** —
допустимые диапазоны определяются реальными характеристиками компьютера
(P ≤ N, W ≤ floor(N/P), C ≤ P×W, T 1..16; N — логические ядра ОС);
на macOS работает bounded-эвристика доступной RAM (G6.8-FIX/B1:
host_statistics64 — free + U (Normal) или U/4 (Warning) от ВЕРХНЕЙ
границы file-backed inactive U=min(inactive,external), 0 при
Critical/Unknown; swap НЕ кредитуется; purgeable/speculative не
складываются; доказанная нижняя граница L документирована, но не
обещается; fallback min(total/2, 4096)) и жёсткий RAM-допуск перед
запуском (planned_pockets × 1100/700 МиБ + резерв 1500 МиБ ≤ оценки;
отказ — с числами и «свободно на момент замера», настройки не подменяются).
Историческая матрица M1 (старая формула, Fast FP32): P1W2C2T4,
P3W1C3T2, P4W1C4T2, P2W1C2T2, включая мультипроцесс — сохранена в
`docs/PARALLEL_LIMITS.md` §8.3 с пометкой. Под новой моделью в этой
сессии матрица не выполнена (машина под нагрузкой); INT8-паритет
production подтверждён, FP32 2 Pocket — отказ RAM.

**Готов автономный `dist/PocketTTS-GUI-Rust.app`** (1.1 ГБ) и **основной
формат распространения — `dist/PocketTTS-GUI-Rust-macOS-arm64.dmg`**
(873 МБ, UDZO read-only, SHA256 `8116b8d8…`; фон со стрелкой + симлинк
Applications; сборка `tools/build-dmg.sh` на hdiutil; ZIP — легаси) —
полностью оффлайн: модели Fast/Slow FP32+INT8, ORT 1.23.2, статический
ffmpeg 9.0.2 внутри; настройки в Application Support, результаты по
умолчанию в ~/Documents; ad-hoc подпись (без Developer ID), инструкция
первого запуска — `INSTALL_MACOS.md`, устройство —
`docs/MACOS_APP_BUNDLE.md`. Приёмка из bundle пройдена (FP32/INT8 ×
fast/slow, WAV/MP3/Opus, P>1 с реальными дочерними, отмена, GUI через
`open` с чистого старта, автосейв, переносы включая /Applications и путь
с кириллицей/пробелами, DMG: verify + контрольное монтирование +
копирование-«установка» из образа с синтезом и GUI, записи внутрь .app
нет); НЕ проверено автоматически только открытие/отмена файловых
диалогов GUI (нет Accessibility у терминала — ручной шаг, см. открытые
вопросы).

**Быстрая проверка после открытия сессии:**

```bash
cd /Volumes/T7/Zcode/PocketTTS-GUI-Rust-Mac
git log --oneline -3 && git status --short
cargo test --workspace          # ожидается «370 passed; 0 failed; 22 ignored»
                                # (суммарно по всем целям)
printf 'Съешь же ещё этих мягких французских булок, да выпей чаю. Синтез речи работает.' > /tmp/pockettts_smoke.txt
export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
V="/Volumes/T7/Temp/models/Microsoft Brian.wav"
./target/release/synthesize --model-dir models/ru-v2-fast --voice "$V" \
  --text-file /tmp/pockettts_smoke.txt --out out/smoke_a.wav --threads 4
./target/release/synthesize --model-dir models/ru-v2-fast --voice "$V" \
  --text-file /tmp/pockettts_smoke.txt --out out/smoke_b.wav --threads 4
shasum -a 256 out/smoke_a.wav out/smoke_b.wav
# RTF ≈ 0.33–0.35; SHA256 двух прогонов обязаны совпасть (детерминизм, seed 42)
# реальная матрица P/W/C/T на железе (одна конфигурация за раз):
ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib" \
SHTORM_TEST_VOICE="$V" cargo test -p pockettts-gui-rust --release \
  --lib real_g68_m1_matrix -- --ignored --nocapture --test-threads=1
# bundle-диагностика (без ORT_DYLIB_PATH/PATH):
env -i HOME="$HOME" dist/PocketTTS-GUI-Rust.app/Contents/MacOS/PocketTTS-GUI-Rust --portable-check
```

**Читать дальше:** AGENTS.md (постоянные правила + архитектура),
`docs/MACOS.md` (сборка/запуск на Apple Silicon), этот файл (снимок/этапы/
открытые вопросы ниже), `research/apple_acceleration/RESULTS.md`
(CoreML/MLX исследование). Windows-история — `docs/HISTORY_WINDOWS.md`.

---

## Снимок на 2026-11-28 (ветка master; этап G6.8)

- **Платформа/окружение.** macOS 13.7.8 (22.6.0, darwin arm64), MacBook Air
  M1 (8 лог. ядер, 16 ГБ); Rust stable; ORT dylib 1.23.2 arm64 в
  `deps/onnxruntime/` (`ORT_DYLIB_PATH` или автопоиск). GUI:
  `target/release/PocketTTS-GUI-Rust` (без .exe); CLI:
  `target/release/synthesize` (`--device cpu` — единственное устройство).
- **Модели/голос.** `models/ru-v2-fast|slow` от корня (FP32 + INT8-графы,
  INT8 — явный выбор в GUI); исходники моделей —
  `/Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2` (READ-ONLY); тестовый
  голос — `/Volumes/T7/Temp/models/Microsoft Brian.wav` (24 кГц моно).
- **Архитектура.** 5 крейтов (shtorm-engine / text-processing /
  audio-processing / app-core / gui), детали — AGENTS.md. IPC на macOS —
  AF_UNIX доменные сокеты; мультипроцессный чанк-конвейер P>1 (chunkpipe)
  работает на CPU, PCM по IPC, полный журнал чанков у диспетчера.
  **G6.8:** параллелизм P/W/C/T ограничен реальными характеристиками
  (N ядер, доступная RAM) через `gui/hwlimits.rs` — единая модель для GUI
  и конвейера (docs/PARALLEL_LIMITS.md).
- **Режимы точности.** FP32 (по умолчанию, побитовая стабильность) и INT8
  (динамическая квантизация main/flow/decoder; encoder/text всегда FP32;
  молчаливых переключений нет). FP16/BF16/TF32 в приложении запрещены.
- **Детерминизм.** seed 42 + индекс чанка; повторный прогон того же входа —
  побитово тот же WAV (проверено на CLI многократно; smoke G6.8 —
  SHA256 `49a8ad38…`, совпал с прежним эталоном).

## macOS-этапы (завершены; git log e2b5f02..HEAD)

1. **e2b5f02** — адаптация под macOS: Unix IPC вместо Named Pipes,
   портативный резолвер dylib/моделей, per-graph CoreML EP (opt-in).
2. **33a867d** — CoreML EP: опциональный формат MLProgram
   (`SHTORM_MAC_COREML_FORMAT`), бенчмарки против NeuralNetwork.
3. **620f60f…feedcd2 (G7.0–G7.6)** — режим чанкования **«TeraTTS Android»**
   (порт teratts-android `ec0537f`: лимит в символах 50–300, дефолт 150,
   паузы Android/сцены/скобки, подготовка текста №/§/℃/цифры/КАПС-латиница,
   fastStart); переключатель GUI + CLI `--chunking standard|android`,
   `--max-chunk-chars`; Standard не изменился (регрессия 77/77, android 99
   чанков — эталон).
4. **8a64b9b** — адаптация переноса G7 под Mac (headless-тест GUI-кадра,
   чистка линтов); `f2e33b5` — журнал чанков атомарно заменяется при
   осознанной перезаписи аудио (G5), раньше — предупреждение EEXIST.
5. **8f0ba2a** — перегенерации (защита от повторов, схема движка с двумя
   попытками) видны в журнале чанков строкой «защита от повторов: …»
   (формат Python GUI): `say_chunk → SaidChunk{speech, repeat}`, воркер
   собирает заметку; SHA-доказательство неизменности генерации.
6. **6a445fe** — заметка о перегенерации доезжает через IPC и в
   мультипроцессном конвейере P>1 (кадр ChunkDone + repeat_note; диспетчер
   собирает полный по-чанковый журнал — раньше у P>1 его не было вовсе);
   тесты chunkpipe разблокированы на macOS; фикс retry bind Unix-сокета
   при EEXIST.
7. **a748f0e, 9a0ef88** — формулировки чекбокса «Защита от повторов
   (с двумя попытками)».
8. **198ac30** — **удаление CUDA из macOS-сборки** (Device { Cpu },
   io_states.rs/I/O-binding удалён, GUI без селектора устройства и
   parallel_cuda, VRAM-префлайты и nvidia-smi убраны, бинари
   ep_probe/diag_p2b2/diag_p2b3 и CUDA-скрипты удалены). Побитовый
   паритет до/после доказан SHA. **b2558e6** — синхронизация доков.
9. **(незакоммичено) Автономный .app bundle** — `platform.rs` (определение
   `<X>.app/Contents/MacOS/<exe>`, Documents/AppSupport через
   NSSearchPathForDirectoriesInDomains c autorelease pool — over-release
   arr в тестах ловился SIGSEGV в objc_release при завершении потока);
   bundle-кандидаты моделей/ORT в resources.rs (dev-каталоги в bundle не
   участвуют); настройки/миграции в Application Support, дефолт вывода →
   Documents (явный выбор пользователя не трогается); ffmpeg-кандидат
   рядом с exe; **включён `--internal-batch-worker` на macOS** (раньше
   exit 2 — P>1 GUI-пакет на macOS был неработоспособен, чинено и
   проверено реальными дочерними процессами); пустые TXT/WAV на первом
   запуске с подсказками. Сборка: `tools/build-app-bundle.sh` +
   `fetch-ffmpeg-prebuilt.sh` (ffmpeg 9.0.2 статический, martin-riedl.de,
   SHA256 `c8ed4c4e…`, все пресеты проверены кодированием) + иконка;
   основной формат распространения — DMG `tools/build-dmg.sh`
   (UDZO/фон/симлинк Applications/verify+контрольное монтирование/SHA256;
   ZIP переведён в легаси `SHTORM_MAKE_ZIP=1`).
   Полная приёмка — docs/MACOS_APP_BUNDLE.md §7. Закоммичено: 40258d5,
   165e479, d16251e, fff9c83, 8b7d6dd.
10. **G6.8 (2026-11-28) — динамические аппаратные ограничения P/W/C/T.**
    Сняты фиксированные потолки `parallel_limits() == (2,2)`, P×W ≤ 4,
    W ≤ 8 в дочернем Init; новый `gui/hwlimits.rs` — единая модель
    (P ≤ N, W ≤ floor(N/P), C ≤ P×W, T 1..=16; N = available_parallelism;
    macOS RAM: sysctl hw.memsize + host_statistics64/HOST_VM_INFO64,
    страницы free+inactive+purgeable; оценки 1100/700 МиБ + резерв
    1500 МиБ; `ram_admission` — жёсткий допуск запуска с повторной
    проверкой перед стартом и диагностикой без подмены настроек; пресеты
    без изменения формул, несогласованность W=4→W=2 устранена;
    диагностика `SHTORM_GUI_RAM_ASSUME_MB`/`_MEASURE`). GUI: динамические
    ComboBox, бюджет C×T/N, RAM-предупреждение, диагностика переноса
    конфигов с более мощной машины. Тесты: юнит-матрица CPU/RAM ×
    FP32/INT8, E2E fake P3W1/P4W1/P4W2/P8W1 + 10/18 процессов + гибель
    процесса + пул 8 воркеров, реальная матрица M1 (Fast FP32, включая
    мультипроцесс; 8-Pocket FP32 на загруженной 16-ГБ машине корректно
    отказаны). Полный отчёт — `docs/PARALLEL_LIMITS.md`.
11. **G6.8-FIX (2026-11-28) — контрольная точка B (PR #1).**
    Закрыты findings review: R1 — char_rules в P>1 каталоге (RED→GREEN на
    реальных WAV); R20 — отмена перед точкой решения G5.1; R21/R27 —
    `Stopped` только воркер, `Exiting` — процесс, wait/reap всех своих
    детей (`children_reaped`), реальный `process_alive` на macOS,
    безопасный child-death тест без внешнего kill; R22/R19 — listener
    закрывается после accept (fd больше не течёт), уникальные имена
    сокетов (pid+время), очистка только своих осевших файлов, sun_path
    fallback; R2/R3/R9 — консервативная модель RAM (purgeable не
    складывается, file-backed inactive + swap-кредит, pressure/swap-guard,
    fallback min(total/2, 4096)), кэш статики/TTL 1.5 с, thread-local
    инъекция caps вместо process-global env; R4/R10/R23/R25/R11 —
    preflight=execution, явный отказ некорректной конфигурации, отмена до
    spawn, fake-обход только при фактическом fake, MAX_IPC_WORKERS=256;
    R5 — флейк пула 8 снят разделением проверок; R6/R13/R14/R15 — только
    параллельная секция при загрузке, точный diff в журнал, nested
    unknown keys round-trip, `.changed()` в ComboBox; R8/R18 — переносимые
    real-тесты (env), настоящий SHA-256; R16/R26 — диагностика P>1 и
    мелкие дефекты диспетчера. R7 (профили) — DEFER до G6.10.
    Отчёт: `docs/G68_FIX_REPORT.md`; коммиты `70d95df..0874db6`.
    PR не слит; G6.9/G6.10 не начинались.
12. **G6.8-FIX recheck B1/B2 (2026-11-28) — checkpoint B recheck (PR #1).**
    B1: RAM-модель переписана — `min(inactive, external)` больше не
    выдаётся за пересечение (это верхняя граница U); добавлена
    доказуемая нижняя граница L (часто 0, для допуска не используется);
    допуск — bounded-эвристика free+U/2 (Normal) / free+U/4 (Warning) /
    free (Critical/Unknown); swap-кредит удалён; `free_at_measurement_mb`=free в
    GUI/отказе; контрпример с одинаковыми агрегатами и разным
    распределением + тесты pressure/swap/fallback. B2: parity-кейсы
    валидируются (C≤P×W) и не меняются при подготовке; покрытие требует
    P1 И P>1; фактические Pocket (`pool_loads`); свежий detect_fresh на
    каждый кейс через `with_real_measurement` (без замороженного снимка
    и env) — также R1 и M1. R11: MAX_IPC_WORKERS=256 — единый источник,
    входит в W-диапазоны GUI. shutdown_all: ошибка kill/wait ≠ reap,
    bounded join, остаточная граница документирована. Коммиты
    `35655f6`, `ea17546`, `9f28d7c`. Реальные parity-кейсы под v3 —
    SKIP по RAM (0/7, 0/5, 0/7); 357 passed / 0 failed.
13. **G6.8 Review (2026-11-28) — контрольная точка A (PR #1).**
    Baseline `4cf5b5d`, PR-head `3c8a5d1` (+ review-тесты `0e6dd84`);
    независимый аудит — **`docs/G68_REVIEW.md`**. Production-код в review
    не менялся. Ключевые findings: R1 High — каталог P>1 теряет
    `char_rules` (WAV зависит от P; красный real-тест
    `real_g68_char_rules_parity_p1_p2`); R2 High — формула доступной RAM
    `free+inactive+purgeable` дважды считает purgeable (XNU/SDK);
    R20–R22 High — отмена у точки публикации не отменяет публикацию
    (G5.1), `Ev::Stopped` одного воркера утекает живым child с Pocket,
    `mem::forget(PipeServer)` утекает fd listener на каждый child;
    R5 — флейк app-core-теста `pooled_eight_workers…`; R4/R6–R9,
    R23–R27 — контрактные/диагностические/тестовые замечания.
    Доказательства: production-паритет P/W/C на macOS (Fast INT8, T=2) —
    P1W2C1/P1W2C2/P2W1C2 побайтово равны (734 924 байта, SHA
    `ec371975…`); CLI smoke (короткий текст) — SHA `49a8ad38…`;
    `cargo test --workspace` 340/0/20 ignored (один флейк в 13 прогонах),
    fmt/clippy чисты. **Следующий шаг — G6.8 FIX только после внешней
    приёмки; PR не сливать.**


14. **G6.9 Research (2026-11-29) — READY, checkpoint C.**
    v4: Normal free+U, Warning U/4, Critical/Unknown free, cap total;
    тесты Normal/Warning/Critical/Unknown, U=0, overflow, cap, fallback,
    v3-vs-v4 на реальных снимках. Harness: CPU через
    getrusage(SELF/CHILDREN) (P>1 без 0.01-артефактов), phys_footprint_peak
    baseline/incremental, thermal, policy в TSV, изоляция кейсов,
    перемешанные finalists. Реальные данные по 4 группам + 2/3/4 Pocket
    (INT8) + 4P топологии (C=4, T=1/2/4); parity после v4 INT8 7/7,
    FP32 7/7, R1 5/5. 6P/8P при измеренных окнах отклонены admission
    (SKIP-строки; 8P выше максимальной оценки v4); FP32 4P — только parity
    P2W2C2; denoise-модель отсутствует; FFmpeg MP3 измерен.
    Профили: Optimal P1W2C2T4 подтверждён, Productive-кандидат INT8
    P1W4C4T2; политика пресетов — G6.10 (R7).

15. **G6.10 Profiles (2026-11-29) — READY, checkpoint D recheck.**
    Единая `select_preset(profile, model, caps)`; профиль — намерение,
    legacy JSON без `profile` мигрирует, ручная правка → Custom.
    FirstRun применяет новый Optimal (default Slow W1/T4, Fast FP32
    W2/T2), сохранённые JSON не мигрируют молча; Productive при
    RAM/CPU-урезании → effective Optimal (target/профиль сохраняются);
    смена модели применяет effective settings. D3 W2/T2 vs W1/T4:
    throughput +22.7%. Matched N=8 (long 75/27, +short/memory = 82/31):
    Fast INT8 Optimal T3, Fast INT8 Productive P1W4C4T2 (+14%, 3/3),
    Fast FP32 Productive=Optimal (3P/4P SKIP), Slow FP32 W1/T4, Slow
    INT8 W2/T4. N=10/15/18/32/64 — экстраполяция. Отчёт
    `docs/G610_PROFILES.md`, matched TSV `docs/G610_MATCHED.tsv`.
    `cargo test --workspace` 370/0/22 debug+release, fmt/clippy чисты;
    race chunkpipe исправлен (busy=(pos,index), терминальный воркер,
    busy_matches_file; детерминированный regression); memory-тест не
    сравнивает разные замеры — 12/12 release + 3/3 debug; D-final
    parity P1W2C2T2↔P2W1C2T2 INT8/FP32 и R1 INT8
    SHA совпали с G6.9; CLI smoke `49a8ad38…`.
    G6.10 завершён; PR не слит, master не менялся, DMG/релиз не
    публиковались.

16. **Release v1.2 (2026-11-29) — в работе (PR №2).** ТЗ —
    `docs/tasks/RELEASE_V1_2.md` в PR №2. Состав: версия bundle 1.2.0
    (`tools/build-app-bundle.sh`; `CFBundleShortVersionString` =
    `CFBundleVersion`), честная документация денойза DPDFNet (модели
    `denoise.onnx` в поставке НЕТ: при включённой опции — явная сводка
    «модель отсутствует», аудио без очистки; README/бандл-доки
    актуализированы), счётчик тестов 370 в README. Порядок по ТЗ: проверки
    (fmt/clippy/tests debug+release) → smoke упаковки (.app+DMG) → merge
    PR №2 в master → финальная сборка ТОЧНО из master HEAD → полная
    приёмка финального DMG (hdiutil/codesign/plutil/Mach-O; portable-check
    + selftest Fast/Slow × FP32/INT8 × WAV/MP3/Opus, P>1 (2 Pocket) с
    P1↔P>1 parity, отмена+повтор, GUI first-run/сохранение/профили в
    изолированном HOME, отсутствие записей в .app) → annotated тег v1.2 →
    draft GitHub Release «PocketTTS-GUI-Rust 1.2 (macOS, Apple Silicon)» →
    публикация stable. Итоговые факты (SHA master/тега, размер и SHA256
    DMG, URL релиза) — в комментарии PR №2 (RELEASE v1.2
    PUBLISHED/BLOCKED) и release notes на GitHub; HANDOFF после тега не
    переписывается (указание владельца: отчёт — в комментарий PR, без
    нового коммита после тега). Предыдущий релиз v1.1 сохраняется;
    тег/релиз v1.2 перед началом проверены на отсутствие.

17. **RAM ADVISORY HOTFIX (2026-11-29, PR №3) — READY.** Регрессия
    v1.2 на M1 16 ГиБ (жалоба владельца): RAM-допуск отказывал до
    загрузки моделей (P2W1C2T2: 3700 > 2800 МиБ), профили урезались по
    оценке; лог «RAM RAM». Политика: RAM — предупреждение (Warning/
    Critical), не запрет; жёсткие — только P/W/C/T; профили — цель по
    N/модели/точности; GUI-предупреждение у кнопки запуска, подсказка
    для конфигов v1.2; удалены `ram_admission`/fallback/`RAM_ASSUME`.
    RED 0/6 → GREEN 381/0/22 (13 ramh-тестов, включая реальные клики
    и поток задания). Реальная приёмка 26 прогонов при обычной нагрузке
    (оценка 1140–2900 МиБ): single/batch × P1/P2 × FP32/INT8 Completed,
    паритет с G6.9/G6.10 SHA, отмена/повтор/пропуск/перезапись, утечек
    нет. Изолированные parity: FP32 7/7, INT8 7/7 (включая 3P/4P),
    char_rules 5/5. Fast FP32: smoke 9/9, matched 18/18 (3 блока) —
    P1W4C4T2 +3.3% медиана при противоречивых блоках и TTFC ×2.2 →
    Productive=Optimal подтверждён измерением. GUI: реальное окно,
    предупреждение и клик по профилю (AX) проверены. Детали —
    `docs/RAM_ADVISORY_HOTFIX.md`; PR слит в master (`2762b5f`).

18. **Release v1.2.1 (2026-11-29, PR №4) — в работе.** ТЗ —
    `docs/tasks/RELEASE_V1_2_1.md` в PR №4. База — master `2762b5f`
    (merge PR №3). В ветке `release/v1.2.1-preparation`: APP_VERSION →
    1.2.1, bundle `CFBundleShortVersionString`/`CFBundleVersion` → 1.2.1,
    `LSMinimumSystemVersion` → 13.4 (minos ORT 1.23.2), README/INSTALL/
    HANDOFF/доки; компактные TSV — `docs/RAMH_ACCEPTANCE.tsv` (26
    сценариев) и `docs/RAMH_FAST_FP32_MATCHED.tsv` (18 строк). Далее:
    fmt/clippy/tests debug+release, release build и CLI smoke, smoke
    упаковки .app+DMG, обычный merge PR №4, финальный DMG из точного
    master SHA, полная приёмка (RAM advisory и кнопки профилей),
    annotated tag v1.2.1 и stable Latest release. Старый публичный
    релиз v1.2 по распоряжению владельца удаляется ПОСЛЕ успешной
    публикации v1.2.1 (тег v1.2 сохраняется). Итог — комментарий PR №4.

19. **PRODUCTIVE MAX THROUGHPUT (2026-11-29, PR №5) — READY к внешней
    приёмке.** ТЗ — `docs/tasks/PRODUCTIVE_MAX_THROUGHPUT.md`. Политика:
    «Производительный» = максимум измеренной медианной throughput
    длительного синтеза; порог ≥10% отменён; RAM/TTFC не отклоняют более
    быстрый валидный вариант; близкие медианы → проще/провереннее;
    «Оптимальный» не менялся; RAM — только предупреждение. Измерения:
    pre-run swap-gate переведён на рост от базовой линии серии (как у
    монитора; абсолютный порог — fallback), потому что на стенде swap был
    занят прежними сессиями (~3.9 ГиБ, pressure normal, без роста).
    Адресные серии (long 124 чанка, matched 3 блока): Fast FP32 discovery
    (6 конфигураций, 18/18) + независимое подтверждение (12/12), Fast INT8
    (15/15), Slow FP32 screening+финалисты (6+9), Slow INT8
    screening+финалисты (5+9), memory-серия (footprint). Итоговые цели
    N=8: Fast FP32 W4/T2, Fast INT8 W4/T4, Slow FP32 W4/T2, Slow INT8
    W4/T2; Custom=Optimal; N≠8 — W/T ∝ N с потолками W≤4/T≤4.
    Реализация: единая `select_preset` + константы, GUI-подпись
    «Приоритет скорости, может требовать больше памяти». Тесты 382/0/24
    debug+release, fmt/clippy чисты; реальные single/batch всех четырёх
    целей Completed + single=batch, Fast FP32 T=2 SHA `bb2991fa…`
    (синтез не менялся), Fast INT8 T=4 `1ee4c169…`, отмена/reap/повтор,
    CLI W4/T2 и W4/T4 детерминированы, parity P1↔P>1 INT8/FP32 7/7.
    Отчёт — `docs/PRODUCTIVE_MAX_THROUGHPUT.md`, компактные matched-данные
    — `docs/PMT_MATCHED.tsv`. PR №5 не слит, master/tag v1.2.1 не
    менялись, DMG/релиз не создавались; итог — комментарий PR №5.

## Исследование CoreML/MLX (B1–B5) — завершено 2026-11-15

Полный отчёт: `research/apple_acceleration/RESULTS.md` (скрипты — там же;
venv-окружения `research/apple_acceleration/venv-*` — вне Git). Кратко:

- **PyTorch baseline** (CPU): RTF 0.28–0.30 fast, 0.27 slow; MPS на macOS 13
  недоступен (PyTorch требует macOS 14+).
- **CoreML FP32 MLProgram (macOS13)**: конвертация и полный синтез получены
  (по статичной схеме FluidInference/mobius), численная валидация
  assert-тестами пройдена (кэши/hidden/EOS ~1e-5..1e-6), но 87.8 мс/кадр →
  RTF ≈ 1.8 — узкое место: побитовая передача полного KV-кэша в каждый
  вызов (экспорт с MAX_SEQ_LEN=256: тензор кэша (2,1,256,16,64) fp32 =
  2 МиБ × 6 слоёв = ~12 МиБ в каждую сторону, ~25 МБ round-trip; оценка
  «~50 МБ» в RESULTS.md соответствовала раннему draft-экспорту на 512
  позиций); MLState/ANE требуют macOS 15+/fp16 — исключены условиями.
- **MLX (Metal, FP32)**: pocket-tts-mlx загрузил исходные safetensors без
  конвертации; паритет с PyTorch 2.4e-6; **полная семантическая
  эквивалентность доказана** инжектом одинакового шума (кадры/длительности
  совпадают точно на Fast и Slow); RTF 0.28–0.32, загрузка 0.15 с,
  RSS 0.97 ГБ. Детерминизм: bit-identical прогоны.
- **Прямое сравнение (русский текст без латиницы)**: ORT CPU (Rust CLI)
  RTF 0.33–0.35 / PyTorch 0.29–0.35 / MLX 0.28–0.32 — паритет; прежний
  «разрыв 2.3×» оказался артефактом латинского текста (повторы EOS).
  2 параллельных инстанса: MLX 4.15 с-аудио/с против ORT 3.80.
- **Решение:** движок остаётся **ORT CPU**; MLX не интегрировать без
  отдельного задания (выигрыш мал: −9–10% fast, −18% slow, −0.36 ГБ RSS,
  загрузка 0.15 с против ~1 с; стоимость — C++-shim + 118 МБ дистрибутива).
  CoreML — запасной, не интегрировать. Промежуточные WAV —
  `research/apple_acceleration/wav/` (прослушивание — см. открытые вопросы).

## Текущий функционал (macOS)

GUI (тёмная тема, адаптивные колонки, свёртки): одиночный файл и пакетный
режим (последовательно файлы, параллельно чанки: пул P=1 или мультипроцесс
P>1 через IPC); параллелизм P/W/C/T в пределах реальных характеристик
машины (G6.8 — N ядер; оценка RAM — предупреждение, не запрет, PR №3;
см. docs/PARALLEL_LIMITS.md §4a);
чанкование Standard (токены) / TeraTTS Android (символы);
char_rules из runtime.json; EOS/анти-повторы (с двумя попытками,
заметки в журнале чанков)/яркость +8 дБ/денойз DPDFNet; потоковая запись
WAV/MP3/Opus (уникальный .partial, атомарная публикация, явный флаг
перезаписи G5); автосохранение настроек (`PocketTTS-GUI-Rust.json`,
round-trip неизвестных ключей); CLI `synthesize` с паритетом GUI.
Портативной macOS-сборки (bundle/dylib-обёртка) не делалось — запуск из
`target/release` + `deps/onnxruntime`.

## Актуальные ограничения (macOS)

- Точности не переключаются молчаливо: отсутствие INT8-графа — явная
  ошибка; FP16/BF16 запрещены.
- После начала необратимой публикации отмена не отзывает замену (единая
  точка решения G5.1; UI отключает «Стоп»).
- WAV > ~4 ГиБ — явная ошибка (RF64 — будущая функция).
- RTF GUI включает загрузку моделей (короткие тексты: RTF>1 — норма).
- CoreML EP по умолчанию выключен; включение (`SHTORM_MAC_COREML=…`)
  меняет провайдера графов — побитовый паритет с CPU не гарантируется,
  для сравнения производительности не использовать.
- Слушательская (вручную) оценка INT8 и WAV-примеров MLX/CoreML не
  проводилась — только объективные метрики/численная валидация.
- **G6.8 + PR №3:** параллелизм ограничен железом (P ≤ N, W ≤ N/P,
  C ≤ P×W, T ≤ 16); оценка RAM (ориентиры 1100/700 МиБ + резерв 1500)
  — предупреждение, а не запрет; при обычной фоновой нагрузке macOS
  оценка систематически занижена (1140–2900 МиБ на стенде при успешных
  прогонах 1–2 Pocket FP32 без swap). Защиты от OOM-kill GUI нет;
  реальные ошибки выделения памяти — штатная диагностика. В v1.2
  (историч.) был жёсткий отказ по оценке — регрессия, см.
  docs/PARALLEL_LIMITS.md §4a/§4b.
- Исторический macOS-квирк (вне G6.8): `create_dir_all_no_reparse` не
  умеет создавать НОВЫЕ каталоги под `/var` (симлинк `/private/var`),
  `ensure_no_reparse_components` уже имеет canonicalize-обход; GUI-пути
  не затронуты (кандидат на отдельный фикс).

## Сборка / запуск / проверки (macOS, zsh)

```bash
cargo build --release          # GUI: target/release/PocketTTS-GUI-Rust
cargo test                     # 382 passed / 0 failed / 24 ignored
cargo clippy --all-targets     # 0 предупреждений — норма проекта
export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
printf 'Съешь же ещё этих мягких французских булок, да выпей чаю. Синтез речи работает.' > /tmp/pockettts_smoke.txt
./target/release/synthesize --model-dir models/ru-v2-fast \
  --voice "/Volumes/T7/Temp/models/Microsoft Brian.wav" \
  --text-file /tmp/pockettts_smoke.txt --out out/x.wav --threads 4 \
  --chunking android --max-chunk-chars 150 --chunk-log   # при необходимости
./target/release/PocketTTS-GUI-Rust    # GUI (dylib найдёт автопоиском)
```

Подробно (установка ORT, симлинки моделей) — `docs/MACOS.md`.

## Открытые вопросы / незакрытые хвосты

1. **Необъяснённое завершение GUI 13.11.2026 ≈22:47:30 (PID 41540)** при
   выборе референсного файла (voice) в диалоге. Системный журнал подтверждает
   завершение процесса; соответствующий crash-отчёт `.ips` отсутствует,
   причина НЕ установлена. Не воспроизведено; патогенез неизвестен. При
   повторении: сохранить system log + любой `.ips` из
   `~/Library/Logs/DiagnosticReports/`, зафиксировать шаги.
   **Хвост этапа .app**: автоматическая проверка «открыть диалог →
   отмена» невозможна без Accessibility у терминала (System Events
   -1719) — нужен ОДИН ручной шаг: открыть .app → «Обзор…» (TXT) →
   отмена → «Обзор…» (WAV) → отмена → приложение живо. Диалоги менялись
   минимально (set_directory(Documents) при пустом поле).
2. **Остатки Windows-инструментов**: `tools/*.ps1` (smoke-cpu, g611/g612/
   g62, build-portable, bench-cuda-**p2b3** — этот один CUDA-скрипт
   пропущен при зачистке 198ac30) — мёртвые на macOS; удалить можно только
   по отдельному заданию.
3. **Untracked-артефакты** `logs/`, `out/parallel_bench/`,
   `out/repeat_*_log.txt`, `out/smoke_g68_*.wav`,
   `research/apple_acceleration/logs/` — журналы экспериментов; в Git не
   добавлять (правило: логи не коммитить), при желании можно перенести в
   личный архив. Тестовые КОПИИ .app после приёмки (удалить вручную, если
   не нужны): `~/Downloads/zip-test/PocketTTS-GUI-Rust.app`,
   `~/Downloads/Тест папка/PocketTTS-GUI-Rust.app`,
   `~/Downloads/dmg-install-test/PocketTTS-GUI-Rust.app`,
   `/Applications/PocketTTS-GUI-Rust.app`, устаревшие сборки —
   `dist/old/`, рабочие каталоги DMG — `dist/.dmg-work.*/`,
   архивные тестовые конфиги — `~/Library/Application
   Support/PocketTTS-GUI-Rust/*.json.*` (актуальный конфиг удалён для
   чистого «первого запуска»).
4. **Прослушивание** WAV-примеров из исследования
   (`research/apple_acceleration/wav/`) и пар INT8/FP32 — не проводилось.
5. **G7.11 Windows (runtime.json моделей в models-config для версионирования
   char_rules)** на macOS не переносился — актуальные `models/ru-v2-*/
   runtime.json` используются как есть.
6. ~~Портативная macOS-доставка~~ — ЗАКРЫТО этапом .app bundle (см. выше).
   Не делалось: Developer ID/нотариализация (схема бесплатная, ad-hoc;
   переход — по отдельному заданию, см. MACOS_APP_BUNDLE §6).

## NEXT TASK (НЕ НАЧИНАТЬ без явного задания)

Кандидаты (по убыванию готовности к обсуждению):

- **v1.2.1**: выпуск выполняется в PR №4 (см. этап 18); после публикации —
  обновить HANDOFF отдельным коммитом, если владелец разрешит push после
  тега (сейчас итог фиксируется в комментарии PR №4);
- настройка производительных автоматических профилей под конкретные
  поколения Apple Silicon (отдельный исследовательский этап — см.
  docs/PARALLEL_LIMITS.md §11);
- реальный многопроцессный INT8-прогон на 16 ГБ при свободной машине
  (8 Pocket INT8 = 7.1 ГБ с резервом — в G6.8 не влезало из-за нагрузки);
- ручная проверка диалогов из п.1 + первый запуск .app пользователем;
- диагностика п.1 (если повторится завершение GUI);
- зачистка остаточных Windows-скриптов tools/ (п.2);
- перенос G7.11 (модели-config) при необходимости;
- интеграция MLX — ТОЛЬКО по отдельному заданию (см. решение выше).

Исторические Windows-направления (CUDA-оптимизации, приёмка g65,
переименование каталога `C:\…`) — НЕ актуальны: см. `docs/HISTORY_WINDOWS.md`.

## Подробные документы

- `AGENTS.md` — постоянные правила и архитектура (актуализирован 2026-11-29).
- `docs/RAM_ADVISORY_HOTFIX.md` — PR №3: диагноз регрессии v1.2,
  advisory-политика, профили, RED/GREEN, реальная приёмка, исследование
  Fast FP32; `docs/MACOS.md` — сборка/запуск на Apple Silicon;
  `docs/PARALLEL_LIMITS.md` — G6.8 (формулы, тесты, матрица M1; §4a —
  действующая политика RAM, §4b — исторический жёсткий допуск);
  `docs/MACOS_APP_BUNDLE.md` — автономный .app; `INSTALL_MACOS.md` —
  инструкция первого запуска (English).
- `research/apple_acceleration/RESULTS.md` — исследование CoreML/MLX (B1–B5),
  фазовые бенчмарки, верификация семантики, вердикт по интеграции MLX.
- `docs/HISTORY_WINDOWS.md` — архив Windows-этапов (A*, G1–G6.7.1,
  CUDA-P1/P2A/P2B; пути `C:\…`, NAS, VC++ — исторические).
- `docs/G7_SPEC_CORRECTIONS.md`, `docs/G6_7_UNIFIED_CHUNK_POOL.md`,
  `docs/SAFETY_AUDIT.md`, `docs/G6_3_INT8.md` (INT8: экспериментальный
  CUDA-профиль — историч., CPU-факты актуальны), `docs/ARCHITECTURE.md`,
  `docs/BENCHMARKS.md` (часть замеров — Windows-эпоха).
- История коммитов — `git log`; сырые данные экспериментов — `out/`,
  `research/`.

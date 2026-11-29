# PocketTTS-GUI-Rust

Нативное (Rust) приложение для macOS (Apple Silicon): движок Shtorm
PocketTTS RU (ONNX) + GUI для синтеза аудиокниг. FP32 **и INT8**, только
CPU, без Python/PyTorch в рантайме. Windows-версия (включая CUDA) —
отдельная ветка репозитория.

## Модели

Модель **Shtorm-PocketTTS-RU v2** (fast/slow) взята отсюда:
**https://huggingface.co/ArtShtorm/Shtorm-PocketTTS-RU**

Приложение работает с её ONNX-экспортом (`ru-v2-fast`, `ru-v2-slow`):

- **FP32** — режим по умолчанию, все пять графов FP32;
- **INT8** — явный выбор в списке моделей (динамически-квантованные
  `flow_lm_main/flow_lm_flow/mimi_decoder` + FP32 `mimi_encoder/
  text_conditioner`); быстрее FP32 на 25–32 % и вдвое легче по памяти.
  Молчаливых переключений точности нет: отсутствие INT8-графа — явная
  ошибка.

HuggingFace в рантайме не используется — модели загружаются локально.

## Возможности

- Чанкинг / char_rules (runtime.json) / паузы по пунктуации —
  golden-паритет с Python-оригиналом (96 + 314 + 20 кейсов), режим
  TeraTTS Android — 38 кейсов + эталон 99 чанков.
- Потоковая запись **WAV / MP3 / Opus** без накопления аудио в памяти;
  уникальные `.partial`, атомарная публикация, явный флаг перезаписи.
- Безопасный пакетный режим: preflight, защита путей (junction/symlink),
  конфликты имён, skip/overwrite существующих результатов.
- **Единый постоянный чанк-пул P/W/C/T** (G6.7): файлы каталога — строго
  последовательно, чанки текущего файла — параллельно; пределы
  параллелизма — по логическим ядрам CPU машины (G6.8); оценка RAM —
  только предупреждение перед запуском, не запрет; профили
  «Оптимальный» (баланс скорости/RAM/TTFC), «Производительный»
  (максимум измеренной скорости длительного синтеза, может требовать
  больше памяти) и «Свой» (PR №5); мультипроцессный чанк-конвейер
  (на macOS — доменные сокеты AF_UNIX, PCM бинарными кадрами).
  Детерминизм: WAV зависит только от модели/точности/T/seed.
- **Режим чанкования «TeraTTS Android»** (G7): лимит в символах
  (50–300, по умолчанию 150), паузы Android, сцены-разделители, скобочные
  ремарки, fastStart, подготовка текста (№/§/℃ словами, цифры числами,
  КАПС-латиница русской транскрипцией); CLI `--chunking standard|android`
  + `--max-chunk-chars`. Заметки о перегенерациях (защита от повторов) —
  в журнале чанков `{имя}_log.txt`.
- EOS / анти-повторы / «яркость» (high-shelf +8 дБ) — как в
  teratts-android; денойз DPDFNet поддерживается движком, но модель
  `denoise.onnx` в состав моделей Shtorm v2 и в поставку (.app) не входит:
  при включённой опции без файла модели синтез продолжается без очистки, а
  сводка честно сообщает «модель отсутствует (N чанк(ов) без очистки)».
- Настройки — собственный JSON с round-trip неизвестных ключей.

## Готовый .app (автономный, Apple Silicon)

Основной формат распространения — установочный образ
**`PocketTTS-GUI-Rust-macOS-arm64.dmg`**: откройте его, перетащите
приложение на **Applications** — внутри полностью автономный
`PocketTTS-GUI-Rust.app`: обе модели (Fast/Slow, FP32+INT8), ONNX Runtime
1.23.2 и статический FFmpeg 9.0.2, никаких внешних зависимостей на машине
пользователя. Требуется macOS 13.4+ (практический минимум — minos ONNX
Runtime 1.23.2). Результаты пишутся в `~/Documents/PocketTTS-GUI-Rust/Output`,
настройки — в `~/Library/Application Support/PocketTTS-GUI-Rust/`.

Текущий выпуск — **v1.2.1** (RAM advisory hotfix): оценка доступной памяти
больше не блокирует запуск и не урезает профили, кнопки профилей применяют
целевые P/W/C/T, а сохранённый урезанный конфиг v1.2 получает подсказку с
восстановлением цели по клику. Подробности — `docs/RAM_ADVISORY_HOTFIX.md`.

Приложение распространяется бесплатно, БЕЗ Developer ID и нотариализации
(ad-hoc подпись): первый запуск — Control-click → «Открыть», инструкция —
**[INSTALL_MACOS.md](INSTALL_MACOS.md)** (English). Сборка:
`tools/build-app-bundle.sh` (.app) → `tools/build-dmg.sh` (DMG с фоном и
симлинком Applications); устройство и проверки —
[docs/MACOS_APP_BUNDLE.md](docs/MACOS_APP_BUNDLE.md).

## Сборка из исходников (macOS, Apple Silicon)

Требования: Rust (stable), Xcode Command Line Tools, ONNX Runtime 1.23.2
macOS arm64 (tarball → `deps/onnxruntime/`; автопоиск
`deps/onnxruntime/lib/libonnxruntime.dylib`, иначе `ORT_DYLIB_PATH`);
ffmpeg в PATH для MP3/Opus. Подробно — `docs/MACOS.md`.

```bash
cargo build --release   # GUI: target/release/PocketTTS-GUI-Rust
cargo test              # 382 теста: юнит + golden + IPC-E2E (без GPU)

export ORT_DYLIB_PATH="$PWD/deps/onnxruntime/lib/libonnxruntime.dylib"
printf 'Съешь же ещё этих мягких французских булок, да выпей чаю.' > /tmp/pockettts_smoke.txt
./target/release/synthesize --model-dir models/ru-v2-slow \
    --voice "/Volumes/T7/Temp/models/Microsoft Brian.wav" \
    --text-file /tmp/pockettts_smoke.txt --out out/smoke.wav --threads 4
./target/release/PocketTTS-GUI-Rust      # GUI
```

## Лицензия и происхождение

Движок — производное [teratts-android](https://github.com/9208499-ship-it/teratts-android)
(ветка `teratts`, commit `edb614e8…`), лицензия **GPL-3.0** (полный текст —
`LICENSE-TERATTS-ANDROID`, происхождение файлов — в шапках исходников).

Модель Shtorm-PocketTTS-RU — [ArtShtorm/Shtorm-PocketTTS-RU](https://huggingface.co/ArtShtorm/Shtorm-PocketTTS-RU).

## Документация

- `HANDOFF.md` — оперативный снимок проекта (START HERE), `AGENTS.md` —
  правила и архитектура.
- `docs/MACOS.md` — сборка и запуск на Apple Silicon;
  `INSTALL_MACOS.md` — инструкция первого запуска .app (English);
  `docs/MACOS_APP_BUNDLE.md` — автономный .app: структура, компоненты,
  подпись, приёмка.
- `research/apple_acceleration/RESULTS.md` — исследование CoreML/MLX
  (строгий FP32; вывод: ORT CPU остаётся движком, MLX — только по
  отдельному заданию).
- `docs/G6_7_UNIFIED_CHUNK_POOL.md` — архитектура параллелизма;
  `docs/G7_SPEC_CORRECTIONS.md` — режим TeraTTS Android;
  `docs/ARCHITECTURE.md`, `docs/BENCHMARKS.md`, `docs/SAFETY_AUDIT.md`.
- `docs/HISTORY_WINDOWS.md` — архив Windows-этапов (включая CUDA); к
  текущей сборке не относится.

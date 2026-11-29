# Автономный .app bundle для macOS (Apple Silicon)

Дата: 2026-11-15. Скрипты: `tools/build-app-bundle.sh` (сборка .app),
`tools/build-dmg.sh` (установочный DMG), `tools/fetch-ffmpeg-prebuilt.sh`
(ffmpeg), `tools/make_app_icon.py` (иконка),
`tools/make_dmg_background.py` (фон DMG), `tools/build-ffmpeg-static.sh`
(резервная самостоятельная сборка ffmpeg из исходников).

## 1. Что это

Основной формат распространения — **установочный образ**
`dist/PocketTTS-GUI-Rust-macOS-arm64.dmg` (UDZO, read-only): внутри
автономный `PocketTTS-GUI-Rust.app` + симлинк `Applications →
/Applications` и классическое окно «перетащите в Applications» (тёмный
фон со стрелкой). Внутри .app: модели, ONNX Runtime и FFmpeg встроены,
внешние зависимости (Rust, Python, Homebrew, `ORT_DYLIB_PATH`,
PATH-ffmpeg) не нужны. Распространение — бесплатное, **без** Apple
Developer ID и нотариализации: ad-hoc подпись + инструкция первого
запуска ([INSTALL_MACOS.md](../INSTALL_MACOS.md), Gatekeeper-обход
Control-click → Open). ZIP — легаси-альтернатива
(`tools/build-app-bundle.sh` c `SHTORM_MAKE_ZIP=1`).

Пользовательские данные НЕ пишутся внутрь .app (см. §4).

## 2. Структура bundle

```
PocketTTS-GUI-Rust.app/
  Contents/
    Info.plist                # LSMinimumSystemVersion 13.4, идентификатор,
                              # NSDocumentsFolderUsageDescription (TCC-запрос)
    PkgInfo                   # APPL????
    MacOS/
      PocketTTS-GUI-Rust      # GUI (cargo build --release), arm64, minos 11.0
      ffmpeg                  # статический ffmpeg 9.0.2 (см. §3.2), arm64
    Frameworks/
      libonnxruntime.dylib    # onnxruntime 1.23.2 arm64 (копия файла
                              # deps/onnxruntime/lib/libonnxruntime.1.23.2.dylib)
    Resources/
      AppIcon.icns
      models/
        ru-v2-fast/           # FP32 + INT8 графы + runtime.json +
        ru-v2-slow/           # tokenizer.model — БЕЗ изменений, как в models/
      licenses/
        NOTICE-ffmpeg.txt     # источник/версии/лицензии встроенного ffmpeg
        ffmpeg-versions.txt   # версии всех статически слинкованных библиотек
        LICENSE-GPLv3.txt     # текст GPLv3 (проект + ffmpeg GPL-сборка)
        onnxruntime/{LICENSE, ThirdPartyNotices.txt}   # MIT
```

Идентификатор: `com.zelenukhin.pockettts-gui-rust`, версия 1.2.1
(`CFBundleShortVersionString` = `CFBundleVersion`; см.
`tools/build-app-bundle.sh`). Практический минимум — **macOS 13.4**:
главный бинарник имеет minos 11.0, но ONNX Runtime 1.23.2 собран с
minos 13.4, поэтому `LSMinimumSystemVersion` согласован с 13.4.
BundleInfo не дублирует модели: одно хранилище `Resources/models` на все
варианты (Fast/Slow × FP32/INT8 делят каталоги; INT8-графы лежат рядом с
FP32, как в репозитории).

## 3. Встроенные компоненты

### 3.1 ONNX Runtime 1.23.2 (arm64)

- Источник: официальный архив
  `onnxruntime-osx-arm64-1.23.2.tgz` в `deps/onnxruntime/` (см.
  docs/MACOS.md). В bundle кладётся реальный файл под именем
  `libonnxruntime.dylib` (без симлинка, чтобы подпись и копирование были
  однозначны). Графы загрузки не менялись; ORT подхватывается через
  `ort` load-dynamic по абсолютному пути из bundle.
- `otool -L`: только системные библиотеки (libSystem/libc++).
- `ORT_DYLIB_PATH` НЕ нужен: в bundle-режиме резолвер ресурсов ищет
  `Contents/Frameworks/libonnxruntime.dylib` первым, dev-каталоги проекта
  в bundle-режиме не рассматриваются вообще.

### 3.2 FFmpeg 9.0.2 (статический, arm64)

- Источник (закреплён, «latest» не используется):
  `https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2/ffmpeg.zip`
- ZIP SHA-256:
  `c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924`
  (проверяется по официальному sidecar `.sha256` и повторно — скриптом).
- Сборка полностью статическая: `otool -L` содержит ТОЛЬКО системные
  фреймворки/библиотеки macOS (Foundation, AudioToolbox, libSystem, …);
  зависимостей от Homebrew/MacPorts нет. `LC_BUILD_VERSION minos 12.0` —
  совместимо с macOS 13.4+ (проверено скриптом).
- Приложение использует ffmpeg только как энкодер PCM s16le из stdin;
  все пресеты GUI (MP3 -V0/-V2/-V4/192k/128k, Opus 96k/64k/32k)
  проверены реальным кодированием + декодированием результата
  (`tools/fetch-ffmpeg-prebuilt.sh`, шаг 6).
- Лицензии: сборка `--enable-gpl --enable-version3` (x264/x265 и др.) →
  **GPL-3**; libmp3lame 4.0 — LGPL, opus 1.6.1 — BSD-3, OpenSSL —
  Apache-2.0. Полный состав версий — `licenses/ffmpeg-versions.txt`,
  пояснение и ссылка на build-скрипты издателя —
  `licenses/NOTICE-ffmpeg.txt`. Бинарник используется немодифицированным
  (переподписан ad-hoc при упаковке).
- Резерв (если источник исчезнет): `tools/build-ffmpeg-static.sh` —
  минимальная самостоятельная статическая сборка (lame 3.100 + opus 1.6.1
  + ffmpeg 9.0.2, все SHA-256 закреплены в скрипте).

### 3.3 Модели Shtorm-PocketTTS-RU v2 (fast/slow)

Копируются из `models/ru-v2-fast|slow` как есть (FP32 + INT8 графы,
`runtime.json`, `tokenizer.model`); ничего не конвертируется и не
квантизуется. Контроль состава — шаг 5 скрипта сборки (обязательные файлы
FP32 и INT8). Модель — экспорт
[ArtShtorm/Shtorm-PocketTTS-RU](https://huggingface.co/ArtShtorm/Shtorm-PocketTTS-RU);
условия распространения см. на странице модели (в поставке исходников
модели отдельного LICENSE-файла нет).

## 4. Пути в bundle-режиме (vs dev-режим)

Определение bundle — строгое совпадение структуры
`<X>.app/Contents/MacOS/<exe>` (`platform.rs`,
`bundle_contents_from_macos_dir/exe`; передан каталог или путь
бинарника — разные функции, ловушка закрыта тестом
`exe_vs_dir_argument_semantics`).

| Что | .app bundle | dev (target/release) |
|---|---|---|
| Модели | `Contents/Resources/models` (первый приоритет, dev-каталоги НЕ ищутся) | как раньше: `<exe>/models`, проект, deps |
| ORT dylib | `Contents/Frameworks/libonnxruntime.dylib` (первый приоритет, dev-корень НЕ подключается) | как раньше |
| ffmpeg | `Contents/MacOS/ffmpeg` (первый приоритет на macOS) | как раньше (PATH) |
| Настройки | `~/Library/Application Support/PocketTTS-GUI-Rust/PocketTTS-GUI-Rust.json` | рядом с exe |
| Каталог результатов по умолчанию | `~/Documents/PocketTTS-GUI-Rust/Output` (реальный Documents через `NSSearchPathForDirectoriesInDomains`, перенаправление папок учтено) | относительный `output` рядом с exe |
| Логи/диагностика | рядом с результатом (Documents), IPC-сокеты — во временном каталоге пользователя | как раньше |

Миграции (безопасные, только чтение источника):

- настроек из прежнего `shtorm_gui_settings.json` (G6.5) — в каталоге
  Application Support;
- из «портативного» конфига рядом с exe (`Contents/MacOS/…`) — прежняя
  схема хранения;
- выходной каталог: прежний относительный дефолт `output` (в bundle он
  разрешался бы ВНУТРЬ .app — запрещено) заменяется на Documents; ЯВНО
  выбранный пользователем путь не трогается (`apply_bundle_runtime_defaults`).

Первый запуск (нет конфига): поля TXT/WAV пустые, подсказки
«Нажмите "Обзор…" и выберите текстовый файл / референсный WAV», валидация
честно показывает «не выбран текстовый файл»/«не выбран WAV-голос»;
диалоги выбора стартуют из пользовательского Documents.

Доступ к Documents регулирует TCC: при первом обращении macOS показывает
системный запрос (текст — из `NSDocumentsFolderUsageDescription`); при
отказе задание завершается явной ошибкой — пользователь выбирает другой
каталог, подмены пути нет.

## 5. Сборка

```bash
./tools/fetch-ffmpeg-prebuilt.sh   # один раз: скачать/проверить ffmpeg
./tools/build-app-bundle.sh        # сборка .app + ad-hoc подпись
./tools/build-dmg.sh               # установочный DMG (+SHA256)
```

Скрипт сборки .app: cargo release → структура staging → копирование
(бинарник/ffmpeg/ORT/модели/иконка/лицензии) → Info.plist/PkgInfo →
проверки (lipo, `otool -L` без внешних путей, minos ≤ 13, состав моделей)
→ ad-hoc подпись ВЛОЖЕННОГО кода снизу вверх (`libonnxruntime.dylib`,
`ffmpeg`, затем приложение последним; после подписи .app не меняется) →
`codesign --verify --strict` → атомарная публикация `mv` в
`dist/PocketTTS-GUI-Rust.app`. ZIP (`ditto -c -k`) — опционально при
`SHTORM_MAKE_ZIP=1`.

DMG (`tools/build-dmg.sh`, только штатный hdiutil + Finder): проверка
подписи исходного .app → staging с APFS-клоном .app (`cp -cR` — исходник
не меняется) + симлинк `Applications → /Applications` + фон
(`make_dmg_background.py`, стрелка «перетащите») → промежуточный UDRW →
Finder-AppleScript (окно 660×400, иконки 128: app слева {170,190},
Applications справа {490,190}; при недоступности Finder-автоматизации —
корректный DMG без декора) → конвертация **UDZO zlib-9 (read-only)** →
`hdiutil verify` → контрольное монтирование (наличие .app+исполняемости,
`readlink Applications == /Applications`, подпись внутри образа,
запись в образ обязана провалиться) → SHA256. Существующий DMG не
пересоздаётся — отказ с подсказкой; рабочих каталогов скрипт не удаляет.

Итоговые артефакты: `dist/PocketTTS-GUI-Rust.app`,
`dist/PocketTTS-GUI-Rust-macOS-arm64.dmg` (+ `.sha256`).

Безопасность (docs/SAFETY_AUDIT.md): скрипты ничего не удаляют; существующие
`dist/PocketTTS-GUI-Rust.app` и DMG не перезаписываются — отказ с подсказкой
переместить старую сборку вручную. Модели/ORT не модифицируются ради
подписи.

Диагностика bundle без GUI:

```bash
APP=dist/PocketTTS-GUI-Rust.app
env -i HOME="$HOME" "$APP/Contents/MacOS/PocketTTS-GUI-Rust" --portable-check
env -i HOME="$HOME" "$APP/Contents/MacOS/PocketTTS-GUI-Rust" --portable-selftest [--format mp3|opus]
```

## 6. Подпись и распространение

- Схема: **бесплатная** — ad-hoc (`codesign -f -s - --timestamp=none`).
  Это НЕ Developer ID и НЕ нотариализация: `spctl -a -t exec` даёт
  `rejected` — ожидаемое следствие выбранной схемы, НЕ дефект упаковки.
- `codesign --verify --strict --verbose=2 dist/PocketTTS-GUI-Rust.app`
  проходит (включая вложенные Mach-O: ffmpeg, libonnxruntime.dylib);
  ложная ошибка «app is damaged», связанная с разрушенной подписью,
  исключена — целостность после ditto-упаковки/распаковки ZIP проверена.
- Gatekeeper первого запуска: Control-click → Open (полная инструкция —
  INSTALL_MACOS.md, включая «Open Anyway» и крайнее средство
  `xattr -dr com.apple.quarantine`).
- Публичное распространение с Developer ID (будущее, по отдельному
  заданию): сертификат + `--options runtime` (hardened runtime) +
  `notarytool submit` + `stapler`; сама упаковка не меняется.

## 7. Результаты приёмки bundle v1.1 (2026-11-15, macOS 13.7.8, MacBook Air M1)

Приёмка v1.2 и v1.2.1 выполнялась отдельно для каждого финального DMG;
подробные факты — в комментариях PR №2 и PR №4 (в Git здесь не
дублируются). Ниже — исторический прогон v1.1.

Пройдено фактически (команды выполнялись):

- `--portable-check` с чистым окружением (`env -i`, без
  `ORT_DYLIB_PATH`/PATH): MODEL/ORT/FFMPEG — все изнутри bundle.
- FP32 Slow, FP32 Fast (в составе P>1), INT8 Fast, INT8 Slow — синтез
  `--portable-selftest` из bundle; WAV + MP3 + Opus (встроенный ffmpeg).
- Пакет P>1 (2×2, Custom): 2 реальных дочерних процесса
  `--internal-batch-worker` из bundle, 4 Pocket, чанки по IPC,
  результаты в Documents (заодно подтверждён фикс: продакшн-воркер на
  macOS раньше был отключён в main.rs — exit 2).
- Отмена и повтор (`--portable-selftest-cancel`): Cancelled + `.partial`
  сохранён, повтор — Completed (семантика G5 не изменилась).
- GUI через `open` (эквивалент Finder): первый запуск — пустые TXT/WAV,
  подсказки, «2 проблемы» валидации, модель из bundle (скриншот);
  закрытие Apple-событием — автосохранение настроек в Application
  Support (Documents-дефолт зафиксирован); повторный запуск — round-trip
  конфига без изменений; чистый выход.
- Переносы: `~/Downloads/Тест папка/` (пробелы + кириллица) —
  portable-check + GUI + полный синтез; `/Applications/` — portable-check
  + GUI; извлечение из распространяемого ZIP — codesign valid, spctl
  rejected (ожидаемо), после снятия quarantine — GUI-запуск и MP3-синтез.
- **DMG**: `hdiutil verify` — VALID; контрольное монтирование — .app
  исполняем, `Applications → /Applications`, подпись внутри образа valid,
  образ read-only (запись проваливается); окно Finder с фоном/стрелкой и
  иконками app+Applications проверено визуально (скриншот);
  «установка» — копирование .app из смонтированного DMG в тестовую папку →
  portable-check (ресурсы изнутри копии), Opus-синтез (встроенный ffmpeg),
  GUI-запуск через `open` и штатное закрытие.
- Отсутствие записи внутрь .app: снимок «mtime+размер» 32 файлов до и
  после всех прогонов — идентичен.
- `cargo fmt`/`cargo clippy --all-targets` — 0 предупреждений;
  `cargo test` — 317 прошли / 0 упали (включая новые bundle-тесты);
  CLI smoke: два прогона — SHA256 совпал (`49a8ad38…`) — детерминизм
  синтеза не изменился.

Ограничения / незакрытое:

- **Диалоги выбора файлов (открыть + отмена) в GUI автоматически не
  проверены** — терминалу не выдано разрешение Accessibility
  (System Events -1719); учитывая ранее наблюдавшееся необъяснённое
  завершение GUI при выборе референса (HANDOFF, открытый вопрос №1),
  ручная проверка обязательна: открыть приложение → «Обзор…» у TXT →
  отмена → «Обзор…» у WAV → отмена → приложение живо.
- Диалог Gatekeeper «неопознанный разработчик» на экран не выводился
  (нельзя оставить немодальный клик без пользователя): поведение следует
  инструкции INSTALL_MACOS.md; spctl-оценка проверена.
- Иконка — сгенерированная программно (равные полосы-эквалайзер);
  заменить на дизайн — по отдельному заданию.

## 8. Изменённые файлы (интеграция bundle)

- `crates/gui/src/platform.rs` — НОВЫЙ: определение .app, пользовательские
  каталоги через NSSearchPathForDirectoriesInDomains (с собственным
  autorelease pool — см. комментарий о over-release).
- `crates/gui/src/resources.rs` — bundle-кандидаты моделей/ORT; в bundle
  dev-каталоги не участвуют.
- `crates/gui/src/settings.rs` — settings_path/legacy в Application
  Support (bundle), портативный кандидат миграции,
  `apply_bundle_runtime_defaults` (Documents-дефолт).
- `crates/gui/src/app.rs` — применение bundle-дефолтов, миграция из
  портативного конфига, подсказки пустых TXT/WAV, стартовый каталог
  диалогов (Documents при пустом поле).
- `crates/gui/src/main.rs` — `--internal-batch-worker` включён на macOS;
  bundle-дефолты в диагностических режимах.
- `crates/app-core/src/sink.rs` — кандидат `ffmpeg` рядом с exe (macOS).
- Скрипты: `tools/build-app-bundle.sh`, `tools/build-dmg.sh` (DMG),
  `tools/fetch-ffmpeg-prebuilt.sh`, `tools/build-ffmpeg-static.sh`
  (резерв), `tools/make_app_icon.py`, `tools/make_dmg_background.py`.

#!/usr/bin/env bash
# Сборка автономного macOS .app bundle PocketTTS-GUI-Rust (Apple Silicon).
#
# Структура (docs/MACOS_APP_BUNDLE.md):
#   PocketTTS-GUI-Rust.app/
#     Contents/Info.plist, PkgInfo
#     Contents/MacOS/PocketTTS-GUI-Rust        — GUI (release)
#     Contents/MacOS/ffmpeg                    — статический ffmpeg 9.0.2
#     Contents/Frameworks/libonnxruntime.dylib — ORT 1.23.2 arm64
#     Contents/Resources/AppIcon.icns
#     Contents/Resources/models/ru-v2-fast|slow  — FP32+INT8 графы, как есть
#     Contents/Resources/licenses/…             — GPL/MIT/BSD notices
#
# Подпись: ТОЛЬКО ad-hoc (codesign -s -) — без Apple Developer ID и без
# нотариализации (схема бесплатного распространения; инструкция первого
# запуска — INSTALL_MACOS.md). Порядок подписи: вложенный код снизу вверх
# (dylib → ffmpeg), основное приложение ПОСЛЕДНИМ; после подписи содержимое
# .app не меняется.
#
# Безопасность (docs/SAFETY_AUDIT.md): скрипт НИЧЕГО не удаляет. Итог
# собирается в уникальный staging-каталог и атомарно переименовывается в
# dist/PocketTTS-GUI-Rust.app; если целевое имя занято — отказ с подсказкой
# (переместите старую сборку вручную).
#
# Использование: tools/build-app-bundle.sh
# Результат:     dist/PocketTTS-GUI-Rust.app
#                dist/PocketTTS-GUI-Rust-macOS-arm64.zip (+ .sha256)

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DIST="$REPO/dist"
APP_NAME="PocketTTS-GUI-Rust"
APP="$DIST/$APP_NAME.app"
BUNDLE_ID="com.zelenukhin.pockettts-gui-rust"
VERSION="1.2.1"
# ORT 1.23.2 собран с minos 13.4 — практический минимум приложения.
MIN_MACOS="13.4"

BIN="$REPO/target/release/$APP_NAME"
ORT="$REPO/deps/onnxruntime/lib/libonnxruntime.1.23.2.dylib"
FFMPEG="$REPO/deps/ffmpeg-prebuilt/ffmpeg"
ICON="$REPO/deps/AppIcon.icns"

echo "== 0/8 предусловия =="
[[ -f "$ORT" ]] || { echo "ОШИБКА: нет ORT dylib: $ORT (см. docs/MACOS.md)" >&2; exit 1; }
[[ -f "$FFMPEG" ]] || { echo "ОШИБКА: нет ffmpeg: $FFMPEG (запустите tools/fetch-ffmpeg-prebuilt.sh; резерв — tools/build-ffmpeg-static.sh)" >&2; exit 1; }
[[ -f "$ICON" ]] || { echo ">> генерация иконки (tools/make_app_icon.py)"; python3 "$REPO/tools/make_app_icon.py"; }
for m in fast slow; do
    [[ -f "$REPO/models/ru-v2-$m/flow_lm_main.onnx" ]] \
        || { echo "ОШИБКА: нет модели models/ru-v2-$m" >&2; exit 1; }
done

if [[ -e "$APP" ]]; then
    echo "ОШИБКА: $APP уже существует. Скрипт ничего не удаляет —" >&2
    echo "переместите/переименуйте старую сборку вручную и повторите." >&2
    exit 1
fi

echo "== 1/8 cargo build --release =="
cargo build --release -p pockettts-gui-rust
[[ -x "$BIN" ]] || { echo "ОШИБКА: нет $BIN" >&2; exit 1; }

STAGE="$DIST/.staging.$$"
APPSTAGE="$STAGE/$APP_NAME.app"
echo "== 2/8 структура $APPSTAGE =="
mkdir -p "$APPSTAGE/Contents/MacOS" "$APPSTAGE/Contents/Frameworks" \
         "$APPSTAGE/Contents/Resources/models" "$APPSTAGE/Contents/Resources/licenses"

echo "== 3/8 исполняемые файлы и библиотеки =="
cp "$BIN" "$APPSTAGE/Contents/MacOS/$APP_NAME"
cp "$FFMPEG" "$APPSTAGE/Contents/MacOS/ffmpeg"
chmod +x "$APPSTAGE/Contents/MacOS/$APP_NAME" "$APPSTAGE/Contents/MacOS/ffmpeg"
# ORT: реальный файл под каноническим именем (без симлинка)
cp "$ORT" "$APPSTAGE/Contents/Frameworks/libonnxruntime.dylib"

echo "== 4/8 модели (FP32+INT8, без изменений) и ресурсы =="
for m in fast slow; do
    cp -R "$REPO/models/ru-v2-$m" "$APPSTAGE/Contents/Resources/models/"
done
cp "$ICON" "$APPSTAGE/Contents/Resources/AppIcon.icns"

# лицензии сторонних компонент
mkdir -p "$APPSTAGE/Contents/Resources/licenses/onnxruntime"
cp "$REPO/deps/ffmpeg-prebuilt/NOTICE-ffmpeg.txt" "$APPSTAGE/Contents/Resources/licenses/"
cp "$REPO/deps/ffmpeg-prebuilt/ffmpeg-versions.txt" "$APPSTAGE/Contents/Resources/licenses/"
cp "$REPO/LICENSE-TERATTS-ANDROID" "$APPSTAGE/Contents/Resources/licenses/LICENSE-GPLv3.txt"
cp "$REPO/deps/onnxruntime/LICENSE" "$APPSTAGE/Contents/Resources/licenses/onnxruntime/LICENSE"
cp "$REPO/deps/onnxruntime/ThirdPartyNotices.txt" "$APPSTAGE/Contents/Resources/licenses/onnxruntime/ThirdPartyNotices.txt"

cat > "$APPSTAGE/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>ru</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleExecutable</key>
    <string>$APP_NAME</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <!-- длинные задания синтеза: без авто-/внезапного завершения -->
    <key>NSSupportsAutomaticTermination</key>
    <false/>
    <key>NSSupportsSuddenTermination</key>
    <false/>
    <!-- сообщение системного запроса доступа к Documents (TCC) -->
    <key>NSDocumentsFolderUsageDescription</key>
    <string>PocketTTS-GUI-Rust сохраняет результаты синтеза в папку «Документы/PocketTTS-GUI-Rust/Output».</string>
    <key>NSHumanReadableCopyright</key>
    <string>GPL-3.0-only. Bundled FFmpeg is GPL-3 (see licenses/NOTICE-ffmpeg.txt); ONNX Runtime is MIT.</string>
</dict>
</plist>
EOF
printf 'APPL????' > "$APPSTAGE/Contents/PkgInfo"

echo "== 5/8 проверки архитектур/зависимостей =="
MAIN="$APPSTAGE/Contents/MacOS/$APP_NAME"
for f in "$MAIN" "$APPSTAGE/Contents/MacOS/ffmpeg" "$APPSTAGE/Contents/Frameworks/libonnxruntime.dylib"; do
    echo "-- $f"
    lipo -archs "$f"
    file "$f" | sed 's/^/   /'
    otool -L "$f" | tail -n +2 | grep -E "/opt/|/usr/local/|/Users/|@executable_path/\.\./\.\." \
        && { echo "ОШИБКА: внешние зависимости в $f" >&2; exit 1; } || true
done
MINOS="$(otool -l "$MAIN" | awk '/LC_BUILD_VERSION/{f=1} f && /minos/{print $2; exit}')"
echo "   minos главного бинарника: $MINOS"
[[ -n "$MINOS" && "${MINOS%%.*}" -le 13 ]] || { echo "ОШИБКА: главный бинарник требует macOS ≥ $MINOS" >&2; exit 1; }
# целостность моделей: контрольные файлы FP32/INT8 на месте
for m in fast slow; do
    d="$APPSTAGE/Contents/Resources/models/ru-v2-$m"
    for f in flow_lm_main.onnx flow_lm_flow.onnx mimi_decoder.onnx mimi_encoder.onnx \
             text_conditioner.onnx tokenizer.model runtime.json \
             flow_lm_main_int8.onnx flow_lm_flow_int8.onnx mimi_decoder_int8.onnx; do
        [[ -f "$d/$f" ]] || { echo "ОШИБКА: в bundle нет $d/$f" >&2; exit 1; }
    done
done
echo "   модели fast/slow: FP32+INT8 графы, runtime.json, токенизатор — OK"

echo "== 6/8 ad-hoc подпись (вложенный код снизу вверх, приложение последним) =="
codesign --force --sign - --timestamp=none "$APPSTAGE/Contents/Frameworks/libonnxruntime.dylib"
codesign --force --sign - --timestamp=none "$APPSTAGE/Contents/MacOS/ffmpeg"
codesign --force --sign - --timestamp=none "$APPSTAGE"
codesign --verify --strict --verbose=2 "$APPSTAGE" 2>&1 | sed 's/^/   /'
echo "   spctl (ожидаемо rejected: нет Developer ID/нотариализации — схема распространения бесплатная):"
spctl -a -t exec -vv "$APPSTAGE" 2>&1 | sed 's/^/   /' || true

echo "== 7/8 публикация =="
mv "$APPSTAGE" "$APP"
rmdir "$STAGE"

echo "== 8/8 архив для распространения =="
# ОСНОВНОЙ формат — установочный DMG (tools/build-dmg.sh: UDZO, фон,
# симлинк Applications, verify + контрольное монтирование + SHA256).
# Легаси-ZIP — только явно, SHTORM_MAKE_ZIP=1 (существующий не заменяется).
ZIP="$DIST/PocketTTS-GUI-Rust-macOS-arm64.zip"
if [[ "${SHTORM_MAKE_ZIP:-0}" != "1" ]]; then
    echo "DMG — основной формат: запустите tools/build-dmg.sh (ZIP пропущен)"
elif [[ -e "$ZIP" ]]; then
    echo "ВНИМАНИЕ: $ZIP уже существует — новый архив не создаю (удалите/переместите вручную)"
else
    # ditto сохраняет структуру bundle, права, расширенные атрибуты
    ( cd "$DIST" && ditto -c -k --sequesterRsrc --keepParent "$APP_NAME.app" "$APP_NAME-macOS-arm64.zip" )
    ( cd "$DIST" && shasum -a 256 "$APP_NAME-macOS-arm64.zip" | tee "$APP_NAME-macOS-arm64.zip.sha256" )
fi

echo
echo "ИТОГ:"
echo "  bundle: $APP"
du -sh "$APP" | sed 's/^/  размер: /'
du -sh "$APP/Contents/Resources/models" "$APP/Contents/MacOS/ffmpeg" "$APP/Contents/Frameworks/libonnxruntime.dylib" | sed 's/^/  /'
[[ -f "$ZIP" ]] && ls -lh "$ZIP" | awk '{print "  zip: " $9 " (" $5 ")"}'
echo "OK"

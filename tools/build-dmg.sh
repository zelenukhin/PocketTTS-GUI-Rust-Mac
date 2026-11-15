#!/usr/bin/env bash
# Установочный DMG PocketTTS-GUI-Rust (основной формат распространения).
#
# Результат: dist/PocketTTS-GUI-Rust-macOS-arm64.dmg (+ .sha256)
# Внутри: автономный PocketTTS-GUI-Rust.app + симлинк Applications.
#
# Только штатный hdiutil + Finder (AppleScript) для фона/раскладки;
# никаких платных утилит. Безопасность (docs/SAFETY_AUDIT.md): скрипт
# НИЧЕГО не удаляет; существующий DMG с тем же именем НЕ пересоздаётся —
# отказ с подсказкой; исходный dist/PocketTTS-GUI-Rust.app не меняется
# (в staging кладётся APFS-клон `cp -cR`, подпись остаётся нетронутой;
# после финальной подписи содержимое .app не модифицируется).
#
# Формат: UDRW (промежуточный, для фоновой картинки/позиций иконок через
# Finder) → конвертация в UDZO (сжатый zlib, read-only) → hdiutil verify +
# контрольное монтирование с проверками содержимого и симлинка.
# Оформление — best effort: при отказе Finder-автоматизации собирается
# корректный DMG без фона/раскладки (корректность важнее декора).
#
# Использование: tools/build-dmg.sh [путь-к-.app]
#   по умолчанию dist/PocketTTS-GUI-Rust.app

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
APP="${1:-$REPO/dist/PocketTTS-GUI-Rust.app}"
DIST="$REPO/dist"
VOLNAME="PocketTTS-GUI-Rust"
DMG="$DIST/PocketTTS-GUI-Rust-macOS-arm64.dmg"

echo "== 0/7 предусловия =="
[[ -d "$APP" ]] || { echo "ОШИБКА: нет $APP (сначала tools/build-app-bundle.sh)" >&2; exit 1; }
if [[ -e "$DMG" ]]; then
    echo "ОШИБКА: $DMG уже существует — не пересоздаю без явного разрешения." >&2
    echo "Переместите/переименуйте его вручную и повторите." >&2
    exit 1
fi
# .app должен быть подписан и цел (после подписи содержимое не менялось)
codesign --verify --strict --verbose=2 "$APP" 2>&1 | sed 's/^/   /'

WORK="$DIST/.dmg-work.$$"
STAGE="$WORK/staging"
RW="$WORK/rw.dmg"
mkdir -p "$STAGE"
trap 'echo "рабочий каталог оставлен: $WORK (не удалён автоматически)"' EXIT

echo "== 1/7 staging (APFS-клон .app + симлинк Applications) =="
cp -cR "$APP" "$STAGE/PocketTTS-GUI-Rust.app"
ln -s /Applications "$STAGE/Applications"
python3 "$REPO/tools/make_dmg_background.py" >/dev/null
mkdir -p "$STAGE/.background"
cp "$REPO/deps/dmg-background.png" "$STAGE/.background/background.png"

echo "== 2/7 промежуточный UDRW =="
hdiutil create -ov -volname "$VOLNAME" -fs HFS+ -format UDRW \
    -srcfolder "$STAGE" -o "$RW" | sed 's/^/   /'

echo "== 3/7 оформление (Finder; best effort) =="
DEV="$(hdiutil attach -readwrite -noverify -noautoopen "$RW" | grep '^/dev/' | awk '{print $1}' | head -1)"
MOUNT="/Volumes/$VOLNAME"
if [[ -n "$DEV" && -d "$MOUNT" ]]; then
    osascript <<AS 2>/dev/null || echo "   ВНИМАНИЕ: Finder-оформление не применено (продолжаю без фона)"
tell application "Finder"
    tell disk "$VOLNAME"
        open
        set current view of container window to icon view
        set toolbar visible of container window to false
        set statusbar visible of container window to false
        set the bounds of container window to {200, 120, 860, 520}
        set theViewOptions to the icon view options of container window
        set arrangement of theViewOptions to not arranged
        set icon size of theViewOptions to 128
        set background picture of theViewOptions to file ".background:background.png"
        set position of item "PocketTTS-GUI-Rust" of container window to {170, 190}
        set position of item "Applications" of container window to {490, 190}
        set position of item ".background" of container window to {1700, 190}
        close
    end tell
end tell
AS
    hdiutil detach "$DEV" -quiet
else
    echo "   ВНИМАНИЕ: не смонтировался $MOUNT — без оформления"
fi

echo "== 4/7 конвертация UDZO (сжатый, read-only) =="
hdiutil convert "$RW" -format UDZO -imagekey zlib-level=9 -o "$DMG" | sed 's/^/   /'

echo "== 5/7 hdiutil verify =="
hdiutil verify "$DMG" | sed 's/^/   /'

echo "== 6/7 контрольное монтирование и проверки =="
MNTROOT="$WORK/mnt"
mkdir -p "$MNTROOT"
hdiutil attach "$DMG" -readonly -nobrowse -mountpoint "$MNTROOT" | grep '^/dev/' | sed 's/^/   /'
[[ -d "$MNTROOT/PocketTTS-GUI-Rust.app/Contents/MacOS" ]] || { echo "ОШИБКА: в DMG нет .app" >&2; exit 1; }
[[ -x "$MNTROOT/PocketTTS-GUI-Rust.app/Contents/MacOS/PocketTTS-GUI-Rust" ]] || { echo "ОШИБКА: бинарник не исполняем" >&2; exit 1; }
LINK="$(readlink "$MNTROOT/Applications")"
[[ "$LINK" == "/Applications" ]] || { echo "ОШИБКА: Applications → '$LINK' (ожидалось /Applications)" >&2; exit 1; }
echo "   Applications -> $LINK"
codesign --verify --strict "$MNTROOT/PocketTTS-GUI-Rust.app" && echo "   подпись .app внутри DMG: valid"
# read-only-образ: попытка записи обязана провалиться
if touch "$MNTROOT/write-probe" 2>/dev/null; then
    echo "ОШИБКА: образ доступен на запись" >&2; exit 1
else
    echo "   образ read-only: OK"
fi
hdiutil detach "$MNTROOT" -quiet || hdiutil detach "$MNTROOT"

echo "== 7/7 SHA256 =="
( cd "$DIST" && shasum -a 256 "$(basename "$DMG")" | tee "$(basename "$DMG").sha256" )

echo
echo "ИТОГ: $DMG"
ls -lh "$DMG" | awk '{print "  размер: " $5}'
du -sh "$DMG" | awk '{print "  на диске: " $1}'
echo "  скрипт-подсказка: тест установки — шаги в docs/MACOS_APP_BUNDLE.md"
echo "OK"

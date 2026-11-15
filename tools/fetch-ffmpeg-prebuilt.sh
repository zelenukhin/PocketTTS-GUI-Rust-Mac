#!/usr/bin/env bash
# Загрузка и проверка ГОТОВОГО статического ffmpeg (macOS arm64) для .app
# bundle. Приоритетный источник — стабильные сборки martin-riedl.de
# (полностью статические, только системные фреймворки macOS; сборки
# подписаны автором, установщики нотаризованы — см. сайт).
#
# Закреплено (плавающий latest НЕ используется):
#   источник:  https://ffmpeg.martin-riedl.de/
#   версия:    FFmpeg 9.0.2, сборка 1789931890 (20.09.2026)
#   URL:       https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2/ffmpeg.zip
#   SHA256:    c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924
#   лицензия:  GPL-3 (configure: --enable-gpl --enable-version3; x264/x265
#              и др.); lame 4.0 (LGPL), opus 1.6.1 (BSD-3), openssl 3.6.4
#              (Apache-2.0) — состав в versions.txt рядом с бинарником.
#
# Проверки (все обязательны, failure = отказ):
#   1. SHA256 zip по официальному sidecar-файлу .sha256
#   2. file: Mach-O arm64
#   3. otool -L: ТОЛЬКО системные библиотеки macOS (без /opt,/usr/local,…)
#   4. LC_BUILD_VERSION minos ≤ 13.0 (совместимость с macOS Ventura 13.7.8)
#   5. запуск -version на этой машине
#   6. энкодеры libmp3lame/libopus, муксеры mp3/opus
#   7. фактическое кодирование PCM s16le из stdin ВО ВСЕХ пресетах GUI
#      (MP3 -V0/-V2/-V4/192k/128k; Opus 96k/64k/32k)
#
# Безопасность: скрипт ничего не удаляет (docs/SAFETY_AUDIT.md); архив
# скачивается в свой отдельный каталог (недоверенные данные), распаковка
# в отдельный каталог.
#
# Использование: tools/fetch-ffmpeg-prebuilt.sh
# Результат:     deps/ffmpeg-prebuilt/ffmpeg
#                deps/ffmpeg-prebuilt/ffmpeg.zip.sha256
#                deps/ffmpeg-prebuilt/ffmpeg-versions.txt
#                deps/ffmpeg-prebuilt/NOTICE-ffmpeg.txt
#
# Резервный вариант (если источник исчез/не проходит проверки) —
# самостоятельная минимальная сборка: tools/build-ffmpeg-static.sh

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$REPO/deps/ffmpeg-prebuilt"
DL="$ROOT/dl.martin-riedl-9.0.2"

BASE_URL="https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2"
ZIP_SHA256="c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924"

if [[ -f "$ROOT/ffmpeg" && -f "$ROOT/ffmpeg.zip.sha256" ]]; then
    echo "OK: $ROOT/ffmpeg уже загружен и проверен"
    exit 0
fi

mkdir -p "$DL"
if [[ ! -f "$DL/ffmpeg.zip" ]]; then
    echo ">> скачивание $BASE_URL/ffmpeg.zip"
    curl -fL --retry 3 --connect-timeout 20 "$BASE_URL/ffmpeg.zip" -o "$DL/ffmpeg.zip"
    curl -fsSL --retry 3 "$BASE_URL/ffmpeg.zip.sha256" -o "$DL/ffmpeg.zip.sha256"
    curl -fsSL --retry 3 "$BASE_URL/versions.txt" -o "$DL/versions.txt"
fi
echo ">> проверка SHA256 (sidecar + закреплённое значение)"
SIDECAR="$(awk '{print $1}' "$DL/ffmpeg.zip.sha256")"
GOT="$(shasum -a 256 "$DL/ffmpeg.zip" | awk '{print $1}')"
[[ "$GOT" == "$ZIP_SHA256" ]] || { echo "ОШИБКА: SHA256 zip ($GOT) != закреплённого ($ZIP_SHA256)" >&2; exit 1; }
[[ "$SIDECAR" == "$ZIP_SHA256" ]] || { echo "ОШИБКА: SHA256 zip не совпадает с официальным sidecar" >&2; exit 1; }
echo "   SHA256 OK: $GOT"

if [[ ! -f "$DL/unpacked/ffmpeg" ]]; then
    mkdir -p "$DL/unpacked"
    unzip -o "$DL/ffmpeg.zip" -d "$DL/unpacked" >/dev/null
fi
FF="$DL/unpacked/ffmpeg"

echo ">> 1) архитектура"
file "$FF"
file "$FF" | grep -q "Mach-O 64-bit executable arm64" \
    || { echo "ОШИБКА: не arm64 executable" >&2; exit 1; }

echo ">> 2) зависимости (только системные)"
otool -L "$FF" | sed 's/^/   /'
if otool -L "$FF" | tail -n +2 | grep -E "/opt/|/usr/local/|/Users/|@rpath|@loader_path"; then
    echo "ОШИБКА: внешние/нестационарные зависимости" >&2; exit 1
fi

echo ">> 3) минимальная версия macOS"
MINOS="$(otool -l "$FF" | awk '/LC_BUILD_VERSION/{f=1} f && /minos/{print $2; exit}')"
echo "   minos = $MINOS"
[[ -n "$MINOS" ]] || { echo "ОШИБКА: LC_BUILD_VERSION/minos не найден" >&2; exit 1; }
MAJOR="${MINOS%%.*}"
[[ "$MAJOR" -le 13 ]] || { echo "ОШИБКА: требует macOS ≥ $MINOS (не подходит для Ventura 13.7.8)" >&2; exit 1; }

echo ">> 4) запуск на этой машине"
"$FF" -hide_banner -version | head -2

echo ">> 5) энкодеры/муксеры"
"$FF" -hide_banner -encoders 2>/dev/null | grep -E "libmp3lame|libopus" | sed 's/^/   /'
"$FF" -hide_banner -muxers 2>/dev/null | grep -E " (mp3|opus) " | sed 's/^/   /'
"$FF" -hide_banner -encoders 2>/dev/null | grep -q libmp3lame || { echo "ОШИБКА: нет libmp3lame" >&2; exit 1; }
"$FF" -hide_banner -encoders 2>/dev/null | grep -q libopus || { echo "ОШИБКА: нет libopus" >&2; exit 1; }

echo ">> 6) кодирование PCM s16le из stdin (пресеты GUI)"
T="$(mktemp -d "${TMPDIR:-/tmp}/pockettts_ffmpeg_prebuilt.XXXXXX")"
head -c 144000 /dev/zero > "$T/pcm.raw"   # 3 c тишины, s16le 24 кГц моно
check() { # check <имя> <кодек> <парам1> <парам2> <выход>
    local name="$1" codec="$2" p1="$3" p2="$4" out="$5"
    "$FF" -n -hide_banner -loglevel error -f s16le -ar 24000 -ac 1 \
        -i pipe:0 -codec:a "$codec" "$p1" "$p2" "$T/$out" < "$T/pcm.raw"
    local rc=$?
    local size
    size="$(stat -f%z "$T/$out" 2>/dev/null || echo 0)"
    echo -n "   $name: rc=$rc size=$size"
    # тишина жмётся очень компактно (Opus 3 c ≈ 0.8 КиБ), поэтому
    # валидность проверяем декодированием результата тем же ffmpeg
    local drc
    "$FF" -v error -i "$T/$out" -f null - >/dev/null 2>&1
    drc=$?
    echo " decode_rc=$drc"
    [[ $rc -eq 0 && $drc -eq 0 && "$size" -gt 400 ]] \
        || { echo "ОШИБКА: пресет $name (encode rc=$rc, decode rc=$drc, size=$size)" >&2; exit 1; }
}
check "MP3 -V0"     libmp3lame -q:a 0 v0.mp3
check "MP3 -V2"     libmp3lame -q:a 2 v2.mp3
check "MP3 -V4"     libmp3lame -q:a 4 v4.mp3
check "MP3 192k"    libmp3lame -b:a 192k 192k.mp3
check "MP3 128k"    libmp3lame -b:a 128k 128k.mp3
check "Opus 96k"    libopus -b:a 96k 96k.opus
check "Opus 64k"    libopus -b:a 64k 64k.opus
check "Opus 32k"    libopus -b:a 32k 32k.opus
file "$T"/*.mp3 "$T"/*.opus | sed 's/^/   /'

echo ">> установка в $ROOT"
cp "$FF" "$ROOT/ffmpeg"
chmod +x "$ROOT/ffmpeg"
cp "$DL/ffmpeg.zip.sha256" "$ROOT/ffmpeg.zip.sha256"
cp "$DL/versions.txt" "$ROOT/ffmpeg-versions.txt"
cat > "$ROOT/NOTICE-ffmpeg.txt" <<'EOF'
PocketTTS-GUI-Rust — NOTICE about the bundled FFmpeg binary
============================================================

The file "ffmpeg" bundled in Contents/MacOS of this application is the
prebuilt STATIC FFmpeg 9.0.2 binary for macOS (Apple Silicon) published at:

    https://ffmpeg.martin-riedl.de/
    https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2/ffmpeg.zip

ZIP SHA-256: c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924

That build is configured with --enable-gpl --enable-version3 and includes
GPL components (x264, x265, …), therefore the combined binary is licensed
under the GNU General Public License v3 (see the GPL text shipped with the
application and https://ffmpeg.org/legal.html). FFmpeg source code for the
exact versions used is available from https://ffmpeg.org/releases/ (this
build: ffmpeg-9.0.2) and the build script used by the publisher is published
at https://git.martin-riedl.de/ffmpeg/build-script. The exact versions of
all statically linked libraries are listed in ffmpeg-versions.txt shipped
next to this notice.

Third-party library licenses: libmp3lame (LGPL-2.0+, https://lame.sourceforge.io/),
Opus (BSD-3-Clause, https://opus-codec.org/), OpenSSL 3 (Apache-2.0),
and the libraries listed in ffmpeg-versions.txt (GPL/LGPL/BSD as per their
upstream projects).

PocketTTS-GUI-Rust itself is GPL-3.0-only (see LICENSE-TERATTS-ANDROID and
the project repository).

The binary is used here unmodified; it was re-signed (ad-hoc) as part of the
application bundle packaging.
EOF
echo "OK: $ROOT/ffmpeg (все проверки пройдены)"

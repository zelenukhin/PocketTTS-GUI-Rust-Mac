#!/usr/bin/env bash
# Сборка минимального СТАТИЧЕСКОГО ffmpeg (macOS arm64) для .app bundle.
#
# Приложение использует ffmpeg ТОЛЬКО как энкодер PCM s16le из stdin:
#   ffmpeg -n -hide_banner -loglevel error -f s16le -ar <rate> -ac 1 \
#     -i pipe:0 -codec:a libmp3lame|libopus <preset> <out>
# поэтому собираются лишь: протоколы pipe/file, demuxer s16le, декодер
# pcm_s16le, муксеры mp3/opus, энкодеры libmp3lame/libopus.
#
# Статическая линковка => один самодостаточный бинарник без внешних dylib
# (никаких /opt/homebrew, /opt/local в otool -L) и без зависимостей от
# системных версий библиотек. Лицензии: ffmpeg+libmp3lame => GPL-2+,
# libopus => BSD-3-Clause; копии LICENSE сохраняются рядом с бинарником.
#
# Безопасность: скрипт ничего не удаляет (политика docs/SAFETY_AUDIT.md).
# Каждый архив скачивается в СВОЙ новый пустой каталог и распаковывается
# в отдельный каталог (недоверенные данные). Повторный запуск при уже
# готовом бинарнике deps/ffmpeg-static/ffmpeg — no-op (перезапуск возможен
# только после ручного перемещения каталога).
#
# Использование: tools/build-ffmpeg-static.sh
# Результат:     deps/ffmpeg-static/ffmpeg (+ deps/ffmpeg-static/licenses/)

set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
BUILD="$REPO/deps/ffmpeg-build"
OUT="$REPO/deps/ffmpeg-static"

LAME_VER=3.100
OPUS_VER=1.6.1
FFMPEG_VER=9.0.2
# SHA256: lame 3.100 — пакетная база Debian (lame_3.100.orig.tar.gz);
#   opus 1.6.1 и ffmpeg 9.0.2 — формулы Homebrew (homebrew-core).
#   Двойная проверка при смене версии обязательна!
LAME_SHA256=ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e
OPUS_SHA256=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1
FFMPEG_SHA256=8c3850283eb25fa026482078a04051e0be17347b09ef81a0849bec15a96e002e

if [[ -f "$OUT/ffmpeg" ]]; then
    echo "OK: $OUT/ffmpeg уже собран (повторная сборка не требуется)"
    exit 0
fi

# Каждый дистрибутив — свой пустой каталог загрузки и свой каталог исходников
dl() { # dl <url> <sha256> <name>
    local url="$1" sha="$2" name="$3"
    mkdir -p "$BUILD/dl.$name"
    local f="$BUILD/dl.$name/$name.archive"
    if [[ ! -f "$f" ]]; then
        echo ">> скачивание $url"
        curl -fL --retry 3 --connect-timeout 20 "$url" -o "$f"
    fi
    echo "$sha  $f" | shasum -a 256 -c -
    mkdir -p "$BUILD/src.$name"
    tar -xf "$f" -C "$BUILD/src.$name" --strip-components 1
}

echo "== 1/4 libmp3lame $LAME_VER =="
dl "https://downloads.sourceforge.net/project/lame/lame/${LAME_VER}/lame-${LAME_VER}.tar.gz" \
   "$LAME_SHA256" "lame-$LAME_VER"

echo "== 2/4 libopus $OPUS_VER =="
# ftp.osuosl.org (URL формулы Homebrew) на macOS 13 не проходит проверку
# цепочки CA, у GitHub-релиза xiph/opus нет tarball-ассетов; канонический
# downloads.xiph.org отдаёт redirect (-L) и работает
dl "https://downloads.xiph.org/releases/opus/opus-${OPUS_VER}.tar.gz" \
   "$OPUS_SHA256" "opus-$OPUS_VER"

echo "== 3/4 ffmpeg $FFMPEG_VER =="
dl "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VER}.tar.xz" \
   "$FFMPEG_SHA256" "ffmpeg-$FFMPEG_VER"

export MACOSX_DEPLOYMENT_TARGET=13.0
STAGE="$BUILD/stage"
mkdir -p "$STAGE"
J="$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"

echo "== 4/4 сборка =="
(
    cd "$BUILD/src.lame-$LAME_VER"
    [[ -f Makefile ]] || ./configure --prefix="$STAGE/lame" \
        --disable-shared --enable-static --disable-frontend --disable-dependency-tracking
    make -j"$J" >/dev/null && make install >/dev/null
)
(
    cd "$BUILD/src.opus-$OPUS_VER"
    [[ -f Makefile ]] || ./configure --prefix="$STAGE/opus" \
        --disable-shared --enable-static --disable-doc --disable-extra-programs
    make -j"$J" >/dev/null && make install >/dev/null
)
(
    cd "$BUILD/src.ffmpeg-$FFMPEG_VER"
    [[ -f ffbuild/config.mak ]] || PKG_CONFIG_PATH="$STAGE/lame/lib/pkgconfig:$STAGE/opus/lib/pkgconfig" \
    ./configure --prefix="$STAGE/ffmpeg" --cc=clang \
        --enable-static --disable-shared --disable-autodetect \
        --disable-debug --disable-doc --disable-ffplay --disable-ffprobe \
        --disable-everything \
        --enable-protocol=file --enable-protocol=pipe \
        --enable-demuxer=s16le --enable-decoder=pcm_s16le \
        --enable-muxer=mp3 --enable-muxer=opus \
        --enable-libmp3lame --enable-encoder=libmp3lame \
        --enable-libopus --enable-encoder=libopus
    make -j"$J" ffmpeg >/dev/null && make install >/dev/null
)

BIN="$STAGE/ffmpeg/bin/ffmpeg"
test -x "$BIN"

# Проверка: только системные библиотеки, никаких внешних dylib
echo "== otool -L (должны быть только системные) =="
otool -L "$BIN" | sed 's/^/   /'
if otool -L "$BIN" | grep -E "/opt/|/usr/local/|/Users/"; then
    echo "ОШИБКА: ffmpeg слинкован с внешними библиотеками" >&2
    exit 1
fi
echo "== проверка энкодеров =="
"$BIN" -hide_banner -encoders 2>/dev/null | grep -E "libmp3lame|libopus" | sed 's/^/   /'
"$BIN" -hide_banner -muxers 2>/dev/null | grep -E " (mp3|opus) " | sed 's/^/   /'

mkdir -p "$OUT/licenses"
cp "$BIN" "$OUT/ffmpeg"
chmod +x "$OUT/ffmpeg"
# лицензии сторонних компонент (GPL для ffmpeg обязывает распространять
# текст лицензии вместе с бинарником)
cp "$BUILD/src.ffmpeg-$FFMPEG_VER/COPYING.GPLv2" "$OUT/licenses/ffmpeg-COPYING.GPLv2"
cp "$BUILD/src.lame-$LAME_VER/COPYING" "$OUT/licenses/lame-COPYING.LGPL.txt" 2>/dev/null || true
cp "$BUILD/src.opus-$OPUS_VER/COPYING" "$OUT/licenses/opus-COPYING.BSD"
echo "OK: $OUT/ffmpeg"
"$OUT/ffmpeg" -version | head -2

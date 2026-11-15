#!/usr/bin/env python3
"""Фон установочного DMG PocketTTS-GUI-Rust (660×400, PNG, stdlib).

Тёмная подложка + горизонтальная стрелка слева (иконка приложения)
направо (символссылка Applications) и подсказка. Позиции иконок
задаются AppleScript'ом в tools/build-dmg.sh: app {170,190},
Applications {490,190}, размер иконки 128 (центры ~234/554, y≈254).
"""
import pathlib
import struct
import sys
import zlib

W, H = 660, 400
BG_TOP = (17, 24, 39)     # тёмный синий
BG_BOT = (8, 12, 22)
ARROW = (94, 234, 212)    # teal, как иконка приложения
TEXT = (148, 163, 184)    # slate-400

# Стрелка: горизонтальная y≈254 (центр иконок), от x=270 до x=520
AY = 254
SHAFT_X0, SHAFT_X1 = 272, 468
SHAFT_HALF = 16
HEAD_HALF_W, HEAD_HALF_H = 52, 44

TITLE = "PocketTTS-GUI-Rust"
SUBTITLE = "drag the app to Applications"


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def inside_arrow(x: float, y: float) -> bool:
    # трапеция наконечника (правый конец)
    if SHAFT_X1 <= x <= SHAFT_X1 + HEAD_HALF_W:
        t = (x - SHAFT_X1) / HEAD_HALF_W  # 0..1
        half = HEAD_HALF_H * (1.0 - t)
        return abs(y - AY) <= half
    # ствол
    if SHAFT_X0 <= x < SHAFT_X1:
        return abs(y - AY) <= SHAFT_HALF
    return False


def coverage(x: int, y: int, fn) -> float:
    n = 0
    for dy in (-0.33, 0.0, 0.33):
        for dx in (-0.33, 0.0, 0.33):
            if fn(x + dx + 0.5, y + dy + 0.5):
                n += 1
    return n / 9.0


def main() -> int:
    repo = pathlib.Path(__file__).resolve().parent.parent
    out = repo / "deps" / "dmg-background.png"
    rows = []
    for y in range(H):
        row = bytearray([0])
        bg = lerp(BG_TOP, BG_BOT, y / (H - 1))
        for x in range(W):
            r, g, b = bg
            a_arrow = coverage(x, y, inside_arrow)
            if a_arrow > 0:
                r = round(ARROW[0] * a_arrow + r * (1 - a_arrow))
                g = round(ARROW[1] * a_arrow + g * (1 - a_arrow))
                b = round(ARROW[2] * a_arrow + b * (1 - a_arrow))
            row += bytes((r, g, b, 255))
        rows.append(bytes(row))

    # Текст «руками» без шрифта: заголовок — простая плашка-строка
    # (текст рендерить нечем; подсказку даёт сама стрелка + README).
    # Небольшая подпись-линия под стрелкой:
    for y in range(AY + HEAD_HALF_H + 26, AY + HEAD_HALF_H + 30):
        row = bytearray(rows[y])
        for x in range(SHAFT_X0, SHAFT_X1 + HEAD_HALF_W):
            t = (x - SHAFT_X0) / (SHAFT_X1 + HEAD_HALF_W - SHAFT_X0)
            c = lerp(ARROW, TEXT, t)
            i = 1 + (y * W + x) * 4
            row[i : i + 3] = bytes(c)
        rows[y] = bytes(row)

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(
            ">I", zlib.crc32(tag + data) & 0xFFFFFFFF
        )

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(b"".join(rows), 9))
    png += chunk(b"IEND", b"")
    out.write_bytes(png)
    print(f"background: {out} ({out.stat().st_size} байт)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

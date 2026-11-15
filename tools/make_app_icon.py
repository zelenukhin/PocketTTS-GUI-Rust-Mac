#!/usr/bin/env python3
"""Генерация AppIcon.icns для PocketTTS-GUI-Rust (macOS arm64).

Рисует 1024×1024 PNG (тёмный скруглённый квадрат + эквалайзер-волна)
чистой stdlib-Python (zlib/struct), ресайзит sips'ом в iconset и собирает
iconutil'ом. Ничего не удаляет; результат — deps/AppIcon.iconset и
deps/AppIcon.icns.
"""
import math
import pathlib
import struct
import subprocess
import sys
import zlib

SIZE = 1024
RADIUS = 232
BG_TOP = (30, 41, 59)      # slate-800
BG_BOT = (12, 17, 32)      # почти чёрный синий
BAR_TOP = (94, 234, 212)   # teal-300
BAR_BOT = (56, 189, 248)   # sky-400

BARS = [  # (центр x, полувысота)
    (252 + 36 + 0 * 112, 118),
    (252 + 36 + 1 * 112, 216),
    (252 + 36 + 2 * 112, 300),
    (252 + 36 + 3 * 112, 216),
    (252 + 36 + 4 * 112, 118),
]
BAR_W = 72
BAR_R = 36  # скругление концов полос (полукруг)


def inside_rounded_rect(x: float, y: float) -> bool:
    """Скруглённый квадрат [0,SIZE)² с радиусом RADIUS."""
    cx = min(max(x, RADIUS), SIZE - RADIUS)
    cy = min(max(y, RADIUS), SIZE - RADIUS)
    return (x - cx) ** 2 + (y - cy) ** 2 <= RADIUS**2


def inside_rrect(x: float, y: float, x0: float, y0: float, x1: float, y1: float, r: float) -> bool:
    cx = min(max(x, x0 + r), x1 - r)
    cy = min(max(y, y0 + r), y1 - r)
    return (x - cx) ** 2 + (y - cy) ** 2 <= r * r


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def coverage(fn) -> float:
    """Антиалиасинг 3×3 (субпиксели)."""
    n = 0
    for dy in (-0.33, 0.0, 0.33):
        for dx in (-0.33, 0.0, 0.33):
            if fn(dx, dy):
                n += 1
    return n / 9.0


def main() -> int:
    repo = pathlib.Path(__file__).resolve().parent.parent
    iconset = repo / "deps" / "AppIcon.iconset"
    iconset.mkdir(parents=True, exist_ok=True)
    big = iconset / "icon_512x512@2x.png"  # 1024×1024

    rows = []
    for y in range(SIZE):
        row = bytearray([0])  # filter: none
        t_bg = y / (SIZE - 1)
        bg = lerp(BG_TOP, BG_BOT, t_bg)
        for x in range(SIZE):
            a_bg = coverage(lambda dx, dy: inside_rounded_rect(x + dx + 0.5, y + dy + 0.5))
            r, g, b = bg
            a = a_bg
            for bx, bh in BARS:
                x0, x1 = bx - BAR_W / 2, bx + BAR_W / 2
                y0, y1 = 512 - bh, 512 + bh
                a_bar = coverage(
                    lambda dx, dy: inside_rrect(
                        x + dx + 0.5, y + dy + 0.5, x0, y0, x1, y1, BAR_R
                    )
                )
                if a_bar > 0:
                    t = max(0.0, min(1.0, (y - y0) / max(1.0, y1 - y0)))
                    col = lerp(BAR_TOP, BAR_BOT, t)
                    # бар поверх фона
                    r = round(col[0] * a_bar + r * (1 - a_bar))
                    g = round(col[1] * a_bar + g * (1 - a_bar))
                    b = round(col[2] * a_bar + b * (1 - a_bar))
            row += bytes((r, g, b, round(a * 255)))
        rows.append(bytes(row))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(
            ">I", zlib.crc32(tag + data) & 0xFFFFFFFF
        )

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(b"".join(rows), 9))
    png += chunk(b"IEND", b"")
    big.write_bytes(png)
    print(f"PNG 1024: {big} ({big.stat().st_size} байт)")

    # ресайз sips'ом во все размеры iconset
    sizes = [
        ("icon_16x16.png", 16), ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32), ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128), ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256), ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
    ]
    for name, px in sizes:
        out = iconset / name
        subprocess.run(
            ["sips", "-z", str(px), str(px), str(big), "--out", str(out)],
            check=True, capture_output=True,
        )

    icns = repo / "deps" / "AppIcon.icns"
    subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(icns)], check=True)
    print(f"ICNS: {icns} ({icns.stat().st_size} байт)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

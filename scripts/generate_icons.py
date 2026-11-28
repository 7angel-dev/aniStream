#!/usr/bin/env python3
"""Procedural generator for AniStream app icons from the canonical 9x9 matrix."""

import argparse
import os
import struct
import zlib

GLYPH_MATRIX = [
    "..#####..",
    ".#..#..#.",
    "#..#....#",
    "#.##.##.#",
    "#.#####.#",
    "#.#####.#",
    "#.#.#.#.#",
    ".##...##.",
    "..#...#..",
]
GRID_SIZE = 9

BG_MATTE = (0x12, 0x14, 0x17, 0xFF)
BORDER_MUTED = (0x2A, 0x2E, 0x35, 0xFF)
GLYPH_WHITE = (0xFF, 0xFF, 0xFF, 0xFF)
SQUIRCLE_EXPONENT = 4.6

MACOS_ICONSET_FILES = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

WINDOWS_ICO_SIZES = [16, 32, 48, 64, 256]


def blend_rgba(under: tuple[int, int, int, int], over: tuple[int, int, int, int], t: float) -> tuple[int, int, int, int]:
    t = max(0.0, min(1.0, t))
    return (
        round(under[0] * (1.0 - t) + over[0] * t),
        round(under[1] * (1.0 - t) + over[1] * t),
        round(under[2] * (1.0 - t) + over[2] * t),
        round(under[3] * (1.0 - t) + over[3] * t),
    )


def squircle_sdf_pixels(px: float, py: float, center: float, half_size: float) -> float:
    u = abs(px - center) / half_size
    v = abs(py - center) / half_size
    if u == 0.0 and v == 0.0:
        return -half_size
    up = u ** SQUIRCLE_EXPONENT
    vp = v ** SQUIRCLE_EXPONENT
    total = up + vp
    norm = total ** (1.0 / SQUIRCLE_EXPONENT)
    scale = total ** (1.0 / SQUIRCLE_EXPONENT - 1.0)
    gu = (u ** (SQUIRCLE_EXPONENT - 1.0)) * scale
    gv = (v ** (SQUIRCLE_EXPONENT - 1.0)) * scale
    grad_len = max((gu * gu + gv * gv) ** 0.5, 1e-6)
    return (norm - 1.0) * half_size / grad_len


def render_rgba_rows(size: int) -> list[list[tuple[int, int, int, int]]]:
    s = float(size)
    pad = float(round(s * 0.09))
    box_w = max(4.0, s - 2.0 * pad)
    half_size = box_w * 0.5
    center = s * 0.5
    border_w = max(1.0, s * 0.015)

    glyph_scale = max(1, round((box_w * 0.52) / GRID_SIZE))
    glyph_w = GRID_SIZE * glyph_scale
    glyph_x0 = (size - glyph_w) // 2
    glyph_y0 = (size - glyph_w) // 2

    rows: list[list[tuple[int, int, int, int]]] = []
    for y in range(size):
        row: list[tuple[int, int, int, int]] = []
        in_y = glyph_y0 <= y < glyph_y0 + glyph_w
        gy = (y - glyph_y0) // glyph_scale if in_y else -1
        for x in range(size):
            in_x = glyph_x0 <= x < glyph_x0 + glyph_w
            if in_y and in_x and GLYPH_MATRIX[gy][(x - glyph_x0) // glyph_scale] == "#":
                row.append(GLYPH_WHITE)
                continue

            sdf = squircle_sdf_pixels(x + 0.5, y + 0.5, center, half_size)
            if sdf >= 0.5:
                row.append((0, 0, 0, 0))
            else:
                outer_alpha = max(0.0, min(1.0, 0.5 - sdf))
                if sdf <= -border_w - 0.5:
                    border_cov = 0.0
                elif sdf >= -border_w + 0.5:
                    border_cov = 1.0
                else:
                    border_cov = sdf + border_w + 0.5
                r, g, b, _ = blend_rgba(BG_MATTE, BORDER_MUTED, border_cov)
                row.append((r, g, b, round(outer_alpha * 255.0)))
        rows.append(row)
    return rows


def encode_png(size: int, rows: list[list[tuple[int, int, int, int]]]) -> bytes:
    raw_rows = bytearray()
    for row in rows:
        raw_rows.append(0)
        for r, g, b, a in row:
            raw_rows.extend((r, g, b, a))

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw_rows), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def encode_bmp_dib(size: int, rows: list[list[tuple[int, int, int, int]]]) -> bytes:
    # 32-bit BGRA BI_RGB DIB with bottom-up scanlines + 1bpp AND mask.
    header = struct.pack(
        "<IIIHHIIIIII",
        40,         # biSize
        size,       # biWidth
        size * 2,   # biHeight (XOR + AND masks)
        1,          # biPlanes
        32,         # biBitCount
        0,          # biCompression = BI_RGB
        0,          # biSizeImage
        0,          # biXPelsPerMeter
        0,          # biYPelsPerMeter
        0,          # biClrUsed
        0,          # biClrImportant
    )
    xor_bytes = bytearray()
    and_stride = ((size + 31) // 32) * 4
    and_bytes = bytearray()
    for row in reversed(rows):
        and_row = bytearray(and_stride)
        for x, (r, g, b, a) in enumerate(row):
            xor_bytes.extend((b, g, r, a))
            if a == 0:
                and_row[x // 8] |= 0x80 >> (x % 8)
        and_bytes.extend(and_row)
    return header + bytes(xor_bytes) + bytes(and_bytes)


def build_ico(sizes: list[int]) -> bytes:
    images: list[tuple[int, bytes]] = []
    for size in sizes:
        rows = render_rgba_rows(size)
        if size >= 256:
            payload = encode_png(size, rows)
        else:
            payload = encode_bmp_dib(size, rows)
        images.append((size, payload))

    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    blobs = bytearray()
    for size, payload in images:
        dim = 0 if size >= 256 else size
        entries.extend(
            struct.pack(
                "<BBBBHHII",
                dim,
                dim,
                0,
                0,
                1,
                32,
                len(payload),
                offset,
            )
        )
        blobs.extend(payload)
        offset += len(payload)
    return header + bytes(entries) + bytes(blobs)


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate AniStream pixel icons.")
    parser.add_argument("--iconset", help="Output directory for macOS .iconset PNGs")
    parser.add_argument("--png", nargs=2, metavar=("SIZE", "PATH"), help="Write single PNG")
    parser.add_argument("--ico", help="Write multi-resolution Windows .ico (16, 32, 48, 64, 256)")
    args = parser.parse_args()

    if not args.iconset and not args.png and not args.ico:
        parser.error("Provide at least one of --iconset, --png, or --ico")

    if args.iconset:
        os.makedirs(args.iconset, exist_ok=True)
        rendered: dict[int, bytes] = {}
        for filename, size in MACOS_ICONSET_FILES:
            if size not in rendered:
                rendered[size] = encode_png(size, render_rgba_rows(size))
            with open(os.path.join(args.iconset, filename), "wb") as f:
                f.write(rendered[size])

    if args.png:
        size = int(args.png[0])
        out_path = args.png[1]
        os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
        with open(out_path, "wb") as f:
            f.write(encode_png(size, render_rgba_rows(size)))

    if args.ico:
        os.makedirs(os.path.dirname(os.path.abspath(args.ico)), exist_ok=True)
        with open(args.ico, "wb") as f:
            f.write(build_ico(WINDOWS_ICO_SIZES))


if __name__ == "__main__":
    main()

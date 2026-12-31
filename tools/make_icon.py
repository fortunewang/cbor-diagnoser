#!/usr/bin/env python3
"""Generate the CBOR Diagnoser application icon.

The mark is a white magnifying glass (the "diagnoser") whose lens frames a pair
of square brackets (the CDN containers of a CBOR diagnostic document) on a
rounded indigo-to-cyan tile.

Everything is drawn with signed distance fields in a 256x256 design space and
downsampled from a supersampled render, so it needs no third-party packages.
Outputs, relative to the repository root:

    crates/cbor-diagnoser/assets/icon.ico   multi-size Windows icon (16..256)
    crates/cbor-diagnoser/assets/icon.png   256x256 PNG (used in-app + docs)
    docs/icon.png                           copy for the README

Run with ``python tools/make_icon.py``; add ``--preview DIR`` to also write a
contact sheet for eyeballing the small sizes.
"""

from __future__ import annotations

import argparse
import math
import os
import struct
import zlib

DESIGN = 256.0

# Palette: indigo -> blue -> teal, plus the white glyph.
GRADIENT = (
    (0.00, (0x4F, 0x46, 0xE5)),
    (0.55, (0x25, 0x63, 0xEB)),
    (1.00, (0x08, 0x91, 0xB2)),
)
GLYPH = (0xFF, 0xFF, 0xFF)

TILE_RADIUS = 56.0

# Glyph geometry (design units).
RING_CENTER = (110.0, 110.0)
RING_MID = 53.0  # midpoint radius of the lens ring
RING_HALF = 11.0  # half stroke width -> outer 64, inner 42
HANDLE = ((148.0, 148.0), (196.0, 196.0), 28.0)  # a, b, stroke width

# Square brackets inside the lens, as capsules: (a, b, stroke width). The arms
# stop short of the centre so the two brackets keep a clear gap.
BRACKET_STROKE = 10.0
BRACKETS = (
    # [
    ((86.0, 82.0), (86.0, 138.0), BRACKET_STROKE),
    ((86.0, 82.0), (100.0, 82.0), BRACKET_STROKE),
    ((86.0, 138.0), (100.0, 138.0), BRACKET_STROKE),
    # ]
    ((134.0, 82.0), (134.0, 138.0), BRACKET_STROKE),
    ((120.0, 82.0), (134.0, 82.0), BRACKET_STROKE),
    ((120.0, 138.0), (134.0, 138.0), BRACKET_STROKE),
)


def clamp(value: float, lo: float = 0.0, hi: float = 1.0) -> float:
    return lo if value < lo else hi if value > hi else value


def sd_round_box(px: float, py: float, half: float, radius: float) -> float:
    qx = abs(px - DESIGN / 2) - half + radius
    qy = abs(py - DESIGN / 2) - half + radius
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - radius


def sd_capsule(px: float, py: float, a, b, width: float) -> float:
    ax, ay = a
    bx, by = b
    dx, dy = bx - ax, by - ay
    length_sq = dx * dx + dy * dy
    t = 0.0 if length_sq == 0.0 else clamp(((px - ax) * dx + (py - ay) * dy) / length_sq)
    return math.hypot(px - (ax + dx * t), py - (ay + dy * t)) - width / 2


def glyph_distance(px: float, py: float, variant: str) -> float:
    """Signed distance to the white glyph, including optical-size tweaks."""
    if variant == "compact":
        # Up to 32 px the brackets blur into a blob, so the lens gets a solid
        # pupil and the strokes are thickened to survive pixel hinting.
        ring_half, handle_w = 14.0, 33.0
    else:
        ring_half, handle_w = RING_HALF, HANDLE[2]

    cx, cy = RING_CENTER
    ring = abs(math.hypot(px - cx, py - cy) - RING_MID) - ring_half
    handle = sd_capsule(px, py, HANDLE[0], HANDLE[1], handle_w)
    distance = min(ring, handle)

    if variant == "compact":
        distance = min(distance, math.hypot(px - cx, py - cy) - 17.0)
    else:
        for a, b, width in BRACKETS:
            distance = min(distance, sd_capsule(px, py, a, b, width))
    return distance


def variant_for(size: int) -> str:
    return "compact" if size <= 32 else "regular"


def gradient_at(px: float, py: float) -> tuple[float, float, float]:
    t = clamp((px + py) / (2.0 * DESIGN))
    for index in range(1, len(GRADIENT)):
        prev_t, prev_rgb = GRADIENT[index - 1]
        next_t, next_rgb = GRADIENT[index]
        if t <= next_t:
            local = (t - prev_t) / (next_t - prev_t)
            return tuple(
                (prev_rgb[c] + (next_rgb[c] - prev_rgb[c]) * local) / 255.0
                for c in range(3)
            )
    return tuple(c / 255.0 for c in GRADIENT[-1][1])


def render(size: int) -> list[tuple[int, int, int, int]]:
    """Render one icon at ``size`` px as straight-alpha RGBA rows."""
    supersample = 8 if size <= 32 else 4 if size <= 64 else 2 if size <= 128 else 1
    width = size * supersample
    scale = width / DESIGN
    variant = variant_for(size)

    # Premultiplied RGBA accumulator per output pixel.
    accum = [[[0.0, 0.0, 0.0, 0.0] for _ in range(size)] for _ in range(size)]

    for hi_y in range(width):
        py = (hi_y + 0.5) / scale
        out_y = hi_y // supersample
        row = accum[out_y]
        for hi_x in range(width):
            px = (hi_x + 0.5) / scale
            tile_cov = clamp(0.5 - sd_round_box(px, py, DESIGN / 2, TILE_RADIUS) * scale)
            if tile_cov <= 0.0:
                continue
            glyph_cov = clamp(0.5 - glyph_distance(px, py, variant) * scale)
            r, g, b = gradient_at(px, py)
            if glyph_cov > 0.0:
                r += (GLYPH[0] / 255.0 - r) * glyph_cov
                g += (GLYPH[1] / 255.0 - g) * glyph_cov
                b += (GLYPH[2] / 255.0 - b) * glyph_cov
            alpha = tile_cov
            pixel = row[hi_x // supersample]
            pixel[0] += r * alpha
            pixel[1] += g * alpha
            pixel[2] += b * alpha
            pixel[3] += alpha

    divisor = float(supersample * supersample)
    out: list[tuple[int, int, int, int]] = []
    for y in range(size):
        for x in range(size):
            r, g, b, a = (channel / divisor for channel in accum[y][x])
            if a <= 1e-6:
                out.append((0, 0, 0, 0))
            else:
                out.append(
                    (
                        int(round(clamp(r / a) * 255)),
                        int(round(clamp(g / a) * 255)),
                        int(round(clamp(b / a) * 255)),
                        int(round(clamp(a) * 255)),
                    )
                )
    return out


# --------------------------------------------------------------------------
# Encoders
# --------------------------------------------------------------------------


def encode_png(size: int, pixels: list[tuple[int, int, int, int]]) -> bytes:
    raw = bytearray()
    for y in range(size):
        raw.append(0)  # filter type: None
        for r, g, b, a in pixels[y * size : (y + 1) * size]:
            raw += bytes((r, g, b, a))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def encode_dib(size: int, pixels: list[tuple[int, int, int, int]]) -> bytes:
    """32-bit BGRA bottom-up bitmap + 1-bit AND mask, as stored in .ico."""
    header = struct.pack(
        "<IiiHHIIiiII",
        40,  # biSize
        size,
        size * 2,  # XOR + AND masks
        1,  # biPlanes
        32,  # biBitCount
        0,  # BI_RGB
        size * size * 4,
        0,
        0,
        0,
        0,
    )
    xor = bytearray()
    for y in range(size - 1, -1, -1):
        for r, g, b, a in pixels[y * size : (y + 1) * size]:
            xor += bytes((b, g, r, a))
    mask_stride = ((size + 31) // 32) * 4
    mask = bytearray()
    for y in range(size - 1, -1, -1):
        row = bytearray(mask_stride)
        for x in range(size):
            if pixels[y * size + x][3] == 0:
                row[x // 8] |= 0x80 >> (x % 8)
        mask += row
    return header + bytes(xor) + bytes(mask)


def encode_ico(images: list[tuple[int, list[tuple[int, int, int, int]]]]) -> bytes:
    entries = []
    payload = bytearray()
    offset = 6 + 16 * len(images)
    for size, pixels in images:
        data = (
            encode_png(size, pixels) if size >= 256 else encode_dib(size, pixels)
        )
        entries.append((size, len(data), offset))
        payload += data
        offset += len(data)
    out = bytearray(struct.pack("<HHH", 0, 1, len(entries)))
    for size, length, start in entries:
        dim = 0 if size >= 256 else size
        out += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, length, start)
    return bytes(out) + bytes(payload)


# --------------------------------------------------------------------------
# Output
# --------------------------------------------------------------------------

ICON_SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)

# Anchor icons a little inside the canvas and add breathing room for the
# contact sheet preview.
PREVIEW_SIZES = (256, 128, 64, 48, 32, 24, 20, 16)


def write_preview(directory: str, rendered: dict[int, list[tuple[int, int, int, int]]]) -> None:
    """Write a two-row contact sheet: 1:1 icons on a light and a dark card."""
    os.makedirs(directory, exist_ok=True)
    cell = 288
    row_height = cell + 24
    width = cell * len(PREVIEW_SIZES)
    height = row_height * 2
    # Start from a light card and a dark card, then alpha-composite each icon.
    cards = ((246, 246, 247), (24, 24, 27))
    canvas = [
        [(*cards[y // row_height], 255) for _ in range(width)] for y in range(height)
    ]

    for row, _card in enumerate(cards):
        top = row * row_height
        for column, size in enumerate(PREVIEW_SIZES):
            pixels = rendered[size]
            left = column * cell + (cell - size) // 2
            upper = top + (cell - size) // 2
            for y in range(size):
                for x in range(size):
                    r, g, b, a = pixels[y * size + x]
                    if a == 0:
                        continue
                    dst = canvas[upper + y][left + x]
                    t = a / 255.0
                    canvas[upper + y][left + x] = (
                        int(r * t + dst[0] * (1 - t)),
                        int(g * t + dst[1] * (1 - t)),
                        int(b * t + dst[2] * (1 - t)),
                        255,
                    )

    raw = bytearray()
    for y in range(height):
        raw.append(0)
        for r, g, b, _a in canvas[y]:
            raw += bytes((r, g, b))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + chunk(b"IEND", b"")
    )
    path = os.path.join(directory, "icon_preview.png")
    with open(path, "wb") as handle:
        handle.write(png)
    print("preview:", path)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--preview", metavar="DIR", help="also write an icon contact sheet")
    parser.add_argument(
        "--root",
        default=os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."),
        help="repository root (default: parent of tools/)",
    )
    args = parser.parse_args()
    root = os.path.abspath(args.root)

    rendered = {size: render(size) for size in ICON_SIZES}

    assets = os.path.join(root, "crates", "cbor-diagnoser", "assets")
    docs = os.path.join(root, "docs")
    os.makedirs(assets, exist_ok=True)
    os.makedirs(docs, exist_ok=True)

    ico_path = os.path.join(assets, "icon.ico")
    with open(ico_path, "wb") as handle:
        handle.write(encode_ico([(size, rendered[size]) for size in ICON_SIZES]))
    print("wrote", ico_path, os.path.getsize(ico_path), "bytes")

    png = encode_png(256, rendered[256])
    for path in (os.path.join(assets, "icon.png"), os.path.join(docs, "icon.png")):
        with open(path, "wb") as handle:
            handle.write(png)
        print("wrote", path, len(png), "bytes")

    if args.preview:
        write_preview(args.preview, rendered)


if __name__ == "__main__":
    main()

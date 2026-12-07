"""Generate the application .ico: a green tile with a battery glyph.

Writes a multi-size ICO - 16/32/48/64 as BMP plus 256 as PNG - so Windows can
pick the right size for the taskbar, desktop, Explorer list view and the
large-icon view. Rendering is supersampled, which is what keeps the rounded
corners smooth instead of stair-stepped.

Usage:
    python tools/make_ico.py atk-battery.ico            # write the icon
    python tools/make_ico.py --preview preview.bmp      # render a sheet
"""

import math
import struct
import sys
import zlib

GREEN = (29, 158, 117)  # same accent as the tray ring
WHITE = (255, 255, 255)

# Geometry in normalised units, so every size shares one layout.
BG_RADIUS = 0.22
BODY_HW, BODY_HH = 0.29, 0.19
BODY_CX, BODY_CY = 0.481, 0.5
BODY_RADIUS = 0.06
CAP_W, CAP_HH = 0.055, 0.085
CAP_CX = BODY_CX + BODY_HW + CAP_W / 2 - 0.012
CHARGE = 0.68


def sd_rrect(u, v, cx, cy, hw, hh, r):
    """Signed distance to a rounded rectangle, negative inside."""
    dx = abs(u - cx) - hw + r
    dy = abs(v - cy) - hh + r
    return math.hypot(max(dx, 0.0), max(dy, 0.0)) + min(max(dx, dy), 0.0) - r


def shade(u, v, size):
    """Colour of one sample point, or None for transparent."""
    if sd_rrect(u, v, 0.5, 0.5, 0.5, 0.5, BG_RADIUS) > 0:
        return None

    # Keep the outline at least ~1.6 px wide so it survives at 16 px.
    stroke = max(0.045, 1.6 / size)

    cap = sd_rrect(u, v, CAP_CX, BODY_CY, CAP_W / 2, CAP_HH, 0.02)
    if cap <= 0:
        return (*WHITE, 255)

    body = sd_rrect(u, v, BODY_CX, BODY_CY, BODY_HW, BODY_HH, BODY_RADIUS)
    if body <= 0:
        if body > -stroke:
            return (*WHITE, 255)
        left = BODY_CX - BODY_HW + stroke
        span = 2 * BODY_HW - 2 * stroke
        charged = (u - left) / span <= CHARGE
        return (*WHITE, 255) if charged else (*WHITE, 96)

    return (*GREEN, 255)


def render(size, ss=4):
    """Supersample, then average per pixel with alpha weighting."""
    acc = [[0, 0, 0, 0] for _ in range(size * size)]
    n = size * ss
    for sy in range(n):
        v = (sy + 0.5) / n
        row = (sy // ss) * size
        for sx in range(n):
            c = shade((sx + 0.5) / n, v, size)
            if c is None:
                continue
            i = row + (sx // ss)
            acc[i][0] += c[0] * c[3]
            acc[i][1] += c[1] * c[3]
            acc[i][2] += c[2] * c[3]
            acc[i][3] += c[3]

    flat = []
    for r, g, b, a in acc:
        if a == 0:
            flat.append((0, 0, 0, 0))
        else:
            flat.append((r // a, g // a, b // a, a // (ss * ss)))
    return [flat[y * size:(y + 1) * size] for y in range(size)]


def encode_bmp(px, size):
    rows = []
    for y in reversed(range(size)):  # ICO bitmaps are bottom-up
        row = bytearray()
        for x in range(size):
            r, g, b, a = px[y][x]
            row += bytes((b, g, r, a))
        rows.append(bytes(row))
    xor = b"".join(rows)
    mask_stride = ((size + 31) // 32) * 4
    and_mask = b"\x00" * (mask_stride * size)  # alpha channel decides
    header = struct.pack(
        "<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, len(xor), 0, 0, 0, 0
    )
    return header + xor + and_mask


def encode_png(px, size):
    raw = bytearray()
    for y in range(size):
        raw.append(0)  # filter: none
        for x in range(size):
            r, g, b, a = px[y][x]
            raw += bytes((r, g, b, a))

    def chunk(tag, data):
        body = tag + data
        return struct.pack(">I", len(data)) + body + struct.pack(
            ">I", zlib.crc32(body) & 0xFFFFFFFF
        )

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def build_ico(sizes=(16, 32, 48, 64, 256)):
    images = []
    for s in sizes:
        px = render(s)
        images.append((s, encode_png(px, s) if s >= 256 else encode_bmp(px, s)))

    icondir = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries, blobs = b"", b""
    for s, data in images:
        dim = 0 if s >= 256 else s  # 0 means 256 in the directory entry
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        blobs += data
        offset += len(data)
    return icondir + entries + blobs


def write_bmp(path, canvas):
    h, w = len(canvas), len(canvas[0])
    data = bytearray()
    for y in reversed(range(h)):
        for x in range(w):
            r, g, b, _ = canvas[y][x]
            data += bytes((b, g, r, 255))
    with open(path, "wb") as f:
        f.write(b"BM")
        f.write((14 + 40 + len(data)).to_bytes(4, "little"))
        f.write(b"\x00" * 4)
        f.write((54).to_bytes(4, "little"))
        f.write((40).to_bytes(4, "little"))
        f.write(w.to_bytes(4, "little", signed=True))
        f.write((-h).to_bytes(4, "little", signed=True))
        f.write((1).to_bytes(2, "little"))
        f.write((32).to_bytes(2, "little"))
        f.write((0).to_bytes(4, "little"))
        f.write(len(data).to_bytes(4, "little"))
        f.write((2835).to_bytes(4, "little"))
        f.write((2835).to_bytes(4, "little"))
        f.write((0).to_bytes(4, "little"))
        f.write((0).to_bytes(4, "little"))
        f.write(data)


def preview(path, sizes=(16, 32, 48, 64, 256), scale=3, pad=12):
    w = sum(s * scale for s in sizes) + pad * (len(sizes) + 1)
    h = max(sizes) * scale + pad * 2
    canvas = [[(246, 246, 246, 255)] * w for _ in range(h)]
    x0 = pad
    for s in sizes:
        px = render(s)
        top = h - pad - s * scale
        for y in range(s):
            for x in range(s):
                r, g, b, a = px[y][x]
                if a == 0:
                    continue
                al = a / 255.0
                for dy in range(scale):
                    for dx in range(scale):
                        cy, cx = top + y * scale + dy, x0 + x * scale + dx
                        bg = canvas[cy][cx]
                        canvas[cy][cx] = (
                            int(r * al + bg[0] * (1 - al)),
                            int(g * al + bg[1] * (1 - al)),
                            int(b * al + bg[2] * (1 - al)),
                            255,
                        )
        x0 += s * scale + pad
    write_bmp(path, canvas)
    return w, h


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "--preview":
        print(preview(sys.argv[2]))
    else:
        out = sys.argv[1] if len(sys.argv) > 1 else "atk-battery.ico"
        data = build_ico()
        with open(out, "wb") as f:
            f.write(data)
        print(f"{out} {len(data)} bytes, sizes 16/32/48/64/256")

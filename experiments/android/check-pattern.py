#!/usr/bin/python3 -I
"""Check a screenshot of transom-probe's synthetic framebuffer for 1:1 pixels.

    check-pattern.py SCREENSHOT.png [--expect WxH]

The probe paints B = x & 255, G = y & 255, R = (x >> 8 & 7) << 5 | (y >> 8 & 7) << 2
| (x >> 11 & 1) << 1 | (x ^ y) & 1. Every screen pixel that decodes to a framebuffer pixel gives an
offset (screen - framebuffer); if the framebuffer reached the screen 1:1, one offset
covers the whole view and every pixel in that rectangle matches exactly.
Prints the offset, the matched rectangle and the share of exact pixels in it.
No third-party modules: a small PNG decoder for 8-bit RGB/RGBA, non-interlaced.
"""
import collections
import struct
import sys
import zlib


def read_png(path):
    data = open(path, "rb").read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos, idat, w = 8, b"", None
    while pos < len(data):
        n, kind = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        if kind == b"IHDR":
            w, h, depth, ctype, _, _, interlace = struct.unpack(">IIBBBBB", body)
            assert depth == 8 and ctype in (2, 6) and interlace == 0, (depth, ctype, interlace)
            bpp = 4 if ctype == 6 else 3
        elif kind == b"IDAT":
            idat += body
        pos += 12 + n
    raw = zlib.decompress(idat)
    stride = w * bpp
    rows, prev = [], bytearray(stride)
    for y in range(h):
        f = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b = prev[i]
            c = prev[i - bpp] if i >= bpp else 0
            if f == 1:
                line[i] = (line[i] + a) & 255
            elif f == 2:
                line[i] = (line[i] + b) & 255
            elif f == 3:
                line[i] = (line[i] + ((a + b) >> 1)) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                line[i] = (line[i] + pr) & 255
        rows.append(bytes(line))
        prev = line
    return w, h, bpp, rows


def decode(r, g, b):
    x = ((r >> 1) & 1) << 11 | ((r >> 5) & 7) << 8 | b
    y = ((r >> 2) & 7) << 8 | g
    return (x, y) if (r & 1) == ((x ^ y) & 1) else None


def main():
    path = sys.argv[1]
    w, h, bpp, rows = read_png(path)
    offsets = collections.Counter()
    for sy in range(0, h, 7):
        row = rows[sy]
        for sx in range(0, w, 7):
            r, g, b = row[sx * bpp], row[sx * bpp + 1], row[sx * bpp + 2]
            d = decode(r, g, b)
            if d:
                offsets[(sx - d[0], sy - d[1])] += 1
    if not offsets:
        print("no pattern pixels found")
        return 1
    (ox, oy), votes = offsets.most_common(1)[0]
    # The rectangle the dominant offset explains: scan from its centre outwards.
    xs, ys = set(), set()
    exact = total = 0
    for sy in range(max(oy, 0), h):
        row = rows[sy]
        for sx in range(max(ox, 0), w):
            r, g, b = row[sx * bpp], row[sx * bpp + 1], row[sx * bpp + 2]
            d = decode(r, g, b)
            if d == (sx - ox, sy - oy):
                xs.add(sx)
                ys.add(sy)
    x0, x1, y0, y1 = min(xs), max(xs), min(ys), max(ys)
    for sy in range(y0, y1 + 1):
        row = rows[sy]
        for sx in range(x0, x1 + 1):
            total += 1
            r, g, b = row[sx * bpp], row[sx * bpp + 1], row[sx * bpp + 2]
            if decode(r, g, b) == (sx - ox, sy - oy):
                exact += 1
    print(f"screenshot {w}x{h}; framebuffer origin on screen at ({ox},{oy}) "
          f"({votes} of {sum(offsets.values())} sampled pattern pixels agree)")
    print(f"pattern covers x {x0}..{x1}, y {y0}..{y1} = {x1 - x0 + 1}x{y1 - y0 + 1} px, "
          f"framebuffer pixels {x0 - ox}..{x1 - ox} x {y0 - oy}..{y1 - oy}")
    print(f"exact pixels: {exact} of {total} ({100.0 * exact / total:.4f}%)")
    return 0 if exact == total else 2


if __name__ == "__main__":
    sys.exit(main())

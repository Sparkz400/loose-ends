#!/usr/bin/env python3
"""Draws the loose-ends icon: a loosely tied thread whose two ends hang free, on a rounded square.

    python assets/make_icon.py   ->  assets/icon.png (256 px) and assets/icon.ico (16 to 256 px)

Needs Pillow. Every size is drawn on its own so small sizes get thicker strokes and no fraying.
"""
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

HERE = Path(__file__).resolve().parent
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
CANVAS = 1024  # drawn this big, then scaled down

TOP, BOTTOM = (52, 69, 107), (24, 32, 56)  # background gradient
EDGE, THREAD, SHINE = (150, 82, 12), (247, 166, 48), (255, 222, 150)

# Centre line of the thread, unit square, y down: from the end hanging bottom-left, round the loop,
# back across itself and out to the end curling up on the right.
LINE = [
    (0.20, 0.80),
    (0.26, 0.67),
    (0.37, 0.62),
    (0.50, 0.57),
    (0.62, 0.45),
    (0.63, 0.29),
    (0.50, 0.20),
    (0.37, 0.28),
    (0.38, 0.43),
    (0.50, 0.57),
    (0.60, 0.68),
    (0.72, 0.74),
    (0.82, 0.67),
]
OVER = (8, 10)  # control points around the second crossing, which is drawn on top with a gap around it


def spline(pts, steps=60):
    """Catmull-Rom curve through pts, as a list of (x, y)."""
    pts = [pts[0], *pts, pts[-1]]
    out = []
    for i in range(1, len(pts) - 2):
        p0, p1, p2, p3 = pts[i - 1 : i + 3]
        for s in range(steps):
            t = s / steps
            out.append(
                tuple(
                    0.5 * (2 * b + (c - a) * t + (2 * a - 5 * b + 4 * c - d) * t * t + (3 * b - a - 3 * c + d) * t**3)
                    for a, b, c, d in zip(p0, p1, p2, p3)
                )
            )
    out.append(pts[-2])
    return out


def stroke(mask, pts, width):
    """Draws a round-capped line through pts (unit coordinates) into an L-mode mask."""
    d = ImageDraw.Draw(mask)
    r = width * CANVAS / 2
    # Stamped discs a pixel or two apart; PIL's wide polylines notch at every joint.
    for (x0, y0), (x1, y1) in zip(pts, pts[1:] or pts):
        n = max(1, int(abs(x1 - x0) * CANVAS + abs(y1 - y0) * CANVAS))
        for k in range(n + 1):
            x, y = (x0 + (x1 - x0) * k / n) * CANVAS, (y0 + (y1 - y0) * k / n) * CANVAS
            d.ellipse((x - r, y - r, x + r, y + r), fill=255)


def fibres(end, before, width):
    """Five thin fibres fanning out of a thread end, so it reads as frayed."""
    (ex, ey), (bx, by) = end, before
    dx, dy = ex - bx, ey - by
    n = (dx * dx + dy * dy) ** 0.5
    dx, dy = dx / n, dy / n
    nx, ny = -dy, dx
    out = []
    for k in (-2, -1, 0, 1, 2):
        sx, sy = ex + nx * k * 0.1 * width - dx * 0.2 * width, ey + ny * k * 0.1 * width - dy * 0.2 * width
        fx, fy = dx + nx * k * 0.25, dy + ny * k * 0.25  # fanned by about 14 degrees per fibre
        length = width * (0.75 if k % 2 else 0.6)
        out.append([(sx, sy), (sx + fx * length, sy + fy * length)])
    return out


def thread(strokes, width, detail):
    """Shaded thread: dark edge, warm body, a light streak. strokes are (points, width) pairs."""
    outer, inner, shine = (Image.new("L", (CANVAS, CANVAS)) for _ in range(3))
    for pts, w in strokes:
        stroke(outer, pts, w)
        main = detail and w == width  # fibres are too thin for an edge
        stroke(inner, pts, w - width * 0.22 if main else w)
        if main:
            stroke(shine, [(x - width * 0.12, y - width * 0.12) for x, y in pts], width * 0.2)
    layer = Image.new("RGBA", (CANVAS, CANVAS), EDGE + (0,))
    layer.putalpha(outer)
    layer.paste(THREAD, mask=inner)
    layer.paste(SHINE, mask=ImageChops.multiply(shine, inner))
    return layer


def background(size):
    margin = 0 if size <= 32 else 0.03  # small sizes need every pixel
    grad = Image.linear_gradient("L").resize((CANVAS, CANVAS))
    img = Image.composite(Image.new("RGBA", (CANVAS, CANVAS), BOTTOM), Image.new("RGBA", (CANVAS, CANVAS), TOP), grad)
    mask = Image.new("L", (CANVAS, CANVAS))
    lo, hi = margin * CANVAS, (1 - margin) * CANVAS - 1
    ImageDraw.Draw(mask).rounded_rectangle((lo, lo, hi, hi), radius=0.22 * CANVAS, fill=255)
    img.putalpha(mask)
    return img


def icon(size):
    detail = size >= 48  # fibres and shading only where there are pixels for them
    width = max(0.12, 2.3 / size)  # at least ~2 px of thread at 16 and 24 px
    line = spline(LINE)
    steps = (len(line) - 1) // (len(LINE) - 1)
    a, b = OVER[0] * steps, OVER[1] * steps
    ends = []
    if detail:
        ends = [(f, width * 0.13) for f in fibres(line[0], line[3], width) + fibres(line[-1], line[-4], width)]

    gap = Image.new("L", (CANVAS, CANVAS))
    stroke(gap, line[a + steps // 3 : b - steps // 3], width + max(0.06, 1.2 / size))
    under = thread([(line, width), *ends], width, detail)
    under.putalpha(ImageChops.subtract(under.getchannel("A"), gap))
    # Longer than the gap so its round caps fall outside it, then cut to the gap: no seams.
    over = thread([(line[a - steps : b + steps + 1], width)], width, detail)
    over.putalpha(ImageChops.multiply(over.getchannel("A"), gap))

    img = background(size)
    img.alpha_composite(under)
    img.alpha_composite(over)
    return img.resize((size, size), Image.LANCZOS)


def main():
    frames = [icon(s) for s in ICO_SIZES]
    big = frames[-1]
    big.save(HERE / "icon.png", optimize=True)
    big.save(HERE / "icon.ico", sizes=[(s, s) for s in ICO_SIZES], append_images=frames[:-1])

    with Image.open(HERE / "icon.png") as png:
        assert png.size == (256, 256) and png.mode == "RGBA", (png.size, png.mode)
    with Image.open(HERE / "icon.ico") as ico:
        assert sorted(ico.info["sizes"]) == [(s, s) for s in ICO_SIZES], ico.info["sizes"]


if __name__ == "__main__":
    main()

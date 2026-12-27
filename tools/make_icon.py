"""Regenerates assets/icon.ico (needs Pillow)."""
import math, pathlib
from PIL import Image, ImageDraw
S = 1024
img = Image.new("RGBA", (S, S))
px = Image.new("RGB", (S, S))
p = px.load()
for y in range(S):
    for x in range(S):
        t = (x + y) / (2 * S)
        p[x, y] = (int(124 + 20 * t), int(92 + 110 * t), 255)
mask = Image.new("L", (S, S))
d = ImageDraw.Draw(mask)
d.ellipse((32, 32, S - 32, S - 32), fill=255)
# six aperture blade cuts around a hexagonal opening
R, r = S / 2 - 20, S * 0.2
pts = [(S/2 + r*math.cos(math.radians(60*i)), S/2 + r*math.sin(math.radians(60*i))) for i in range(6)]
d.polygon(pts, fill=0)
for i in range(6):
    (x0, y0), (x1, y1) = pts[i], pts[(i + 1) % 6]
    n = math.hypot(x1 - x0, y1 - y0)
    d.line((x0, y0, x1 + (x1-x0)/n*R, y1 + (y1-y0)/n*R), fill=0, width=30)
img.paste(px, (0, 0), mask)
out = pathlib.Path(__file__).parent.parent / "assets" / "icon.ico"
img.save(out, sizes=[(s, s) for s in (16, 24, 32, 48, 64, 128, 256)])

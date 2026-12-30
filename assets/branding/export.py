"""Regenerate every Rustmote logo asset from the geometry below.

Usage (from anywhere):  pip install pillow fonttools resvg-py && python assets/branding/export.py
"""

import io
import math
import struct
import xml.etree.ElementTree as ET
from pathlib import Path

import resvg_py
from fontTools.misc.transform import Transform
from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.svgLib.path import parse_path
from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFont

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
RES = ROOT / "android/app/src/main/res"
FONT = ROOT / "crates/rustmote-ui-nsh/assets/fonts/Geist-SemiBold.ttf"

STAGE, TILE, INK, MUTE, COMMIT = "#101114", "#1C1C1E", "#F5F5F6", "#9B9BA1", "#32C879"
# Top-to-bottom tone of each surface at 64px and up. Smaller sizes stay flat.
TILE_TONE, PHONE_TONE, STAND_TONE = ("#2B2B2E", STAGE), ("#FFFFFF", "#DADADF"), (COMMIT, "#28A864")
HALO = "#1B1B1E"  # quiet ring that lifts the phone off the tile

TITLE = "Rustmote"
DESC = "A phone lying in landscape with two eyes on its screen, propped at a tilt on a desktop monitor stand."

# `grid` is the canvas the numbers are measured on.
#   phone: x, y, width, height, corner radius    tilt: degrees about the phone's centre
#   eyes:  x of each, then shared y, width, height (cut out of the phone)
#   neck:  gap below the phone, width, width where it meets the foot
#   foot:  y, width, height
MASTER = dict(grid=512, phone=(56, 98, 400, 220, 64), tilt=-8, eyes=(200, 278, 166, 34, 80),
              neck=(16, 76, 140), foot=(376, 228, 46))
# Too few pixels for a clean slope: level, with every edge on a whole pixel.
HINTED = {
    16: dict(grid=16, phone=(1, 2, 14, 8, 2.5), tilt=0, eyes=(5, 9, 4, 2, 4), neck=(1, 4, 4), foot=(12, 8, 2)),
    24: dict(grid=24, phone=(2, 3, 20, 12, 4), tilt=0, eyes=(8, 14, 6, 2, 5), neck=(1, 4, 6), foot=(18, 12, 3)),
}
PNG_SIZES = (16, 24, 32, 48, 64, 128, 256, 512, 1024)
ICO_SIZES = (16, 24, 32, 48, 64, 128, 256)
DENSITIES = {"mdpi": 48, "hdpi": 72, "xhdpi": 96, "xxhdpi": 144, "xxxhdpi": 192}


# --- geometry -> path data ---------------------------------------------------

def num(value):
    return f"{value:.3f}".rstrip("0").rstrip(".")


def path(*tokens):
    return " ".join(t if isinstance(t, str) else num(t) for t in tokens)


def turned(x, y, pivot, degrees):
    a = math.radians(degrees)
    x, y = x - pivot[0], y - pivot[1]
    return (pivot[0] + x * math.cos(a) - y * math.sin(a),
            pivot[1] + x * math.sin(a) + y * math.cos(a))


class Place:
    """Maps grid coordinates to output: optional turn about a pivot, then scale and offset."""

    def __init__(self, scale=1.0, dx=0.0, dy=0.0, pivot=(0, 0), degrees=0):
        self.scale, self.offset, self.pivot, self.degrees = scale, (dx, dy), pivot, degrees

    def __call__(self, x, y):
        x, y = turned(x, y, self.pivot, self.degrees)
        return x * self.scale + self.offset[0], y * self.scale + self.offset[1]


def round_rect(x, y, w, h, r, place):
    radius, x1, y1 = place.scale * r, x + w, y + h
    sides = (((x + r, y), (x1 - r, y)), ((x1, y + r), (x1, y1 - r)),
             ((x1 - r, y1), (x + r, y1)), ((x, y1 - r), (x, y + r)))
    out = ["M", *place(*sides[0][0])]
    for i, (_, end) in enumerate(sides):
        out += ["L", *place(*end), "A", radius, radius, "0 0 1", *place(*sides[(i + 1) % 4][0])]
    return path(*out, "Z")


def phone_centre(spec):
    x, y, w, h, _ = spec["phone"]
    return x + w / 2, y + h / 2


def glyph(spec, k=1.0, dx=0.0, dy=0.0):
    """Return (phone, stand) path data, scaled by k then offset. The phone is even-odd."""
    cx, cy = phone_centre(spec)
    level, tilted = Place(k, dx, dy), Place(k, dx, dy, (cx, cy), spec["tilt"])
    left_eye, right_eye, ey, ew, eh = spec["eyes"]
    phone = " ".join([round_rect(*spec["phone"], tilted)]
                     + [round_rect(ex, ey, ew, eh, ew / 2, tilted) for ex in (left_eye, right_eye)])

    mid, (gap, top, flare), (fy, fw, fh) = spec["grid"] / 2, spec["neck"], spec["foot"]
    slope = math.radians(spec["tilt"])

    def under(x):  # the neck's top edge runs parallel to the underside of the phone
        return cy + (spec["phone"][3] / 2 + gap) / math.cos(slope) + (x - cx) * math.tan(slope)

    a, b, r = mid - top / 2, mid + top / 2, fh / 2
    out = (flare - top) / 2
    ease = out * 0.44
    stand = path("M", *level(a, under(a)), "L", *level(b, under(b)),
                 "C", *level(b, fy - ease), *level(b + out / 4, fy), *level(b + out, fy),
                 "L", *level(mid + fw / 2 - r, fy), "A", r * k, r * k, "0 0 1", *level(mid + fw / 2 - r, fy + fh),
                 "L", *level(mid - fw / 2 + r, fy + fh), "A", r * k, r * k, "0 0 1", *level(mid - fw / 2 + r, fy),
                 "L", *level(a - out, fy),
                 "C", *level(a - out / 4, fy), *level(a, fy - ease), *level(a, under(a)), "Z")
    return phone, stand


def halo(spec):
    x, y, w, h, r = spec["phone"]
    g = spec["neck"][0]
    return round_rect(x - g, y - g, w + 2 * g, h + 2 * g, r + g, Place(1, 0, 0, phone_centre(spec), spec["tilt"]))


def centred(spec, size, radius):
    """Scale the glyph so its farthest point sits `radius` from the canvas centre."""
    x, y, w, h, r = spec["phone"]
    fy, fw, fh = spec["foot"]
    corners = [(*turned(px, py, phone_centre(spec), spec["tilt"]), r)
               for px in (x + r, x + w - r) for py in (y + r, y + h - r)]
    corners += [(spec["grid"] / 2 + side * (fw - fh) / 2, fy + fh / 2, fh / 2) for side in (-1, 1)]
    cx = spec["grid"] / 2
    cy = (min(py - pr for _, py, pr in corners) + fy + fh) / 2
    k = radius / max(math.hypot(px - cx, py - cy) + pr for px, py, pr in corners)
    return glyph(spec, k, size / 2 - cx * k, size / 2 - cy * k)


# --- SVG ---------------------------------------------------------------------

def svg(body, w, h=None, attrs="", described=True):
    h = h or w
    head = f"\n  <title>{TITLE}</title>\n  <desc>{DESC}</desc>" if described else ""
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {num(w)} {num(h)}"{attrs}>'
            f"{head}\n{body}\n</svg>\n")


def gradient(name, tone):
    return (f'<linearGradient id="{name}" x1="0" y1="0" x2="0" y2="1">'
            f'<stop stop-color="{tone[0]}"/><stop offset="1" stop-color="{tone[1]}"/></linearGradient>')


TONES = ("  <defs>" + gradient("tile", TILE_TONE) + gradient("phone", PHONE_TONE) + gradient("stand", STAND_TONE)
         + '<linearGradient id="edge" x1="0" y1="0" x2="0" y2="1">'
           '<stop stop-color="#FFFFFF" stop-opacity="0.24"/>'
           '<stop offset="1" stop-color="#FFFFFF" stop-opacity="0.12"/></linearGradient></defs>\n')


def glyph_svg(paths, phone=INK, stand=COMMIT):
    return (f'  <path fill="{stand}" d="{paths[1]}"/>\n'
            f'  <path fill="{phone}" fill-rule="evenodd" d="{paths[0]}"/>')


def squircle(size, inset=0):
    a, m, b = inset, size / 2, size - inset
    h = (m - a) * 0.988  # handle length that matches a superellipse of exponent 5
    return path("M", m, a, "C", m + h, a, b, m - h, b, m, "C", b, m + h, m + h, b, m, b,
                "C", m - h, b, a, m + h, a, m, "C", a, m - h, m - h, a, m, a, "Z")


def tile_svg(spec=MASTER, toned=True, hairline=True):
    g = spec["grid"]
    if not toned:
        return f'  <path fill="{TILE}" d="{squircle(g)}"/>\n' + glyph_svg(glyph(spec))
    body = TONES + f'  <path fill="url(#tile)" d="{squircle(g)}"/>\n'
    if hairline:
        body += f'  <path fill="none" stroke="url(#edge)" stroke-width="6" d="{squircle(g, 3)}"/>\n'
    body += f'  <path fill="{HALO}" d="{halo(spec)}"/>\n'
    return body + glyph_svg(glyph(spec), "url(#phone)", "url(#stand)")


def render(markup, w, h=None):
    data = resvg_py.svg_to_bytes(svg_string=markup, width=w, height=h or w)
    return Image.open(io.BytesIO(bytes(data))).convert("RGBA")


def mark(size):
    spec = HINTED.get(size, MASTER)
    return render(svg(tile_svg(spec, toned=size >= 64, hairline=size >= 128), spec["grid"]), size)


def wordmark(text, em, x, cap_centre):
    """Outline `text` in Geist SemiBold; returns (path data, right edge)."""
    font = TTFont(FONT)
    glyphs, cmap, units = font.getGlyphSet(), font.getBestCmap(), font["head"].unitsPerEm
    k = em / units
    baseline = cap_centre + font["OS/2"].sCapHeight * k / 2
    pen = SVGPathPen(glyphs, ntos=num)
    for char in text:
        name = cmap[ord(char)]
        glyphs[name].draw(TransformPen(pen, Transform(k, 0, 0, -k, x, baseline)))
        x += glyphs[name].width * k - 0.025 * em
    return pen.getCommands(), x


def lockup(ink):
    text, right = wordmark(TITLE, 336, 512 + 104, 256)
    width = math.ceil(right)
    return svg(tile_svg() + f'\n  <path fill="{ink}" d="{text}"/>', width, 512), width


# --- containers --------------------------------------------------------------

def write_ico(target, images):
    """BMP frames up to 128px (widest compatibility), PNG for 256px."""
    header, blobs = struct.pack("<HHH", 0, 1, len(images)), []
    offset = 6 + 16 * len(images)
    for image in images:
        n = image.width
        if n >= 256:
            buffer = io.BytesIO()
            image.save(buffer, "PNG", optimize=True)
            blob = buffer.getvalue()
        else:
            row = (n + 31) // 32 * 4
            alpha = image.getchannel("A").transpose(Image.Transpose.FLIP_TOP_BOTTOM)
            mask = bytearray(row * n)
            for i, a in enumerate(alpha.tobytes()):
                if a == 0:
                    mask[i // n * row + i % n // 8] |= 0x80 >> (i % n % 8)
            pixels = image.transpose(Image.Transpose.FLIP_TOP_BOTTOM).tobytes("raw", "BGRA")
            blob = struct.pack("<IiiHHIIiiII", 40, n, 2 * n, 1, 32, 0, len(pixels) + len(mask),
                               0, 0, 0, 0) + pixels + bytes(mask)
        header += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
        blobs.append(blob)
    target.write_bytes(header + b"".join(blobs))


def write(target, text):
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8", newline="\n")


def vector_path(data, fill, even_odd=False):
    rule = '\n        android:fillType="evenOdd"' if even_odd else ""
    if isinstance(fill, str):
        return f'    <path\n        android:fillColor="{fill}"{rule}\n        android:pathData="{data}" />'
    pen = BoundsPen(None)
    parse_path(data, pen)
    _, top, _, bottom = pen.bounds
    return f"""    <path{rule}
        android:pathData="{data}">
        <aapt:attr name="android:fillColor">
            <gradient
                android:endColor="{fill[1]}"
                android:endX="54"
                android:endY="{num(bottom)}"
                android:startColor="{fill[0]}"
                android:startX="54"
                android:startY="{num(top)}"
                android:type="linear" />
        </aapt:attr>
    </path>"""


def vector_drawable(paths, phone, stand):
    aapt = "" if isinstance(phone, str) else '\n    xmlns:aapt="http://schemas.android.com/aapt"'
    return f"""<?xml version="1.0" encoding="utf-8"?>
<!-- Generated by assets/branding/export.py -->
<vector xmlns:android="http://schemas.android.com/apk/res/android"{aapt}
    android:width="108dp"
    android:height="108dp"
    android:viewportWidth="108"
    android:viewportHeight="108">
{vector_path(paths[1], stand)}
{vector_path(paths[0], phone, even_odd=True)}
</vector>
"""


ADAPTIVE = """<?xml version="1.0" encoding="utf-8"?>
<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">
    <background android:drawable="@color/ic_launcher_background" />
    <foreground android:drawable="@drawable/ic_launcher_foreground" />
    <monochrome android:drawable="@drawable/ic_launcher_monochrome" />
</adaptive-icon>
"""


def export_android():
    paths = centred(MASTER, 108, 31)  # safe zone is a 33dp radius
    write(RES / "drawable/ic_launcher_foreground.xml", vector_drawable(paths, PHONE_TONE, STAND_TONE))
    write(RES / "drawable/ic_launcher_monochrome.xml", vector_drawable(paths, "#FFFFFF", "#FFFFFF"))
    for name in ("ic_launcher", "ic_launcher_round"):
        write(RES / f"mipmap-anydpi-v26/{name}.xml", ADAPTIVE)
    glyph_only = glyph_svg(centred(MASTER, 512, 206), "url(#phone)", "url(#stand)")
    shapes = {
        "ic_launcher": f'<path fill="{STAGE}" d="{squircle(512, 21)}"/>',
        "ic_launcher_round": f'<circle cx="256" cy="256" r="245" fill="{STAGE}"/>',
    }
    for density, size in DENSITIES.items():
        folder = RES / f"mipmap-{density}"
        folder.mkdir(exist_ok=True)
        for name, shape in shapes.items():
            render(svg(TONES + shape + glyph_only, 512), size).save(folder / f"{name}.png", optimize=True)


# --- preview -----------------------------------------------------------------

def drawable_svg(name, tint=None):
    """Read a shipped VectorDrawable back so the preview shows the real file."""
    a = "{http://schemas.android.com/apk/res/android}"
    out = ""
    for i, node in enumerate(ET.parse(RES / f"drawable/{name}.xml").getroot().iter("path")):
        rule = "evenodd" if node.get(a + "fillType") == "evenOdd" else "nonzero"
        fill, ramp = tint or node.get(a + "fillColor"), node.find(".//gradient")
        if ramp is not None:
            ends = " ".join(f'{k}="{ramp.get(a + v)}"' for k, v in
                            (("x1", "startX"), ("y1", "startY"), ("x2", "endX"), ("y2", "endY")))
            out += (f'<linearGradient id="g{i}" gradientUnits="userSpaceOnUse" {ends}>'
                    f'<stop stop-color="{ramp.get(a + "startColor")}"/>'
                    f'<stop offset="1" stop-color="{ramp.get(a + "endColor")}"/></linearGradient>')
            fill = f"url(#g{i})"
        out += f'<path fill="{fill}" fill-rule="{rule}" d="{node.get(a + "pathData")}"/>'
    return out


def export_preview(marks):
    W, H = 1600, 1410
    sheet = Image.new("RGB", (W, H), STAGE)
    draw = ImageDraw.Draw(sheet)
    font = ImageFont.truetype(str(FONT), 20)
    put = lambda im, x, y: sheet.paste(im, (int(x), int(y)), im)
    label = lambda x, y, text: draw.text((x, y), text, font=font, fill=MUTE)

    for column, (ground, ink) in enumerate(((STAGE, INK), ("#FFFFFF", STAGE))):
        ox = column * W // 2
        draw.rectangle((ox, 0, ox + W // 2, 850), fill=ground)
        put(marks[256], ox + 60, 60)
        put(render(svg(glyph_svg(glyph(MASTER), ink, ink), 512), 256), ox + 400, 60)
        x = ox + 60
        for size in (16, 32, 48, 64, 128):
            put(marks[size], x, 380 + 128 - size)
            label(x, 524, str(size))
            x += size + 48
        markup, width = lockup(ink)
        put(render(markup, 560, round(560 * 512 / width)), ox + 60, 610)
        label(ox + 60, 785, f"on {ground}")

    x = 60
    for size in (16, 24, 32):
        put(marks[size].resize((192, 192), Image.Resampling.NEAREST), x, 890)
        label(x, 1094, f"{size}px, enlarged")
        x += 232

    masks = {"circle": 36, "squircle": 24, "rounded": 12}
    x = 60
    for tint, ground, name in ((None, STAGE, "ic_launcher_foreground"),
                               (COMMIT, "#1B3326", "ic_launcher_monochrome")):
        for mask, r in masks.items():
            # Launchers show the central 72dp of the 108dp canvas.
            body = (f'<clipPath id="m"><rect x="18" y="18" width="72" height="72" rx="{r}"/></clipPath>'
                    f'<g clip-path="url(#m)"><rect width="108" height="108" fill="{ground}"/>'
                    f"{drawable_svg(name, tint)}</g>"
                    f'<rect x="18" y="18" width="72" height="72" rx="{r}" fill="none" '
                    'stroke="#FFFFFF" stroke-opacity="0.24" stroke-width="0.4"/>')
            icon = render(svg(body, 108), 276).crop((44, 44, 232, 232))
            put(icon, x, 1150)
            label(x, 1354, mask if tint is None else f"{mask}, themed")
            x += 232
    sheet.save(HERE / "preview.png", optimize=True)


def main():
    (HERE / "png").mkdir(exist_ok=True)
    write(HERE / "rustmote-logo.svg", svg(tile_svg(), 512, attrs=' role="img"'))
    bare = glyph(MASTER)
    write(HERE / "rustmote-logo-mono.svg",
          svg(glyph_svg(bare, "currentColor", "currentColor"), 512, attrs=' role="img"'))
    write(HERE / "rustmote-logo-mono-white.svg",
          svg(glyph_svg(bare, "#FFFFFF", "#FFFFFF"), 512, attrs=' role="img"'))
    for name, ink in (("rustmote-lockup", INK), ("rustmote-lockup-on-light", STAGE)):
        markup, width = lockup(ink)
        write(HERE / f"{name}.svg", markup)
        render(markup, width, 512).save(HERE / f"{name}.png", optimize=True)
    marks = {size: mark(size) for size in PNG_SIZES}
    for size, image in marks.items():
        image.save(HERE / f"png/mark-{size}.png", optimize=True)
    write_ico(HERE / "rustmote.ico", [marks[size] for size in ICO_SIZES])
    export_android()
    export_preview(marks)


if __name__ == "__main__":
    main()

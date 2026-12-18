#!/usr/bin/env python3
"""Build every PencilBridge icon from assets/icon-source.png.

Outputs:
  assets/icon.ico              multi-size Windows exe icon (16..256)
  assets/icon-256.png          256 px fallback image
  assets/tray-32.rgba          raw RGBA tray icon for Rune's TrayIcon::rgba
  web/icon-180.png             opaque full-bleed apple-touch-icon (iOS applies its own mask)
  web/icon-192.png, icon-512.png   rounded tiles for the web manifest ("any")
  web/icon-maskable-512.png    opaque full-bleed tile with safe-zone art ("maskable")
  web/favicon.ico              16/32/48 favicon
  web/icon-32.png              32 px favicon fallback
  web/icon-96.rgba             raw RGBA logo pixels for the Rune desktop UI

Requires Pillow + numpy. Run from the project root or any directory:
  python scripts/make-icons.py
"""
from __future__ import annotations

import io
import struct
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageChops, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "assets" / "icon-source.png"
S = 1024

# Tile geometry and palette (frost blue-porcelain).
RADIUS = 230          # 22.5% corner radius at 1024 px
STROKE = 6
BORDER = 4


def rounded_mask(size: int, radius: float, ss: int = 4) -> Image.Image:
    """Anti-aliased rounded-square mask of the given size and radius."""
    if radius <= 0:
        return Image.new("L", (size, size), 255)
    w = size * ss
    m = Image.new("L", (w, w), 0)
    ImageDraw.Draw(m).rounded_rectangle([0, 0, w - 1, w - 1], radius=radius * ss, fill=255)
    return m.resize((size, size), Image.LANCZOS)


def make_background() -> Image.Image:
    """Light blue porcelain gradient with a soft top glow and cool lower falloff."""
    yy, xx = np.mgrid[0:S, 0:S].astype(np.float32)
    y = (yy / (S - 1))[..., None]
    top = np.array([244, 249, 255], dtype=np.float32)
    mid = np.array([229, 239, 252], dtype=np.float32)
    bot = np.array([201, 219, 245], dtype=np.float32)
    col = np.where(y < 0.5, top + (mid - top) * (y / 0.5), mid + (bot - mid) * ((y - 0.5) / 0.5))
    arr = np.broadcast_to(col, (S, S, 3)).astype(np.float32)

    def radial(cx, cy, rx, ry, color, strength):
        d = ((xx - cx) / rx) ** 2 + ((yy - cy) / ry) ** 2
        w = (np.clip(1 - d, 0, 1) ** 2 * strength)[..., None]
        return arr * (1 - w) + np.array(color, dtype=np.float32)[None, None, :] * w

    arr = radial(512, 380, 500, 500, (255, 255, 255), 0.9)
    arr = radial(512, 1020, 800, 420, (182, 206, 242), 0.45)
    return Image.fromarray(np.clip(arr, 0, 255).astype(np.uint8), "RGB").convert("RGBA")


def load_source() -> Image.Image:
    """Source art with 1/255 alpha speckle removed so it stays clean on light tiles."""
    img = Image.open(SRC).convert("RGBA")
    a = np.asarray(img).copy()
    a[..., 3] = np.where(a[..., 3] <= 1, 0, a[..., 3])
    return Image.fromarray(a, "RGBA")


def render(opts: dict, source: Image.Image) -> Image.Image:
    """Render the 1024 px icon master.

    opts: radius, scale, shift (x, y), shadow, stroke, full_bleed, bleed_scale
    """
    radius = opts.get("radius", RADIUS)
    scale = opts.get("scale", 1.0)
    shift = opts.get("shift", (0, 0))
    shadow = opts.get("shadow", True)
    stroke = opts.get("stroke", True)
    full_bleed = opts.get("full_bleed", False)

    base = make_background()
    art = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    w = int(round(S * scale))
    art.paste(source.resize((w, w), Image.LANCZOS), ((S - w) // 2 + shift[0], (S - w) // 2 + shift[1]))

    if shadow:
        sh = art.getchannel("A").filter(ImageFilter.GaussianBlur(26))
        sh = ImageChops.offset(sh, 0, 18).point(lambda v: int(v * 0.22))
        layer = Image.new("RGBA", (S, S), (20, 30, 50, 0))
        layer.putalpha(sh)
        base = Image.alpha_composite(base, layer)
    base = Image.alpha_composite(base, art)

    mask = rounded_mask(S, radius)
    if stroke:
        ring = ImageChops.subtract(mask, rounded_mask(S, radius - STROKE))
        yy = np.linspace(0, 1, S)[:, None, None]
        top = np.array([255, 255, 255], dtype=np.float32)
        bot = np.array([148, 166, 196], dtype=np.float32)
        rgb = np.broadcast_to(top[None, None, :] * (1 - yy) + bot[None, None, :] * yy, (S, S, 3)).astype(np.uint8)
        rimm = Image.fromarray(rgb, "RGB").convert("RGBA")
        rimm.putalpha(ImageChops.multiply(ring, Image.new("L", (S, S), 170)))
        base = Image.alpha_composite(base, rimm)

        outer = ImageChops.subtract(mask, rounded_mask(S, radius - BORDER))
        edge = Image.new("RGBA", (S, S), (30, 46, 74, 0))
        edge.putalpha(ImageChops.multiply(outer, Image.new("L", (S, S), 42)))
        base = Image.alpha_composite(base, edge)

    if not full_bleed:
        base.putalpha(mask)
    return base


def sharpen_rgb(img: Image.Image, radius: int = 1, percent: int = 32) -> Image.Image:
    """Gentle unsharp mask on RGB only, leaving the alpha channel untouched."""
    r, g, b, a = img.split()
    rgb = Image.merge("RGB", (r, g, b)).filter(ImageFilter.UnsharpMask(radius=radius, percent=percent, threshold=1))
    r2, g2, b2 = rgb.split()
    return Image.merge("RGBA", (r2, g2, b2, a))


def resize_master(master: Image.Image, size: int) -> Image.Image:
    img = master.resize((size, size), Image.LANCZOS)
    if size <= 32:
        img = sharpen_rgb(img, 1, 30)
    elif size <= 48:
        img = sharpen_rgb(img, 1, 18)
    elif size <= 64:
        img = sharpen_rgb(img, 1, 10)
    return img


def dib_entry(img: Image.Image) -> bytes:
    """32-bit bottom-up BMP with AND mask, the classic ICO frame layout."""
    arr = np.asarray(img.convert("RGBA"), dtype=np.uint8)
    h, w = arr.shape[:2]
    bgra = arr[::-1, :, [2, 1, 0, 3]].tobytes()
    stride = ((w + 31) // 32) * 4
    mask = bytearray(stride * h)
    alpha = arr[::-1, :, 3]
    for y in range(h):
        row_alpha = alpha[y]
        for x in range(w):
            if row_alpha[x] == 0:
                mask[y * stride + (x // 8)] |= 1 << (7 - (x % 8))
    info = struct.pack(
        "<IiiHHIIiiII",
        40, w, h * 2, 1, 32, 0, len(bgra) + len(mask), 0, 0, 0, 0,
    )
    return info + bgra + bytes(mask)


def png_entry(img: Image.Image) -> bytes:
    buf = io.BytesIO()
    img.save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def pack_ico(entries: list[tuple[int, bytes]]) -> bytes:
    """entries: (size, frame bytes), PNG-compressed frames marked by png=True tuple item."""
    count = len(entries)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    directory = bytearray()
    payload = bytearray()
    for size, data in entries:
        dim = 0 if size >= 256 else size
        directory += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        payload += data
        offset += len(data)
    return header + bytes(directory) + bytes(payload)


def build_ico(master: Image.Image, sizes: list[int], png_from: int = 256) -> bytes:
    frames = []
    for size in sizes:
        img = resize_master(master, size)
        data = png_entry(img) if size >= png_from else dib_entry(img)
        frames.append((size, data))
    return pack_ico(frames)


def main() -> int:
    source = load_source()
    tile = render({}, source)
    full = render({"full_bleed": True}, source)
    maskable = render({"full_bleed": True, "scale": 0.70, "stroke": False}, source)
    # Tray variant: slightly tighter crop and smaller corner radius so the art reads at 16-32 px.
    tray = render({"radius": 140, "scale": 1.09, "shift": (0, 10)}, source)

    assets = ROOT / "assets"
    web = ROOT / "web"
    assets.mkdir(exist_ok=True)
    web.mkdir(exist_ok=True)

    ico_sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
    (assets / "icon.ico").write_bytes(build_ico(tile, ico_sizes))
    resize_master(tile, 256).save(assets / "icon-256.png", optimize=True)

    tray32 = resize_master(tray, 32)
    (assets / "tray-32.rgba").write_bytes(tray32.tobytes())

    resize_master(full, 180).save(web / "icon-180.png", optimize=True)
    resize_master(tile, 192).save(web / "icon-192.png", optimize=True)
    resize_master(tile, 512).save(web / "icon-512.png", optimize=True)
    resize_master(maskable, 512).save(web / "icon-maskable-512.png", optimize=True)
    resize_master(tile, 32).save(web / "icon-32.png", optimize=True)
    (web / "favicon.ico").write_bytes(build_ico(tile, [16, 32, 48]))
    # UI logo: opaque square; the UI clips its own rounded corners.
    logo = resize_master(full, 96)
    (web / "icon-96.rgba").write_bytes(logo.tobytes())

    # Reference preview for docs.
    docs = ROOT / "docs"
    docs.mkdir(exist_ok=True)
    resize_master(tile, 512).save(docs / "icon.png", optimize=True)

    print("icons written:")
    for p in [
        assets / "icon.ico", assets / "icon-256.png", assets / "tray-32.rgba",
        web / "icon-180.png", web / "icon-192.png", web / "icon-512.png",
        web / "icon-maskable-512.png", web / "icon-32.png", web / "favicon.ico",
        web / "icon-96.rgba", docs / "icon.png",
    ]:
        print(f"  {p.relative_to(ROOT)} ({p.stat().st_size:,} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
